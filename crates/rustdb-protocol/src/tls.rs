//! Encrypted connections: TLS 1.3 by rustls, with graviola's cryptography
//! (docs/phase10/SECURITY_DESIGN.md §7).

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use rustdb_common::{Error, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::version::TLS13;
use rustls::{ClientConfig, ClientConnection, Connection, RootCertStore, ServerConfig};
use rustls::{ServerConnection, SupportedProtocolVersion};

use crate::transport::{lock, Tcp, Transport};

const VERSIONS: &[&SupportedProtocolVersion] = &[&TLS13];

/// A server's certificate and key.
#[derive(Clone)]
pub struct TlsServer(Arc<ServerConfig>);

/// The certificates a client trusts.
#[derive(Clone)]
pub struct TlsClient(Arc<ClientConfig>);

fn unusable(file: &Path, why: impl std::fmt::Display) -> Error {
    Error::InvalidInput(format!("cannot use {}: {why}", file.display()))
}

fn certificates(file: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let all: std::result::Result<Vec<_>, _> = CertificateDer::pem_file_iter(file)
        .map_err(|e| unusable(file, e))?
        .collect();
    let all = all.map_err(|e| unusable(file, e))?;
    if all.is_empty() {
        return Err(unusable(file, "there is no certificate in it"));
    }
    Ok(all)
}

impl TlsServer {
    /// Reads the certificate (with those between it and the root, if any) and its
    /// private key, both PEM files.
    pub fn from_files(certificate: &Path, key: &Path) -> Result<TlsServer> {
        let chain = certificates(certificate)?;
        let secret = PrivateKeyDer::from_pem_file(key).map_err(|e| unusable(key, e))?;
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(VERSIONS)
            .map_err(|e| unusable(certificate, e))?
            .with_no_client_auth()
            .with_single_cert(chain, secret)
            .map_err(|e| unusable(key, e))?;
        // Tickets would speed up connecting again. Without them the server sends nothing
        // on its own but messages.
        config.send_tls13_tickets = 0;
        Ok(TlsServer(Arc::new(config)))
    }
}

impl TlsClient {
    /// Trusts the certificates in a PEM file, those signed by them, and no others.
    pub fn trusting(file: &Path) -> Result<TlsClient> {
        let mut roots = RootCertStore::empty();
        for certificate in certificates(file)? {
            roots.add(certificate).map_err(|e| unusable(file, e))?;
        }
        let config = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(VERSIONS)
            .map_err(|e| unusable(file, e))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(TlsClient(Arc::new(config)))
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls_graviola::default_provider())
}

impl Transport {
    /// Encrypts the connection, as its server. Nothing may have been read or written.
    pub fn encrypted_server(self, tls: &TlsServer) -> io::Result<Transport> {
        let connection = ServerConnection::new(Arc::clone(&tls.0)).map_err(io::Error::other)?;
        self.encrypted(connection.into())
    }

    /// Encrypts the connection, and checks that the server is `host`.
    pub fn encrypted_client(self, tls: &TlsClient, host: &str) -> io::Result<Transport> {
        let name = ServerName::try_from(host.to_string()).map_err(io::Error::other)?;
        let connection =
            ClientConnection::new(Arc::clone(&tls.0), name).map_err(io::Error::other)?;
        self.encrypted(connection.into())
    }

    fn encrypted(self, mut connection: Connection) -> io::Result<Transport> {
        let mut tcp = self.control.tcp();
        while connection.is_handshaking() {
            connection.complete_io(&mut tcp)?;
        }
        while connection.wants_write() {
            connection.write_tls(&mut tcp)?;
        }
        let half = Tls {
            connection: Arc::new(Mutex::new(connection)),
            tcp,
            came: Vec::new(),
        };
        Ok(Transport {
            reader: Box::new(half.clone()),
            writer: Box::new(half),
            control: self.control,
            private: true,
        })
    }
}

/// Either half of an encrypted connection. The lock is never held while waiting for the
/// network, so one half cannot hold up the other. Only the writing half sends: what the
/// protocol itself has to say after the handshake goes out with the next message.
#[derive(Clone)]
struct Tls {
    connection: Arc<Mutex<Connection>>,
    tcp: Tcp,
    /// Bytes from the network that the protocol has not taken in yet: it holds only a
    /// few decrypted messages at a time.
    came: Vec<u8>,
}

impl Read for Tls {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut connection = lock(&self.connection);
            match connection.reader().read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                // Cut off without a goodbye: for us, closed. A message cut short is
                // noticed by its length.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(0),
                other => return other,
            }
            // Everything decrypted is read, so there is room for more.
            let closed = if self.came.is_empty() {
                drop(connection);
                self.came.resize(16 * 1024, 0);
                let read = self.tcp.read(&mut self.came);
                self.came.truncate(*read.as_ref().unwrap_or(&0));
                connection = lock(&self.connection);
                read? == 0
            } else {
                false
            };
            let mut rest = &self.came[..];
            let taken = connection.read_tls(&mut rest)?;
            self.came.drain(..taken);
            connection
                .process_new_packets()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if taken == 0 && !closed {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
    }
}

impl Write for Tls {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut out = Vec::new();
        let count = {
            let mut connection = lock(&self.connection);
            let count = connection.writer().write(buf)?;
            while connection.wants_write() {
                connection.write_tls(&mut out)?;
            }
            count
        };
        self.tcp.write_all(&out)?;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

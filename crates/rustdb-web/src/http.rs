//! HTTP/1.1, the small part a JSON API and one page need (docs/phase12/TOOLS_DESIGN.md D3).
//!
//! Strict on purpose: where two programs could read a request differently (two lengths, a
//! folded header, a bare line feed), it is refused.

use std::io::{self, Read, Write};

/// The request line and the headers together.
pub const MAX_HEAD: usize = 16 * 1024;

#[derive(Debug)]
pub struct Request {
    pub method: String,
    /// Without the query.
    pub path: String,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    pub length: usize,
    /// The client may send more requests on this connection.
    pub keep_alive: bool,
}

#[derive(Debug)]
pub enum HeadError {
    /// The connection ended between requests.
    Closed,
    Io,
    /// Not a request we take: the status, and why.
    Refused(u16, &'static str),
}

impl From<io::Error> for HeadError {
    fn from(_: io::Error) -> HeadError {
        HeadError::Io
    }
}

/// Reads bytes and keeps what came too early.
pub struct Incoming {
    reader: Box<dyn Read + Send>,
    kept: Vec<u8>,
}

impl Incoming {
    pub fn new(reader: Box<dyn Read + Send>) -> Incoming {
        Incoming {
            reader,
            kept: Vec::new(),
        }
    }

    fn more(&mut self) -> io::Result<usize> {
        let mut part = [0; 8 * 1024];
        let count = self.reader.read(&mut part)?;
        self.kept.extend_from_slice(&part[..count]);
        Ok(count)
    }

    /// Waits for the first byte of a request; false if the connection ends instead.
    pub fn wait(&mut self) -> io::Result<bool> {
        Ok(!self.kept.is_empty() || self.more()? > 0)
    }

    /// Reads up to the empty line after the headers.
    pub fn head(&mut self) -> Result<Request, HeadError> {
        let mut looked = 0;
        let end = loop {
            let from = looked.max(3) - 3;
            if let Some(i) = self.kept[from..].windows(4).position(|w| w == b"\r\n\r\n") {
                break from + i;
            }
            looked = self.kept.len();
            if looked > MAX_HEAD {
                return Err(HeadError::Refused(431, "the headers are too long"));
            }
            if self.more()? == 0 {
                return Err(match self.kept.is_empty() {
                    true => HeadError::Closed,
                    false => HeadError::Io,
                });
            }
        };
        if end > MAX_HEAD {
            return Err(HeadError::Refused(431, "the headers are too long"));
        }
        let rest = self.kept.split_off(end + 4);
        let mut head = std::mem::replace(&mut self.kept, rest);
        head.truncate(end);
        parse(&head).map_err(|(status, why)| HeadError::Refused(status, why))
    }

    pub fn body(&mut self, length: usize) -> io::Result<Vec<u8>> {
        while self.kept.len() < length {
            if self.more()? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        let rest = self.kept.split_off(length);
        Ok(std::mem::replace(&mut self.kept, rest))
    }
}

fn is_token(text: &str) -> bool {
    let special = |b| b"!#$%&'*+-.^_`|~".contains(&b);
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || special(b))
}

fn parse(head: &[u8]) -> Result<Request, (u16, &'static str)> {
    let bad = |why| (400, why);
    let head = std::str::from_utf8(head).map_err(|_| bad("the headers are not UTF-8"))?;
    if head
        .chars()
        .any(|c| c.is_control() && !"\r\n\t".contains(c))
        || head.replace("\r\n", "").contains(['\r', '\n'])
    {
        return Err(bad("a control character in the headers"));
    }
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target, version) = match (first.next(), first.next(), first.next(), first.next()) {
        (Some(m), Some(t), Some(v), None) if is_token(m) && t.starts_with('/') => (m, t, v),
        _ => return Err(bad("the first line is not METHOD /PATH HTTP/1.1")),
    };
    if version != "HTTP/1.1" {
        return Err((505, "only HTTP/1.1"));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| bad("a header without ':'"))?;
        if !is_token(name) {
            return Err(bad("a header with a wrong name"));
        }
        let name = name.to_ascii_lowercase();
        let once = [
            "host",
            "content-length",
            "content-type",
            "authorization",
            "origin",
        ];
        if once.contains(&name.as_str()) && headers.iter().any(|(n, _)| *n == name) {
            return Err(bad("a header given twice"));
        }
        headers.push((name, value.trim_matches([' ', '\t']).to_string()));
    }
    let mut request = Request {
        method: method.into(),
        path: target.split('?').next().unwrap_or("").into(),
        headers,
        length: 0,
        keep_alive: true,
    };
    if request.header("host").is_none() {
        return Err(bad("the Host header is missing"));
    }
    if request.header("transfer-encoding").is_some() {
        return Err((
            501,
            "Transfer-Encoding is not supported: send Content-Length",
        ));
    }
    if let Some(length) = request.header("content-length") {
        // Digits only: `parse` alone would take a plus sign.
        let digits = !length.is_empty() && length.bytes().all(|b| b.is_ascii_digit());
        let length = length.parse().ok().filter(|_| digits);
        request.length = length.ok_or_else(|| bad("a wrong Content-Length"))?;
    }
    request.keep_alive = !request
        .header("connection")
        .is_some_and(|c| c.to_ascii_lowercase().contains("close"));
    Ok(request)
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(n, _)| n == name);
        found.map(|(_, value)| value.as_str())
    }
}

pub struct Response {
    pub status: u16,
    pub kind: &'static str,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json(status: u16, body: String) -> Response {
        Response {
            status,
            kind: "application/json",
            body: body.into_bytes(),
        }
    }

    pub fn empty() -> Response {
        Response::json(204, String::new())
    }

    pub fn write(&self, to: &mut dyn Write, keep_alive: bool) -> io::Result<()> {
        let name = match self.status {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            409 => "Conflict",
            410 => "Gone",
            413 => "Content Too Large",
            415 => "Unsupported Media Type",
            431 => "Request Header Fields Too Large",
            501 => "Not Implemented",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            505 => "HTTP Version Not Supported",
            _ => "Internal Server Error",
        };
        let mut head = format!("HTTP/1.1 {} {name}\r\n", self.status);
        if self.status != 204 {
            head += &format!(
                "Content-Type: {}; charset=utf-8\r\nContent-Length: {}\r\n",
                self.kind,
                self.body.len()
            );
        }
        if !keep_alive {
            head += "Connection: close\r\n";
        }
        // Everything Studio needs comes from here, and it may not be shown inside
        // another page.
        head += "Cache-Control: no-store\r\n\
                 X-Content-Type-Options: nosniff\r\n\
                 Referrer-Policy: no-referrer\r\n\
                 Content-Security-Policy: default-src 'none'; script-src 'self'; \
                 style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; \
                 form-action 'none'; frame-ancestors 'none'\r\n\r\n";
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(&self.body);
        to.write_all(&bytes)?;
        to.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incoming(text: &str) -> Incoming {
        Incoming::new(Box::new(io::Cursor::new(text.as_bytes().to_vec())))
    }

    #[test]
    fn requests_one_after_another() {
        let mut i = incoming(
            "POST /a?b=c HTTP/1.1\r\nHost: x\r\nCONTENT-length:  3 \r\n\r\nabcGET / HTTP/1.1\r\n\
             Host: x\r\nConnection: Close\r\n\r\n",
        );
        let r = i.head().unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str()), ("POST", "/a"));
        assert!(r.keep_alive);
        assert_eq!(i.body(r.length).unwrap(), b"abc");
        let r = i.head().unwrap();
        assert_eq!((r.length, r.keep_alive), (0, false));
        assert!(matches!(i.head(), Err(HeadError::Closed)));
    }

    #[test]
    fn unclear_requests_are_refused() {
        let long = format!(
            "GET / HTTP/1.1\r\nHost: x\r\nA: {}\r\n\r\n",
            "x".repeat(MAX_HEAD)
        );
        for (text, status) in [
            ("GET / HTTP/1.0\r\nHost: x\r\n\r\n", 505),
            ("GET / HTTP/1.1\r\n\r\n", 400),
            ("GET  / HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("GET http://x/ HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nHost: y\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost : x\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\n folded\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\nA: b\r\n\r\n", 400),
            (
                "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: +3\r\n\r\nabc",
                400,
            ),
            (
                "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\nabc",
                400,
            ),
            (
                "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
                501,
            ),
            (&long, 431),
        ] {
            match incoming(text).head() {
                Err(HeadError::Refused(s, _)) => assert_eq!(s, status, "{text}"),
                other => panic!("{text}: {other:?}"),
            }
        }
        let cut = incoming("GET / HTTP/1.1\r\nHost").head();
        assert!(matches!(cut, Err(HeadError::Io)));
    }
}

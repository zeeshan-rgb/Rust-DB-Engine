//! Messages on a stream: each is its length (4 bytes, not counting themselves), then
//! its kind and content.

use std::io::{self, Read, Write};

use rustdb_common::Error;

use crate::message::Message;

/// Why no message could be read.
#[derive(Debug)]
pub enum FrameError {
    /// The other side closed the connection, between two messages.
    Closed,
    /// The connection broke, or a time limit on it passed.
    Io(io::Error),
    /// The bytes are not a message, or it is too long. What follows on the stream
    /// cannot be trusted either: close the connection.
    Malformed(Error),
}

/// Reads one message of at most `max` bytes. Memory grows with the bytes that arrive,
/// not with the length they claim.
pub fn read_message(stream: &mut impl Read, max: usize) -> Result<Message, FrameError> {
    let mut length = [0; 4];
    let mut have = 0;
    while have < length.len() {
        match stream.read(&mut length[have..]) {
            Ok(0) if have == 0 => return Err(FrameError::Closed),
            Ok(0) => return Err(FrameError::Io(io::ErrorKind::UnexpectedEof.into())),
            Ok(n) => have += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(FrameError::Io(e)),
        }
    }
    let length = u32::from_le_bytes(length) as usize;
    if length > max {
        return Err(FrameError::Malformed(Error::InvalidInput(format!(
            "a message of {length} bytes is too long: at most {max}"
        ))));
    }
    let mut bytes = Vec::new();
    stream
        .take(length as u64)
        .read_to_end(&mut bytes)
        .map_err(FrameError::Io)?;
    if bytes.len() < length {
        return Err(FrameError::Io(io::ErrorKind::UnexpectedEof.into()));
    }
    Message::decode(&bytes).map_err(FrameError::Malformed)
}

/// Writes one message, in one piece, and flushes.
pub fn write_message(stream: &mut impl Write, message: &Message) -> io::Result<()> {
    let mut bytes = vec![0; 4];
    message.encode(&mut bytes);
    let length = u32::try_from(bytes.len() - 4)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the message is too long"))?;
    bytes[..4].copy_from_slice(&length.to_le_bytes());
    stream.write_all(&bytes)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gives one byte at a time.
    struct Slow<'a>(&'a [u8]);

    impl Read for Slow<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(1);
            self.0.read(&mut buf[..n])
        }
    }

    #[test]
    fn messages_follow_each_other_on_a_stream() {
        let mut stream = Vec::new();
        let messages = [
            Message::Execute("SELECT 1".into()),
            Message::Cancel,
            Message::Bye,
        ];
        for m in &messages {
            write_message(&mut stream, m).unwrap();
        }
        let mut slow = Slow(&stream);
        for m in &messages {
            assert_eq!(&read_message(&mut slow, 100).unwrap(), m);
        }
        assert!(matches!(
            read_message(&mut slow, 100),
            Err(FrameError::Closed)
        ));
        // Cut anywhere inside a message: broken, not closed.
        for n in 1..stream.len() {
            let mut cut = &stream[..n];
            let end = loop {
                match read_message(&mut cut, 100) {
                    Ok(_) => {}
                    Err(e) => break e,
                }
            };
            let whole = [4 + 13, 4 + 13 + 5].contains(&n);
            assert_eq!(matches!(end, FrameError::Closed), whole, "cut at {n}");
        }
    }

    #[test]
    fn too_long_is_refused_before_it_is_read() {
        let mut stream: &[u8] = &[101, 0, 0, 0];
        match read_message(&mut stream, 100) {
            Err(FrameError::Malformed(e)) => {
                assert!(e.to_string().contains("101 bytes is too long"), "{e}")
            }
            other => panic!("{other:?}"),
        }
        // As long as allowed, with nothing behind it.
        let mut stream: &[u8] = &[100, 0, 0, 0, 1];
        assert!(matches!(
            read_message(&mut stream, 100),
            Err(FrameError::Io(_))
        ));
        let mut empty: &[u8] = &[0, 0, 0, 0];
        assert!(matches!(
            read_message(&mut empty, 100),
            Err(FrameError::Malformed(_))
        ));
    }
}

//! RESP2, hand written. Contract of the module; `Parser::parse` is a stage 2
//! task.
//!
//! The parser is incremental: it consumes what it can from the read buffer and
//! keeps its place between reads. Arguments are slices of that buffer, so no
//! copy is made here.

use bytes::{BufMut, Bytes, BytesMut};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Ping(Option<Bytes>),
    Get(Bytes),
    Set { key: Bytes, value: Bytes },
    Del(Vec<Bytes>),
}

/// A request that gets an error reply and leaves the connection usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    UnknownCommand,
    WrongArity,
    /// Including `SET` options such as `EX`: there is no TTL.
    UnsupportedOption,
    /// The argument is read and dropped as it arrives, never buffered whole.
    KeyTooLarge,
    ValueTooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Command(Command),
    Rejected(Rejection),
}

/// The stream is no longer RESP: reply and close the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolError(pub &'static str);

/// One per connection.
#[derive(Debug, Default)]
pub struct Parser {}

impl Parser {
    /// Takes the next request out of `input`, or `None` if it is incomplete.
    pub fn parse(&mut self, _input: &mut BytesMut) -> Result<Option<Request>, ProtocolError> {
        unimplemented!("stage 2: RESP parser")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Simple(&'static str),
    Error(&'static str),
    Integer(u64),
    /// `None` is the nil of a missing key.
    Bulk(Option<Bytes>),
}

impl Reply {
    pub fn encode(&self, out: &mut BytesMut) {
        match self {
            Reply::Simple(text) => line(out, b'+', text.as_bytes()),
            Reply::Error(text) => line(out, b'-', text.as_bytes()),
            Reply::Integer(n) => line(out, b':', n.to_string().as_bytes()),
            Reply::Bulk(None) => out.put_slice(b"$-1\r\n"),
            Reply::Bulk(Some(value)) => {
                line(out, b'$', value.len().to_string().as_bytes());
                out.put_slice(value);
                out.put_slice(b"\r\n");
            }
        }
    }
}

fn line(out: &mut BytesMut, prefix: u8, body: &[u8]) {
    out.put_u8(prefix);
    out.put_slice(body);
    out.put_slice(b"\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_follow_resp2() {
        let mut out = BytesMut::new();
        for reply in [
            Reply::Simple("OK"),
            Reply::Error("ERR no"),
            Reply::Integer(2),
            Reply::Bulk(None),
            Reply::Bulk(Some("hi".into())),
        ] {
            reply.encode(&mut out);
        }
        assert_eq!(&out[..], b"+OK\r\n-ERR no\r\n:2\r\n$-1\r\n$2\r\nhi\r\n");
    }
}

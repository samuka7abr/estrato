//! RESP2, hand written.
//!
//! The parser is incremental: it consumes what it can from the read buffer and
//! keeps its place between reads. Arguments are slices of that buffer, so no
//! copy is made here; whoever keeps one past the request must copy it, or the
//! whole buffer stays alive with it.
//!
//! What it holds for one request is bounded: an argument over its limit, or one
//! of a request that is going to be rejected anyway, is dropped as it arrives.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use estrato_engine::{MAX_KEY_LEN, MAX_VALUE_LEN};

/// Most keys of one `DEL`.
pub const MAX_DEL_KEYS: usize = 4096;

/// A longer argument or a longer array is taken as a stream that is not RESP.
const MAX_BULK_LEN: usize = 512 << 20;
const MAX_ARGS: usize = 1 << 20;
/// `*<n>\r\n` and `$<n>\r\n` lines.
const MAX_HEADER_LEN: usize = 32;
/// An inline command, newline included.
const MAX_INLINE_LEN: usize = 4 << 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Ping(Option<Bytes>),
    /// What `redis-cli --pipe` ends with.
    Echo(Bytes),
    Get(Bytes),
    Set {
        key: Bytes,
        value: Bytes,
    },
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
    /// More than [`MAX_DEL_KEYS`] keys in one `DEL`.
    TooManyKeys,
}

impl Rejection {
    /// Text of the error reply.
    pub fn message(self) -> &'static str {
        match self {
            Rejection::UnknownCommand => "ERR unknown command",
            Rejection::WrongArity => "ERR wrong number of arguments",
            Rejection::UnsupportedOption => "ERR syntax error, SET takes no options",
            Rejection::KeyTooLarge => "ERR key is larger than 1024 bytes",
            Rejection::ValueTooLarge => "ERR value is larger than 1048576 bytes",
            Rejection::TooManyKeys => "ERR too many keys, DEL takes at most 4096",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Command(Command),
    Rejected(Rejection),
}

/// The stream is no longer RESP: reply and close the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolError(pub &'static str);

/// One per connection. After an error it must not be used again.
#[derive(Debug, Default)]
pub struct Parser {
    partial: Option<Partial>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Name {
    Ping,
    Echo,
    Get,
    Set,
    Del,
}

/// The array being read.
#[derive(Debug, Default)]
struct Partial {
    total: usize,
    /// Arguments fully consumed, the command name included.
    seen: usize,
    name: Option<Name>,
    /// Set once: from then on the remaining arguments are only dropped.
    rejected: Option<Rejection>,
    /// First argument after the name: the key, or the message of `PING`.
    first: Option<Bytes>,
    value: Option<Bytes>,
    /// Keys of `DEL`.
    keys: Vec<Bytes>,
    /// Header read, body still to come.
    bulk: Option<Bulk>,
    /// Bytes of the arguments kept so far.
    held: usize,
}

#[derive(Debug, Clone, Copy)]
enum Bulk {
    Keep(usize),
    /// Bytes of the body still to drop.
    Skip(usize),
}

impl Parser {
    /// Takes the next request out of `input`, or `None` if it is incomplete.
    pub fn parse(&mut self, input: &mut BytesMut) -> Result<Option<Request>, ProtocolError> {
        loop {
            if let Some(partial) = &mut self.partial {
                if !partial.advance(input)? {
                    return Ok(None);
                }
                return Ok(self.partial.take().map(Partial::finish));
            }
            match input.first() {
                None => return Ok(None),
                Some(b'*') => match header(input, "bad array length")? {
                    Header::Incomplete => return Ok(None),
                    // Empty and nil arrays say nothing, as in Redis.
                    Header::Nil | Header::Length(0) => {}
                    Header::Length(total) if total <= MAX_ARGS => {
                        self.partial = Some(Partial {
                            total,
                            ..Partial::default()
                        });
                    }
                    Header::Length(_) => return Err(ProtocolError("bad array length")),
                },
                Some(_) => match inline(input)? {
                    Inline::Incomplete => return Ok(None),
                    Inline::Empty => {}
                    Inline::Request(request) => return Ok(Some(request)),
                },
            }
        }
    }

    /// Bytes the incomplete request needs in memory: the arguments kept so far
    /// and the one being waited for. Lets the connection ration large requests.
    pub fn buffered(&self) -> usize {
        self.partial
            .as_ref()
            .map_or(0, |partial| match partial.bulk {
                Some(Bulk::Keep(len)) => partial.held + len,
                _ => partial.held,
            })
    }
}

impl Partial {
    /// Consumes arguments while there are bytes. `true` when all were read.
    fn advance(&mut self, input: &mut BytesMut) -> Result<bool, ProtocolError> {
        while self.seen < self.total {
            let bulk = match self.bulk {
                Some(bulk) => bulk,
                None => {
                    match input.first() {
                        None => return Ok(false),
                        Some(b'$') => {}
                        Some(_) => return Err(ProtocolError("expected a bulk string")),
                    }
                    let len = match header(input, "bad bulk length")? {
                        Header::Incomplete => return Ok(false),
                        Header::Length(len) if len <= MAX_BULK_LEN => len,
                        _ => return Err(ProtocolError("bad bulk length")),
                    };
                    let bulk = self.plan(len);
                    self.bulk = Some(bulk);
                    bulk
                }
            };
            match bulk {
                Bulk::Keep(len) => {
                    if input.len() < len + 2 {
                        return Ok(false);
                    }
                    if &input[len..len + 2] != b"\r\n" {
                        return Err(ProtocolError("bulk string without CRLF"));
                    }
                    let argument = input.split_to(len).freeze();
                    input.advance(2);
                    self.keep(argument);
                }
                Bulk::Skip(remaining) => {
                    let dropped = remaining.min(input.len());
                    input.advance(dropped);
                    self.bulk = Some(Bulk::Skip(remaining - dropped));
                    if remaining > dropped || input.len() < 2 {
                        return Ok(false);
                    }
                    if &input[..2] != b"\r\n" {
                        return Err(ProtocolError("bulk string without CRLF"));
                    }
                    input.advance(2);
                }
            }
            self.bulk = None;
            self.seen += 1;
        }
        Ok(true)
    }

    /// Decides, from the length alone, whether the next argument is worth
    /// keeping.
    fn plan(&mut self, len: usize) -> Bulk {
        if self.rejected.is_some() {
            return Bulk::Skip(len);
        }
        let (limit, rejection) = match (self.seen, self.name) {
            // The command name. The longest known one has four bytes.
            (0, _) => (4, Rejection::UnknownCommand),
            (_, Some(Name::Ping | Name::Echo)) => (MAX_VALUE_LEN, Rejection::ValueTooLarge),
            (2, Some(Name::Set)) => (MAX_VALUE_LEN, Rejection::ValueTooLarge),
            _ => (MAX_KEY_LEN, Rejection::KeyTooLarge),
        };
        if len <= limit {
            Bulk::Keep(len)
        } else {
            self.reject(rejection);
            Bulk::Skip(len)
        }
    }

    fn keep(&mut self, argument: Bytes) {
        if self.seen == 0 {
            return self.command(&argument);
        }
        self.held += argument.len();
        match (self.name, self.seen) {
            (Some(Name::Del), _) => self.keys.push(argument),
            (_, 1) => self.first = Some(argument),
            _ => self.value = Some(argument),
        }
    }

    /// The name is known and so is the number of arguments: check the arity now,
    /// so that nothing is kept for a request that will be refused.
    fn command(&mut self, name: &[u8]) {
        let is = |expected: &str| name.eq_ignore_ascii_case(expected.as_bytes());
        let (name, rejected) = if is("get") {
            (
                Name::Get,
                (self.total != 2).then_some(Rejection::WrongArity),
            )
        } else if is("set") {
            let rejected = match self.total {
                0..3 => Some(Rejection::WrongArity),
                3 => None,
                _ => Some(Rejection::UnsupportedOption),
            };
            (Name::Set, rejected)
        } else if is("del") {
            let rejected = if self.total < 2 {
                Some(Rejection::WrongArity)
            } else if self.total - 1 > MAX_DEL_KEYS {
                Some(Rejection::TooManyKeys)
            } else {
                None
            };
            (Name::Del, rejected)
        } else if is("echo") {
            (
                Name::Echo,
                (self.total != 2).then_some(Rejection::WrongArity),
            )
        } else if is("ping") {
            (
                Name::Ping,
                (self.total > 2).then_some(Rejection::WrongArity),
            )
        } else {
            return self.reject(Rejection::UnknownCommand);
        };
        self.name = Some(name);
        if let Some(rejection) = rejected {
            self.reject(rejection);
        }
    }

    fn reject(&mut self, rejection: Rejection) {
        self.rejected = Some(rejection);
        self.first = None;
        self.value = None;
        self.keys = Vec::new();
        self.held = 0;
    }

    fn finish(self) -> Request {
        if let Some(rejection) = self.rejected {
            return Request::Rejected(rejection);
        }
        // The arity check guarantees the arguments of each command.
        let command = match (self.name, self.first, self.value) {
            (Some(Name::Ping), message, _) => Command::Ping(message),
            (Some(Name::Echo), Some(message), _) => Command::Echo(message),
            (Some(Name::Get), Some(key), _) => Command::Get(key),
            (Some(Name::Set), Some(key), Some(value)) => Command::Set { key, value },
            (Some(Name::Del), ..) => Command::Del(self.keys),
            _ => return Request::Rejected(Rejection::UnknownCommand),
        };
        Request::Command(command)
    }
}

enum Header {
    Incomplete,
    /// `-1`.
    Nil,
    Length(usize),
}

/// Takes one `<type byte><decimal>\r\n` line. Looks only at its first bytes, so
/// the answer does not depend on how the stream was cut.
fn header(input: &mut BytesMut, error: &'static str) -> Result<Header, ProtocolError> {
    let window = &input[..input.len().min(MAX_HEADER_LEN)];
    let Some(end) = window.iter().position(|&byte| byte == b'\n') else {
        return if window.len() == MAX_HEADER_LEN {
            Err(ProtocolError(error))
        } else {
            Ok(Header::Incomplete)
        };
    };
    let digits = window[1..end]
        .strip_suffix(b"\r")
        .ok_or(ProtocolError(error))?;
    let header = if digits == b"-1" {
        Header::Nil
    } else {
        Header::Length(decimal(digits).ok_or(ProtocolError(error))?)
    };
    input.advance(end + 1);
    Ok(header)
}

fn decimal(digits: &[u8]) -> Option<usize> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0usize, |number, &digit| {
        if !digit.is_ascii_digit() {
            return None;
        }
        number.checked_mul(10)?.checked_add((digit - b'0').into())
    })
}

enum Inline {
    Incomplete,
    Empty,
    Request(Request),
}

/// A command typed as a line. Only `PING` is accepted this way, which is what
/// health checks and `redis-benchmark` send.
fn inline(input: &mut BytesMut) -> Result<Inline, ProtocolError> {
    let window = &input[..input.len().min(MAX_INLINE_LEN)];
    let Some(end) = window.iter().position(|&byte| byte == b'\n') else {
        return if window.len() == MAX_INLINE_LEN {
            Err(ProtocolError("inline command too long"))
        } else {
            Ok(Inline::Incomplete)
        };
    };
    let line = input.split_to(end + 1).freeze();
    let mut words = line
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty());
    let Some(name) = words.next() else {
        return Ok(Inline::Empty);
    };
    if !name.eq_ignore_ascii_case(b"ping") {
        return Err(ProtocolError("only PING is accepted as an inline command"));
    }
    let message = words.next().map(|word| line.slice_ref(word));
    Ok(Inline::Request(if words.next().is_some() {
        Request::Rejected(Rejection::WrongArity)
    } else {
        Request::Command(Command::Ping(message))
    }))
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
            Reply::Integer(n) => number(out, b':', *n),
            Reply::Bulk(None) => out.put_slice(b"$-1\r\n"),
            Reply::Bulk(Some(value)) => {
                bulk_header(out, value.len());
                out.put_slice(value);
                out.put_slice(b"\r\n");
            }
        }
    }
}

/// The `$<len>\r\n` of a bulk reply, for a caller that sends the body itself.
pub fn bulk_header(out: &mut BytesMut, len: usize) {
    number(out, b'$', len as u64);
}

fn line(out: &mut BytesMut, prefix: u8, body: &[u8]) {
    out.put_u8(prefix);
    out.put_slice(body);
    out.put_slice(b"\r\n");
}

/// A number line, formatted on the stack: every bulk reply has one.
fn number(out: &mut BytesMut, prefix: u8, mut value: u64) {
    let mut digits = [0; 20];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    line(out, prefix, &digits[start..]);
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
            Reply::Integer(0),
            Reply::Integer(u64::MAX),
            Reply::Bulk(None),
            Reply::Bulk(Some("hi".into())),
        ] {
            reply.encode(&mut out);
        }
        assert_eq!(
            &out[..],
            b"+OK\r\n-ERR no\r\n:2\r\n:0\r\n:18446744073709551615\r\n$-1\r\n$2\r\nhi\r\n"
        );
    }
}

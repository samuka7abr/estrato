//! The client side of RESP2: what the generator sends and reads back.

use std::io::{self, Write};

pub fn get(out: &mut Vec<u8>, key: &[u8]) {
    out.extend_from_slice(b"*2\r\n$3\r\nGET\r\n");
    bulk(out, key);
}

pub fn set(out: &mut Vec<u8>, key: &[u8], value: &[u8]) {
    out.extend_from_slice(b"*3\r\n$3\r\nSET\r\n");
    bulk(out, key);
    bulk(out, value);
}

fn bulk(out: &mut Vec<u8>, data: &[u8]) {
    // Writing to a `Vec` cannot fail.
    let _ = write!(out, "${}\r\n", data.len());
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Ok,
    /// The nil of a key that does not exist.
    Miss,
    Error,
}

/// Parses the first reply of `input`, to `GET` or `SET`, without keeping the
/// value. Returns it with its length in bytes, or `None` if it is incomplete.
pub fn parse_reply(input: &[u8]) -> io::Result<Option<(Answer, usize)>> {
    let Some(end) = input.iter().position(|&byte| byte == b'\n') else {
        return Ok(None);
    };
    let used = end + 1;
    let answer = match input[..used].strip_suffix(b"\r\n") {
        Some([b'+' | b':', ..]) => Answer::Ok,
        Some([b'-', ..]) => Answer::Error,
        Some(b"$-1") => Answer::Miss,
        Some([b'$', length @ ..]) => {
            let length: usize = std::str::from_utf8(length)
                .ok()
                .and_then(|text| text.parse().ok())
                .ok_or(io::ErrorKind::InvalidData)?;
            let used = used.saturating_add(length).saturating_add(2);
            return Ok((used <= input.len()).then_some((Answer::Ok, used)));
        }
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    Ok(Some((answer, used)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_arrays_of_bulk_strings() {
        let mut out = Vec::new();
        set(&mut out, b"k", b"vv");
        get(&mut out, b"k");
        assert_eq!(
            out,
            b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$2\r\nvv\r\n*2\r\n$3\r\nGET\r\n$1\r\nk\r\n"
        );
    }

    #[test]
    fn replies_are_parsed_one_by_one_however_they_arrive() {
        let stream = &b"+OK\r\n$-1\r\n$5\r\na\r\nbc\r\n-ERR no\r\n"[..];
        let (mut answers, mut at) = (Vec::new(), 0);
        for end in 0..=stream.len() {
            while let Some((answer, used)) = parse_reply(&stream[at..end]).unwrap() {
                answers.push(answer);
                at += used;
            }
        }
        assert_eq!(
            answers,
            [Answer::Ok, Answer::Miss, Answer::Ok, Answer::Error]
        );
        assert_eq!(at, stream.len());
    }

    #[test]
    fn what_is_not_resp_is_an_error() {
        for stream in [&b"?\r\n"[..], b"+OK\n", b"$x\r\n"] {
            assert!(parse_reply(stream).is_err());
        }
    }
}

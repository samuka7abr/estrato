//! `cargo +nightly fuzz run resp` from `crates/server`.
//!
//! No input may panic the parser or make it hold more than one request, and
//! cutting the stream in pieces must not change what comes out. The first byte
//! picks the size of the pieces.

#![no_main]

use bytes::BytesMut;
use estrato_server::resp::{Parser, ProtocolError, Request};
use libfuzzer_sys::fuzz_target;

/// The most that can be left unparsed: one argument of the largest size.
const LEFTOVER: usize = (1 << 20) + 2;

fn parse(stream: &[u8], piece: usize) -> (Vec<Request>, Option<ProtocolError>) {
    let mut parser = Parser::default();
    let mut input = BytesMut::new();
    let mut requests = Vec::new();
    for piece in stream.chunks(piece) {
        input.extend_from_slice(piece);
        loop {
            match parser.parse(&mut input) {
                Ok(Some(request)) => requests.push(request),
                Ok(None) => break,
                Err(error) => return (requests, Some(error)),
            }
        }
        assert!(input.len() <= LEFTOVER);
    }
    (requests, None)
}

fuzz_target!(|data: &[u8]| {
    let Some((&piece, stream)) = data.split_first() else {
        return;
    };
    let whole = parse(stream, stream.len().max(1));
    assert_eq!(parse(stream, usize::from(piece).max(1)), whole);
});

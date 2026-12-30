//! The parser, fed whole and in pieces.

use bytes::{Bytes, BytesMut};
use estrato_server::resp::{Command, MAX_DEL_KEYS, Parser, ProtocolError, Rejection, Request};
use proptest::prelude::*;

const KEY: usize = estrato_engine::MAX_KEY_LEN;
const VALUE: usize = estrato_engine::MAX_VALUE_LEN;

fn array<A: AsRef<[u8]>>(arguments: &[A]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", arguments.len()).into_bytes();
    for argument in arguments {
        let argument = argument.as_ref();
        out.extend(format!("${}\r\n", argument.len()).bytes());
        out.extend(argument);
        out.extend(b"\r\n");
    }
    out
}

/// Feeds the stream in chunks and returns everything parsed from it, and the
/// largest amount of input the parser left unconsumed.
fn parse_chunks(
    stream: &[u8],
    mut chunks: impl Iterator<Item = usize>,
) -> (Vec<Request>, Option<ProtocolError>, usize) {
    let mut parser = Parser::default();
    let mut input = BytesMut::new();
    let (mut requests, mut left, mut offset) = (Vec::new(), 0, 0);
    while offset < stream.len() {
        let take = chunks
            .next()
            .unwrap_or(usize::MAX)
            .clamp(1, stream.len() - offset);
        input.extend_from_slice(&stream[offset..offset + take]);
        offset += take;
        loop {
            match parser.parse(&mut input) {
                Ok(Some(request)) => requests.push(request),
                Ok(None) => break,
                Err(error) => return (requests, Some(error), left),
            }
        }
        left = left.max(input.len());
    }
    (requests, None, left)
}

fn parse(stream: &[u8]) -> (Vec<Request>, Option<ProtocolError>) {
    let (requests, error, _) = parse_chunks(stream, std::iter::empty());
    (requests, error)
}

fn command(command: Command) -> Request {
    Request::Command(command)
}

fn bytes(text: &'static str) -> Bytes {
    Bytes::from(text)
}

#[test]
fn every_command_in_one_pipeline() {
    let mut stream = array(&["PING"]);
    stream.extend(array(&["ping", "hi"]));
    stream.extend(array(&["SeT", "k", "v"]));
    stream.extend(array(&["get", "k"]));
    stream.extend(array(&["DEL", "k", "", "j"]));
    stream.extend(b"PING\r\n\r\nping inline\r\n");
    let (requests, error) = parse(&stream);
    assert_eq!(error, None);
    assert_eq!(
        requests,
        [
            command(Command::Ping(None)),
            command(Command::Ping(Some(bytes("hi")))),
            command(Command::Set {
                key: bytes("k"),
                value: bytes("v")
            }),
            command(Command::Get(bytes("k"))),
            command(Command::Del(vec![bytes("k"), bytes(""), bytes("j")])),
            command(Command::Ping(None)),
            command(Command::Ping(Some(bytes("inline")))),
        ]
    );
}

#[test]
fn what_is_rejected_leaves_the_stream_usable() {
    let cases: [(&[&str], Rejection); 11] = [
        (&["FLUSHALL"], Rejection::UnknownCommand),
        (&["COMMAND", "DOCS"], Rejection::UnknownCommand),
        (&["INCR", "k"], Rejection::UnknownCommand),
        (&["GET"], Rejection::WrongArity),
        (&["GET", "a", "b"], Rejection::WrongArity),
        (&["SET", "k"], Rejection::WrongArity),
        (&["SET", "k", "v", "EX", "1"], Rejection::UnsupportedOption),
        (&["DEL"], Rejection::WrongArity),
        (&["PING", "a", "b"], Rejection::WrongArity),
        (&["ECHO"], Rejection::WrongArity),
        (&["ECHO", "a", "b"], Rejection::WrongArity),
    ];
    for (arguments, rejection) in cases {
        let mut stream = array(arguments);
        stream.extend(array(&["PING"]));
        let (requests, error) = parse(&stream);
        assert_eq!(error, None, "{arguments:?}");
        assert_eq!(
            requests,
            [Request::Rejected(rejection), command(Command::Ping(None))],
            "{arguments:?}"
        );
    }
}

#[test]
fn limits_are_inclusive_and_the_excess_is_never_buffered() {
    let key = vec![b'k'; KEY];
    let value = vec![b'v'; VALUE];
    let (requests, _) = parse(&array(&[&b"SET"[..], &key, &value]));
    assert!(matches!(
        &requests[..],
        [Request::Command(Command::Set { key: k, value: v })]
            if k.len() == KEY && v.len() == VALUE
    ));

    let long_key = vec![b'k'; KEY + 1];
    let long_value = vec![b'v'; 4 * VALUE];
    for (arguments, rejection) in [
        (vec![&b"GET"[..], &long_key], Rejection::KeyTooLarge),
        (vec![b"SET", &long_key, b"v"], Rejection::KeyTooLarge),
        (vec![b"DEL", b"a", &long_key], Rejection::KeyTooLarge),
        (vec![b"SET", b"k", &long_value], Rejection::ValueTooLarge),
    ] {
        let mut stream = array(&arguments);
        stream.extend(array(&["PING"]));
        let (requests, error, left) = parse_chunks(&stream, std::iter::repeat(1000));
        assert_eq!(error, None);
        assert_eq!(
            requests,
            [Request::Rejected(rejection), command(Command::Ping(None))]
        );
        assert!(left < KEY + 1100, "{left} bytes held");
    }
}

#[test]
fn del_takes_a_bounded_number_of_keys() {
    for (keys, accepted) in [(MAX_DEL_KEYS, true), (MAX_DEL_KEYS + 1, false)] {
        let mut arguments = vec!["DEL"];
        arguments.resize(keys + 1, "k");
        let (requests, _) = parse(&array(&arguments));
        match &requests[..] {
            [Request::Command(Command::Del(parsed))] => assert!(accepted && parsed.len() == keys),
            [Request::Rejected(Rejection::TooManyKeys)] => assert!(!accepted),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn what_is_not_resp_is_an_error() {
    for stream in [
        &b"GET key\r\n"[..],
        b"*x\r\n",
        b"*2\n",
        b"*999999999\r\n",
        b"*-2\r\n",
        b"*1\r\n:1\r\n",
        b"*1\r\n$-1\r\n",
        b"*1\r\n$4\r\nPINGxx",
        b"*2\r\n$3\r\nGET\r\n$99999999999999999999999\r\n",
        b"*1\r\n$000000000000000000000000000000004\r\n",
        &[b'a'; 5000],
    ] {
        let (_, error) = parse(stream);
        assert!(error.is_some(), "{:?}", String::from_utf8_lossy(stream));
    }
}

#[test]
fn empty_arrays_are_ignored() {
    let mut stream = b"*0\r\n*-1\r\n".to_vec();
    stream.extend(array(&["PING"]));
    assert_eq!(parse(&stream), (vec![command(Command::Ping(None))], None));
}

fn argument() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => proptest::collection::vec(any::<u8>(), 0..20),
        1 => (KEY - 2..KEY + 3).prop_map(|len| vec![b'x'; len]),
    ]
}

fn request() -> impl Strategy<Value = Vec<u8>> {
    let name = prop_oneof!["get", "SET", "DEL", "ping", "nope"].prop_map(String::into_bytes);
    prop_oneof![
        8 => (name, proptest::collection::vec(argument(), 0..4)).prop_map(|(name, mut rest)| {
            rest.insert(0, name);
            array(&rest)
        }),
        1 => Just(b"PING\r\n".to_vec()),
        1 => proptest::collection::vec(any::<u8>(), 0..40),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn cutting_the_stream_changes_nothing(
        requests in proptest::collection::vec(request(), 1..8),
        chunks in proptest::collection::vec(1usize..50, 1..64),
    ) {
        let stream = requests.concat();
        let (whole, error) = parse(&stream);
        let (pieces, piecewise_error, _) = parse_chunks(&stream, chunks.into_iter().cycle());
        prop_assert_eq!(pieces, whole);
        prop_assert_eq!(piecewise_error, error);
    }
}

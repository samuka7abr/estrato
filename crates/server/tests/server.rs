//! The server over real sockets, on a real directory.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use estrato_engine::{Engine, Options};
use estrato_server::Limits;
use estrato_server::metrics::{self, Metrics};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// A hang is a failure, not a test that never ends.
const PATIENCE: Duration = Duration::from_secs(20);

struct Server {
    address: SocketAddr,
    engine: Arc<Engine>,
    metrics: Arc<Metrics>,
    stop: oneshot::Sender<()>,
    run: JoinHandle<anyhow::Result<()>>,
    _dir: tempfile::TempDir,
}

async fn start(max_connections: usize) -> Server {
    start_with(Limits::new(max_connections)).await
}

async fn start_with(limits: Limits) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::open(dir.path(), Options::default()).unwrap());
    let metrics = Arc::new(Metrics::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let run = tokio::spawn(estrato_server::run(
        listener,
        Arc::clone(&engine),
        Arc::clone(&metrics),
        limits,
        async move {
            let _ = stopped.await;
        },
    ));
    Server {
        address,
        engine,
        metrics,
        stop,
        run,
        _dir: dir,
    }
}

async fn connect(server: &Server) -> TcpStream {
    TcpStream::connect(server.address).await.unwrap()
}

fn array(arguments: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", arguments.len()).into_bytes();
    for argument in arguments {
        out.extend(format!("${}\r\n", argument.len()).bytes());
        out.extend(*argument);
        out.extend(b"\r\n");
    }
    out
}

fn bulk(value: &[u8]) -> Vec<u8> {
    let mut out = format!("${}\r\n", value.len()).into_bytes();
    out.extend(value);
    out.extend(b"\r\n");
    out
}

/// Reads exactly the expected bytes and compares.
async fn expect(client: &mut TcpStream, expected: &[u8]) {
    let mut got = vec![0; expected.len()];
    let mut len = 0;
    while len < got.len() {
        let read = timeout(PATIENCE, client.read(&mut got[len..]))
            .await
            .expect("no reply")
            .unwrap();
        assert!(read > 0, "closed after {:?}", text(&got[..len]));
        len += read;
        assert_eq!(text(&got[..len]), text(&expected[..len]));
    }
}

async fn expect_closed(client: &mut TcpStream) {
    let read = timeout(PATIENCE, client.read(&mut [0; 16])).await.unwrap();
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(2000)]).into_owned()
}

/// Sends from another task, so that a pipeline larger than the socket buffers
/// cannot block against its own replies.
async fn exchange(client: &mut TcpStream, request: Vec<u8>, expected: &[u8]) {
    let (mut reader, mut writer) = client.split();
    let send = async {
        writer.write_all(&request).await.unwrap();
    };
    let receive = async {
        let mut got = vec![0; expected.len()];
        timeout(PATIENCE, reader.read_exact(&mut got))
            .await
            .expect("no reply")
            .unwrap();
        assert!(got == expected, "{:?} != {:?}", text(&got), text(expected));
    };
    tokio::join!(send, receive);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pipeline_is_answered_in_order_and_reads_its_own_writes() {
    let server = start(16).await;
    let mut client = connect(&server).await;
    let mut request = Vec::new();
    let mut expected = Vec::new();
    for (arguments, reply) in [
        (vec![&b"GET"[..], b"a"], &b"$-1\r\n"[..]),
        (vec![b"SET", b"a", b"1"], b"+OK\r\n"),
        (vec![b"GET", b"other"], b"$-1\r\n"),
        (vec![b"GET", b"a"], b"$1\r\n1\r\n"),
        (vec![b"SET", b"a", b"2"], b"+OK\r\n"),
        (vec![b"PING"], b"+PONG\r\n"),
        (vec![b"SET", b"b", b""], b"+OK\r\n"),
        (vec![b"DEL", b"a", b"missing", b"b", b"a"], b":2\r\n"),
        (vec![b"GET", b"a"], b"$-1\r\n"),
        (vec![b"SET", b"a", b"3"], b"+OK\r\n"),
        (vec![b"NOPE"], b"-ERR unknown command\r\n"),
        (vec![b"DEL", b"a"], b":1\r\n"),
        (vec![b"PING", b"end"], b"$3\r\nend\r\n"),
    ] {
        request.extend(array(&arguments));
        expected.extend(reply);
    }
    exchange(&mut client, request, &expected).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelines_larger_than_every_buffer() {
    let server = start(16).await;
    let mut client = connect(&server).await;
    let value = vec![b'v'; 512];
    let large = vec![b'L'; 40_000];
    let (mut request, mut expected) = (Vec::new(), Vec::new());
    for i in 0..3000 {
        let key = format!("key:{i}");
        request.extend(array(&[b"SET", key.as_bytes(), &value]));
        expected.extend(b"+OK\r\n");
        // Every tenth is read back while later writes are pending.
        if i % 10 == 0 {
            let other = format!("large:{i}");
            request.extend(array(&[b"SET", other.as_bytes(), &large]));
            expected.extend(b"+OK\r\n");
            request.extend(array(&[b"GET", key.as_bytes()]));
            expected.extend(bulk(&value));
            request.extend(array(&[b"GET", other.as_bytes()]));
            expected.extend(bulk(&large));
        }
    }
    exchange(&mut client, request, &expected).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_of_the_largest_size_and_one_byte_more() {
    let server = start(16).await;
    let mut client = connect(&server).await;
    let value = vec![b'v'; estrato_engine::MAX_VALUE_LEN];
    exchange(&mut client, array(&[b"SET", b"big", &value]), b"+OK\r\n").await;
    exchange(&mut client, array(&[b"GET", b"big"]), &bulk(&value)).await;

    let over = vec![b'v'; estrato_engine::MAX_VALUE_LEN + 1];
    let mut request = array(&[b"SET", b"big", &over]);
    let key = vec![b'k'; estrato_engine::MAX_KEY_LEN + 1];
    request.extend(array(&[b"GET", &key]));
    request.extend(array(&[b"PING"]));
    let expected = b"-ERR value is larger than 1048576 bytes\r\n\
                     -ERR key is larger than 1024 bytes\r\n+PONG\r\n";
    exchange(&mut client, request, expected).await;
    assert_eq!(
        server.engine.get(b"big").unwrap().unwrap().len(),
        value.len()
    );
}

/// More large requests at once than there are slots for them.
#[tokio::test(flavor = "multi_thread")]
async fn large_requests_take_turns() {
    let server = start(64).await;
    let clients = (0..24u8).map(|i| {
        let address = server.address;
        tokio::spawn(async move {
            let mut client = TcpStream::connect(address).await.unwrap();
            let value = vec![i; 300_000];
            let key = [b'k', i];
            for _ in 0..3 {
                exchange(&mut client, array(&[b"SET", &key, &value]), b"+OK\r\n").await;
                exchange(&mut client, array(&[b"GET", &key]), &bulk(&value)).await;
            }
        })
    });
    for client in clients.collect::<Vec<_>>() {
        timeout(PATIENCE, client).await.unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_clients_share_commits_and_lose_nothing() {
    let server = start(64).await;
    let clients = (0..32).map(|client_id| {
        let address = server.address;
        tokio::spawn(async move {
            let mut client = TcpStream::connect(address).await.unwrap();
            for i in 0..100 {
                let key = format!("{client_id}:{i}");
                exchange(
                    &mut client,
                    array(&[b"SET", key.as_bytes(), key.as_bytes()]),
                    b"+OK\r\n",
                )
                .await;
                let mut request = array(&[b"DEL", key.as_bytes(), b"never"]);
                request.extend(array(&[b"SET", key.as_bytes(), b"last"]));
                exchange(&mut client, request, b":1\r\n+OK\r\n").await;
            }
        })
    });
    for client in clients.collect::<Vec<_>>() {
        timeout(PATIENCE, client).await.unwrap().unwrap();
    }
    for client_id in 0..32 {
        for i in 0..100 {
            let key = format!("{client_id}:{i}");
            let value = server.engine.get(key.as_bytes()).unwrap();
            assert_eq!(value.as_deref(), Some(&b"last"[..]), "{key}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_error_answers_what_came_before_and_closes() {
    let server = start(16).await;
    let mut client = connect(&server).await;
    let mut request = array(&[b"SET", b"k", b"v"]);
    request.extend(b"*1\r\n:5\r\n");
    request.extend(array(&[b"SET", b"k", b"never"]));
    client.write_all(&request).await.unwrap();
    expect(
        &mut client,
        b"+OK\r\n-ERR Protocol error: expected a bulk string\r\n",
    )
    .await;
    expect_closed(&mut client).await;
    assert_eq!(server.engine.get(b"k").unwrap(), Some("v".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_over_the_limit_is_turned_away() {
    let server = start(1).await;
    let mut first = connect(&server).await;
    first.write_all(b"PING\r\n").await.unwrap();
    expect(&mut first, b"+PONG\r\n").await;

    let mut second = connect(&server).await;
    expect(&mut second, b"-ERR max number of clients reached\r\n").await;
    expect_closed(&mut second).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_closes_idle_clients_and_returns() {
    let server = start(16).await;
    let mut client = connect(&server).await;
    exchange(&mut client, array(&[b"SET", b"k", b"v"]), b"+OK\r\n").await;
    server.stop.send(()).unwrap();
    timeout(PATIENCE, server.run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    expect_closed(&mut client).await;
}

/// The `redis-py` way: the whole pipeline is written before the first reply is
/// read, and both the requests and the replies are far larger than what the
/// sockets hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_pipeline_written_whole_before_reading_is_answered() {
    let server = start(16).await;
    let mut client = connect(&server).await;
    let value = vec![b'v'; 1024];
    exchange(&mut client, array(&[b"SET", b"k", &value]), b"+OK\r\n").await;

    let count = 200_000;
    let request = array(&[b"GET", b"k"]).repeat(count);
    timeout(PATIENCE, client.write_all(&request))
        .await
        .expect("the server stopped reading")
        .unwrap();
    let reply = bulk(&value);
    let mut got = vec![0; reply.len()];
    for i in 0..count {
        timeout(PATIENCE, client.read_exact(&mut got))
            .await
            .expect("no reply")
            .unwrap();
        assert!(got == reply, "reply {i}");
    }
}

/// Clients that ask for large values and never read them share one budget,
/// lose their connections and hold up nobody for long.
#[tokio::test(flavor = "multi_thread")]
async fn clients_that_do_not_read_are_disconnected() {
    let server = start_with(Limits {
        patience: Duration::from_millis(200),
        ..Limits::new(64)
    })
    .await;
    let value = vec![b'v'; estrato_engine::MAX_VALUE_LEN];
    let mut client = connect(&server).await;
    exchange(&mut client, array(&[b"SET", b"big", &value]), b"+OK\r\n").await;

    let mut stuck = Vec::new();
    // More than the sockets can absorb, and more clients than the budget for
    // large replies has room for.
    for _ in 0..20 {
        let mut client = connect(&server).await;
        let request = array(&[b"GET", b"big"]).repeat(32);
        client.write_all(&request).await.unwrap();
        stuck.push(client);
    }
    exchange(&mut client, array(&[b"GET", b"big"]), &bulk(&value)).await;
    // Reading any of them now would make it a client that reads again: wait
    // for the server to have closed all but ours.
    let closed = async {
        while !server
            .metrics
            .render(&server.engine.stats())
            .contains("\nestrato_connections 1\n")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(PATIENCE, closed).await.expect("still connected");
    for mut client in stuck {
        // What was on the way arrives, and then the end.
        let mut rest = Vec::new();
        let _ = timeout(PATIENCE, client.read_to_end(&mut rest))
            .await
            .expect("still open");
        assert!(rest.len() < 32 * value.len(), "{}", rest.len());
    }
}

/// A large request that trickles in gives its slot up, so the next one gets it.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_request_that_trickles_loses_its_slot() {
    let server = start_with(Limits {
        patience: Duration::from_millis(200),
        ..Limits::new(64)
    })
    .await;
    let header = b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$100000\r\n";
    let mut slow = Vec::new();
    for _ in 0..8 {
        let mut client = connect(&server).await;
        client.write_all(header).await.unwrap();
        slow.push(client);
    }
    let mut client = connect(&server).await;
    let value = vec![b'v'; 100_000];
    exchange(&mut client, array(&[b"SET", b"k", &value]), b"+OK\r\n").await;
    for mut client in slow {
        expect_closed(&mut client).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn echo_answers_with_its_argument() {
    let server = start(16).await;
    let mut client = connect(&server).await;
    let mut request = array(&[b"SET", b"k", b"v"]);
    request.extend(array(&[b"ECHO", b"the end"]));
    let mut expected = b"+OK\r\n".to_vec();
    expected.extend(bulk(b"the end"));
    exchange(&mut client, request, &expected).await;
}

async fn scrape(address: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    timeout(PATIENCE, stream.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    reply
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_are_served_over_http() {
    let server = start(16).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(metrics::serve(
        listener,
        Arc::clone(&server.metrics),
        Arc::clone(&server.engine),
    ));
    let mut client = connect(&server).await;
    let mut request = array(&[b"SET", b"k", b"v"]);
    request.extend(array(&[b"GET", b"k"]));
    exchange(&mut client, request, b"+OK\r\n$1\r\nv\r\n").await;

    let reply = scrape(address, "/metrics").await;
    assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
    for line in [
        "estrato_commands_total{command=\"set\"} 1",
        "estrato_commands_total{command=\"get\"} 1",
        "estrato_connections 1",
        "estrato_group_commit_writes_sum 1",
        "estrato_memtable_bytes{state=\"active\"} ",
        "estrato_resident_memory_bytes{kind=\"anon\"} ",
    ] {
        assert!(reply.contains(line), "{line} missing in {reply}");
    }
    assert!(scrape(address, "/").await.starts_with("HTTP/1.1 404"));
}

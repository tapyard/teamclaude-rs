//! The server and the client against peers that write bytes themselves.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use bytes::Bytes;
use futures_util::future::LocalBoxFuture;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

use super::client::{self, Agent, ClientRequest, RequestBody};
use super::io::{FirstEnd, Socket, SocketInfo, splice};
use super::server::{Handler, Handshake, Protocol, Request, Response, Server, ServerOptions};
use super::tls::{self, TlsOptions};
use super::{ByteStream, Headers};
use crate::clock;
use crate::error::Error;
use crate::support::{FakeUpstream, Gate, RawClient, Reply, closed_port, eventually, get, pass_time, within};
use crate::x509::generate_cert_chain;

async fn listen(server: &Server) -> u16 {
    server.listen(0, "127.0.0.1").await.unwrap().port()
}

fn url(text: &str) -> Url {
    Url::parse(text).unwrap()
}

// ── Server ───────────────────────────────────────────────────

#[tokio::test(flavor = "local")]
async fn a_connection_serves_several_requests_with_nodes_headers() {
    let server = Server::new(
        Rc::new(super::server::HandlerFn(async |mut req: Request, res: Response| {
            let body = req.read_body().await.unwrap();
            res.set_header("X-Early", "1");
            res.write_head(201, [("Content-Type", "text/plain"), ("x-url", req.url.as_str())]);
            res.end_with([req.method.as_bytes(), b" ", &body].concat());
        })),
        ServerOptions { keep_alive_timeout_ms: 120_000.0 },
    );
    let port = listen(&server).await;
    let _clock = clock::freeze(0.0);
    let mut client = RawClient::connect(port).await;
    client.request("POST", "/a?b=%20c", &[], b"hello").await;
    let first = client.read_response().await.unwrap();
    assert_eq!((first.status, first.text().as_str()), (201, "POST hello"));
    let names: Vec<&str> = first.headers.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["x-early", "content-type", "x-url", "date", "connection", "keep-alive", "transfer-encoding"]);
    assert_eq!(first.header("x-url").unwrap(), "/a?b=%20c");
    assert_eq!(first.header("date").unwrap(), "Thu, 01 Jan 1970 00:00:00 GMT");
    assert_eq!(first.header("keep-alive").unwrap(), "timeout=120");

    client.request("GET", "/", &[("connection", "close")], b"").await;
    let second = client.read_response().await.unwrap();
    assert_eq!((second.text().as_str(), second.header("connection").as_deref()), ("GET ", Some("close")));
    assert!(client.read_to_end().await.is_empty());
}

#[tokio::test(flavor = "local")]
async fn bad_requests_are_refused_before_the_handler() {
    let server = Server::from_fn(async |_req, res: Response| res.end());
    let port = listen(&server).await;
    for (request, status) in [
        ("GET / HTTP/1.1\r\n\r\n".to_string(), 400),
        ("nonsense\r\n\r\n".to_string(), 400),
        (format!("GET / HTTP/1.1\r\nhost: x\r\nbig: {}\r\n\r\n", "x".repeat(20_000)), 431),
        // HTTP/1.0 has no Host to miss.
        ("GET / HTTP/1.0\r\n\r\n".to_string(), 200),
    ] {
        let mut client = RawClient::connect(port).await;
        client.send(&request).await;
        assert_eq!(client.read_response().await.unwrap().status, status, "{}", &request[..14]);
    }
}

/// Node's parser answers all of these with 400. After each the connection closes: what follows is of unknown meaning.
#[tokio::test(flavor = "local")]
async fn a_request_another_parser_could_read_differently_is_refused() {
    let urls: Rc<RefCell<Vec<String>>> = Rc::default();
    let seen = urls.clone();
    let server = Server::from_fn(move |req: Request, res: Response| {
        seen.borrow_mut().push(format!("{} {}", req.method, req.url));
        async move { res.end_with("ok") }
    });
    let port = listen(&server).await;
    for bad in [
        "get /bad HTTP/1.1\r\nhost: x\r\ncontent-length: 3\r\n\r\nabc",
        "FETCH /bad HTTP/1.1\r\nhost: x\r\n\r\n",
        "POST /bad HTTP/1.1\r\nhost: x\r\ncontent-length: 4\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
        "POST /bad HTTP/1.1\r\nhost: x\r\ntransfer-encoding: chunked\r\ncontent-length: 4\r\n\r\n0\r\n\r\n",
        "POST /bad HTTP/1.1\r\nhost: x\r\ncontent-length: 3\r\ncontent-length: 3\r\n\r\nabc",
        "POST /bad HTTP/1.1\r\nhost: x\r\ntransfer-encoding: chunked\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
        "GET /bad HTTP/1.1\nhost: x\r\n\r\n",
        "GET /bad HTTP/1.1\r\nhost: x\n\r\n",
        "GET /bad HTTP/1.1\r\nhost: x\r\n\n",
    ] {
        // Behind a good one, whose answer goes out first.
        let mut client = RawClient::connect(port).await;
        client.send(format!("POST /good HTTP/1.1\r\nhost: x\r\ncontent-length: 5\r\n\r\nget \n{bad}")).await;
        assert_eq!(client.read_response().await.unwrap().text(), "ok", "{bad:?}");
        let refused = client.read_head().await.unwrap();
        assert!(refused.starts_with("HTTP/1.1 400 Bad Request\r\nconnection: close"), "{bad:?}: {refused}");
        assert!(client.read_to_end().await.is_empty());
    }
    assert!(urls.borrow().iter().all(|url| url == "POST /good"), "{urls:?}");
}

#[tokio::test(flavor = "local")]
async fn a_chunked_body_that_cannot_be_decoded_is_a_bad_request() {
    let errors: Rc<RefCell<Vec<(String, bool)>>> = Rc::default();
    let seen = errors.clone();
    let server = Server::from_fn(move |mut req: Request, res: Response| {
        let seen = seen.clone();
        async move {
            if req.url == "/begun" {
                res.write("part").await;
            }
            let err = req.read_body().await.unwrap_err();
            res.closed().await;
            seen.borrow_mut().push((err.message.clone(), res.client_gone()));
            res.send_json(502, &json!({}));
        }
    });
    let port = listen(&server).await;
    let head = |url: &str| format!("POST {url} HTTP/1.1\r\nhost: x\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n");
    let mut client = RawClient::connect(port).await;
    client.send(head("/")).await;
    client.send("zz\r\n").await;
    assert_eq!(client.read_to_end().await, b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");

    // Nothing can be added to an answer that has begun: it is cut.
    let mut client = RawClient::connect(port).await;
    client.send(head("/begun")).await;
    client.read_until("part").await;
    client.send("3\r\nabcd\r\n").await;
    let rest = String::from_utf8(client.read_to_end().await).unwrap();
    assert!(!rest.contains("400") && !rest.contains("0\r\n\r\n"), "{rest:?}");
    assert_eq!(*errors.borrow(), [("aborted".to_string(), true), ("aborted".to_string(), true)]);
}

/// Node's `headersTimeout` and `requestTimeout`.
#[tokio::test(flavor = "local")]
async fn a_request_that_never_arrives_whole_is_given_up() {
    let handled = Rc::new(Cell::new(0));
    let done = handled.clone();
    let options = ServerOptions { keep_alive_timeout_ms: 1e7 };
    let handler = async move |mut req: Request, res: Response| {
        let read = req.read_body().await;
        assert_eq!((read.is_err(), res.client_gone()), (true, true));
        done.set(done.get() + 1);
    };
    let handler = Rc::new(handler);
    let server = Server::new(
        Rc::new(super::server::HandlerFn(move |req, res| {
            let handler = handler.clone();
            async move { handler(req, res).await }
        })),
        options,
    );
    let port = listen(&server).await;
    for (sent, limit, handled_then) in [
        ("GET / HTTP/1.1\r\nhost: x\r\n", 90_000.0, 0),
        ("POST / HTTP/1.1\r\nhost: x\r\ncontent-length: 1000\r\n\r\n{", 330_000.0, 1),
        ("POST / HTTP/1.1\r\nhost: x\r\ntransfer-encoding: chunked\r\n\r\n1\r\n{\r\n", 330_000.0, 2),
    ] {
        let mut client = RawClient::connect(port).await;
        // An idle connection has the keep-alive timeout only: the limit runs from the first byte.
        client.send("\r\n").await;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        pass_time(400_000.0).await;
        client.send(sent).await;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        pass_time(limit - 1000.0).await;
        // Bytes that trickle in do not put it off.
        client.send("a").await;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        assert_eq!(server.connection_count(), 1);
        pass_time(1000.0).await;
        assert_eq!(client.read_to_end().await, b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n");
        eventually("the connection to be gone", || server.connection_count() == 0).await;
        assert_eq!(handled.get(), handled_then);
    }
}

#[tokio::test(flavor = "local")]
async fn no_limit_runs_while_the_client_is_not_the_one_waited_for() {
    let gate = Gate::new();
    let hold = gate.clone();
    let server = Server::from_fn(move |mut req: Request, res: Response| {
        let hold = hold.clone();
        async move {
            // `/unread`: a relay whose upstream takes nothing more for now.
            if req.url == "/unread" {
                req.body.next().await.unwrap().unwrap();
            } else {
                req.read_body().await.unwrap();
            }
            hold.opened().await;
            let rest = req.read_body().await.unwrap();
            res.end_with(format!("{} {}", req.url, rest.len()));
        }
    });
    let port = listen(&server).await;
    let mut long = RawClient::connect(port).await;
    // The next request has begun, and is waited for only after the answer to this one.
    long.send("POST /long HTTP/1.1\r\nhost: x\r\ncontent-length: 2\r\n\r\n{}GET /ne").await;
    let mut unread = RawClient::connect(port).await;
    unread.send("POST /unread HTTP/1.1\r\nhost: x\r\ncontent-length: 6\r\n\r\nabc").await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    pass_time(3_600_000.0).await;
    gate.open();
    assert_eq!(long.read_response().await.unwrap().text(), "/long 0");
    unread.send("def").await;
    assert_eq!(unread.read_response().await.unwrap().text(), "/unread 3");
    long.send("xt HTTP/1.1\r\nhost: x\r\n\r\n").await;
    assert_eq!(long.read_response().await.unwrap().text(), "/next 0");
}

#[tokio::test(flavor = "local")]
async fn a_write_waits_for_a_slow_client() {
    let written = Rc::new(Cell::new(0));
    let progress = written.clone();
    let server = Server::from_fn(move |_req, res: Response| {
        let progress = progress.clone();
        async move {
            for _ in 0..400 {
                if !res.write(vec![b'x'; 64 * 1024]).await {
                    return;
                }
                progress.set(progress.get() + 1);
            }
            res.end();
        }
    });
    let port = listen(&server).await;
    let mut client = RawClient::connect(port).await;
    client.request("GET", "/", &[], b"").await;
    client.read_head().await.unwrap();
    // The writer stops once the socket buffers are full; wait until it has stood still.
    let mut last = 0;
    let mut still = 0;
    while still < 20 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        still = if written.get() == last { still + 1 } else { 0 };
        last = written.get();
    }
    assert!(last < 400, "25 MiB went out unread");
    let mut body = client;
    let rest = async {
        let mut buf = vec![0; 256 * 1024];
        while written.get() < 400 {
            assert!(body.stream.read(&mut buf).await.unwrap() > 0);
        }
    };
    within("the writer to go on", rest).await;
}

#[tokio::test(flavor = "local")]
async fn a_client_that_leaves_is_noticed_before_and_during_the_answer() {
    let events: Rc<RefCell<Vec<String>>> = Rc::default();
    let log = events.clone();
    let server = Server::from_fn(move |req: Request, res: Response| {
        let log = log.clone();
        async move {
            if req.url == "/stream" {
                assert!(res.write("first").await);
            }
            res.closed().await;
            assert!(res.client_gone() && !res.writable_ended());
            assert!(!res.write("late").await);
            log.borrow_mut().push(req.url);
        }
    });
    let port = listen(&server).await;
    let mut waiting = RawClient::connect(port).await;
    waiting.request("POST", "/head", &[], b"{}").await;
    let mut reading = RawClient::connect(port).await;
    reading.request("GET", "/stream", &[], b"").await;
    reading.read_until("first").await;
    drop(waiting);
    reading.reset();
    crate::support::eventually("both handlers to finish", || events.borrow().len() == 2).await;
    within("the connections to go", async {
        server.close();
        server.closed().await;
    })
    .await;
}

#[tokio::test(flavor = "local")]
async fn a_finished_answer_is_closed_but_nobody_is_gone() {
    let gone = Rc::new(Cell::new(None));
    let seen = gone.clone();
    let server = Server::from_fn(move |_req, res: Response| {
        let seen = seen.clone();
        async move {
            res.send_json(200, &json!({"ok": true}));
            res.closed().await;
            seen.set(Some(res.client_gone()));
        }
    });
    let port = listen(&server).await;
    assert_eq!(get(port, "/", &[]).await.json(), json!({"ok": true}));
    crate::support::eventually("the close event", || gone.get().is_some()).await;
    assert_eq!(gone.get(), Some(false));
}

#[tokio::test(flavor = "local")]
async fn destroy_and_a_dropped_response_cut_the_connection() {
    let server = Server::from_fn(async |req: Request, res: Response| match req.url.as_str() {
        "/before" => res.destroy(),
        "/head" => {
            res.write_head(200, [("a", "1")]);
            assert!(res.headers_sent());
            res.destroy();
        }
        "/dropped" => drop(res),
        _ => {
            res.write("partial").await;
            res.destroy();
        }
    });
    let port = listen(&server).await;
    for path in ["/before", "/head", "/dropped"] {
        let mut client = RawClient::connect(port).await;
        client.request("GET", path, &[], b"").await;
        assert!(client.read_to_end().await.is_empty(), "{path}");
    }
    let cut = get(port, "/middle", &[]).await;
    assert_eq!((cut.text().as_str(), cut.complete), ("partial", false));
}

#[tokio::test(flavor = "local")]
async fn a_413_sent_before_the_body_was_read_arrives() {
    let server = Server::from_fn(async |mut req: Request, res: Response| {
        req.body.next().await.unwrap().unwrap();
        res.send_json(413, &json!({"error": "too large"}));
        res.closed().await;
        req.destroy();
    });
    let port = listen(&server).await;
    let mut client = RawClient::connect(port).await;
    client.send("POST / HTTP/1.1\r\nhost: x\r\ncontent-length: 100000000\r\n\r\n").await;
    client.send(vec![b'x'; 1_000_000]).await;
    let response = client.read_response().await.unwrap();
    assert_eq!((response.status, response.complete), (413, true));
}

#[tokio::test(flavor = "local")]
async fn close_lets_the_answer_in_flight_finish_and_drops_idle_connections() {
    let gate = Gate::new();
    let hold = gate.clone();
    let server = Server::from_fn(move |_req, res: Response| {
        let hold = hold.clone();
        async move {
            res.write("one ").await;
            hold.opened().await;
            res.end_with("two");
        }
    });
    let port = listen(&server).await;
    let mut idle = RawClient::connect(port).await;
    let mut busy = RawClient::connect(port).await;
    busy.request("GET", "/", &[], b"").await;
    busy.read_until("one ").await;
    server.close();
    assert!(idle.read_to_end().await.is_empty());
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err(), "no longer accepting");
    assert_eq!(server.connection_count(), 1);
    gate.open();
    let rest = String::from_utf8(busy.read_to_end().await).unwrap();
    assert!(rest.contains("two") && rest.ends_with("0\r\n\r\n"), "{rest:?}");
    within("the server to close", server.closed()).await;
}

#[tokio::test(flavor = "local")]
async fn close_all_connections_cuts_a_running_answer() {
    let server = Server::from_fn(async |_req, res: Response| {
        res.write("one").await;
        res.closed().await;
    });
    let port = listen(&server).await;
    let mut client = RawClient::connect(port).await;
    client.request("GET", "/", &[], b"").await;
    client.read_until("one").await;
    server.close();
    server.close_all_connections();
    assert!(client.read_to_end().await.is_empty());
    within("the server to close", server.closed()).await;
}

#[tokio::test(flavor = "local")]
async fn listen_reports_a_taken_port_like_node() {
    let first = Server::from_fn(async |_req, res: Response| res.end());
    let port = listen(&first).await;
    let err = Server::from_fn(async |_req, res: Response| res.end()).listen(port, "127.0.0.1").await.unwrap_err();
    assert_eq!(err.message, format!("listen EADDRINUSE: address already in use 127.0.0.1:{port}"));
    assert!(err.is("EADDRINUSE"));
}

struct RawHandler;

impl Handler for RawHandler {
    fn request(self: Rc<Self>, _req: Request, res: Response) -> LocalBoxFuture<'static, ()> {
        Box::pin(async move { res.end_with("plain") })
    }

    fn takes_upgrades(&self) -> bool {
        true
    }

    fn upgrade(self: Rc<Self>, handshake: Handshake) -> LocalBoxFuture<'static, ()> {
        Box::pin(async move {
            let Handshake { request, mut socket } = handshake;
            if request.url == "/no" {
                return socket.refuse("401 Unauthorized").await;
            }
            socket.write_text("HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\n\r\n").await;
            let mut buf = [0; 5];
            socket.read_exact(&mut buf).await.unwrap();
            socket.write_all(&buf).await.unwrap();
        })
    }

    fn connect(self: Rc<Self>, handshake: Handshake) -> LocalBoxFuture<'static, ()> {
        Box::pin(async move {
            let Handshake { request, mut socket } = handshake;
            assert_eq!(socket.info.listener.as_ref().unwrap().port.get(), socket.info.local_port);
            let (host, port) = request.url.split_once(':').unwrap();
            let target = tokio::net::TcpStream::connect((host, port.parse().unwrap())).await.unwrap();
            socket.write_text("HTTP/1.1 200 Connection Established\r\n\r\n").await;
            splice(socket, Socket::from_tcp(target), FirstEnd::HalfClose, None).await;
        })
    }
}

#[tokio::test(flavor = "local")]
async fn upgrade_and_connect_hand_over_the_raw_socket_with_what_was_read_ahead() {
    let server = Server::new(Rc::new(RawHandler), ServerOptions::default());
    let port = listen(&server).await;
    let upgrade =
        |path: &str| format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\r\n");

    let mut client = RawClient::connect(port).await;
    // Also as the second request of a connection, and with the first frame in the same packet.
    client.request("GET", "/", &[], b"").await;
    assert_eq!(client.read_response().await.unwrap().text(), "plain");
    client.send(format!("{}hello", upgrade("/ws"))).await;
    assert_eq!(client.read_head().await.unwrap(), "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade");
    assert_eq!(client.read_exactly(5).await, b"hello");

    let mut client = RawClient::connect(port).await;
    client.send(upgrade("/no")).await;
    assert_eq!(client.read_to_end().await, b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n");

    let target = FakeUpstream::start(|_| Reply::full(200, &[], "through")).await;
    let mut client = RawClient::connect(port).await;
    client.send(format!("CONNECT 127.0.0.1:{} HTTP/1.1\r\nhost: x\r\n\r\n", target.port)).await;
    assert_eq!(client.read_head().await.unwrap(), "HTTP/1.1 200 Connection Established");
    client.request("GET", "/", &[], b"").await;
    assert_eq!(client.read_response().await.unwrap().text(), "through");
}

#[tokio::test(flavor = "local")]
async fn http2_over_tls_shares_the_handler() {
    let chain = generate_cert_chain(&["h2.test".to_string()]).unwrap();
    let config = tls::server_config(&chain.leaf_cert_pem, &chain.leaf_key_pem, &["h2", "http/1.1"]).unwrap();
    let server = Server::from_fn(async |mut req: Request, res: Response| {
        if req.url == "/cut" {
            res.write("part").await;
            return res.destroy();
        }
        let body = req.read_body().await.unwrap();
        let seen = format!("{} {:?} {}", req.http_version_major, req.authority, body.len());
        res.write_head(200, [("connection", "close"), ("transfer-encoding", "chunked"), ("x-seen", seen.as_str())]);
        res.end_with(body);
    });
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let serving = server.clone();
    tokio::task::spawn_local(async move {
        let accepted = tls::accept(Box::new(server_io), config).await.unwrap();
        assert_eq!((accepted.alpn.as_deref(), accepted.server_name.as_deref()), (Some("h2"), Some("h2.test")));
        serving.serve(accepted.io, SocketInfo::default(), Protocol::Http2);
    });

    let stream = h2_client_stream(client_io, &chain.ca_cert_pem).await;
    let (mut send, connection) =
        hyper::client::conn::http2::handshake(Exec, hyper_util::rt::TokioIo::new(stream)).await.unwrap();
    tokio::task::spawn_local(async move {
        let _ = connection.await;
    });
    let request = |path: &str, body: &'static str| {
        http::Request::post(format!("https://h2.test{path}"))
            .body(super::body::OutgoingBody::from(super::Parts::from(body)))
            .unwrap()
    };
    let (one, two) =
        tokio::join!(send.clone().send_request(request("/a", "one")), send.send_request(request("/b", "two!")));
    let one = one.unwrap();
    assert_eq!(one.headers()["x-seen"], "2 Some(\"h2.test\") 3");
    assert!(!one.headers().contains_key("connection") && !one.headers().contains_key("transfer-encoding"));
    assert_eq!(two.unwrap().headers()["x-seen"], "2 Some(\"h2.test\") 4");

    let mut cut = send.send_request(request("/cut", "")).await.unwrap().into_body();
    let frames = async {
        loop {
            let frame = std::future::poll_fn(|cx| http_body::Body::poll_frame(std::pin::Pin::new(&mut cut), cx)).await;
            match frame {
                Some(Ok(_)) => {}
                other => return other.is_some(),
            }
        }
    };
    assert!(within("the reset", frames).await, "a destroyed h2 answer ends in an error");
}

/// The crate's own client offers http/1.1 only, so the test brings its own h2 one.
async fn h2_client_stream(
    io: tokio::io::DuplexStream,
    ca: &str,
) -> tokio_rustls::client::TlsStream<tokio::io::DuplexStream> {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from_pem_slice(ca.as_bytes()).unwrap()).unwrap();
    let mut config = tls::client_config_for_tests(roots);
    config.alpn_protocols = vec![b"h2".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    connector.connect("h2.test".try_into().unwrap(), io).await.unwrap()
}

#[derive(Clone)]
struct Exec;

impl<F: Future<Output: 'static> + 'static> hyper::rt::Executor<F> for Exec {
    fn execute(&self, future: F) {
        tokio::task::spawn_local(future);
    }
}

#[tokio::test(flavor = "local")]
async fn a_detached_response_stands_in_for_a_client() {
    let (res, mut client) = Response::detached();
    res.set_header("a", "1");
    assert!(!res.headers_sent());
    res.push(Bytes::from_static(b"x"));
    res.end();
    assert_eq!(client.head().await.unwrap(), (200, Headers::from([("a", "1")])));
    assert_eq!(client.body().await.unwrap(), "x");
    assert!(!res.client_gone());

    let (res, mut client) = Response::detached();
    let left = res.departure_signal(Error::coded("LEFT", "left"));
    client.disconnect();
    res.closed().await;
    assert!(res.client_gone());
    assert!(within("the signal", left.wait()).await.is("LEFT"));

    let (res, mut client) = Response::detached();
    let left = res.departure_signal(Error::new("left"));
    res.push(Bytes::from_static(b"x"));
    res.destroy();
    assert!(client.body().await.is_err());
    drop(client);
    tokio::task::yield_now().await;
    assert!(res.client_gone() && !left.aborted(), "a cut of ours is no departure");
}

// ── Client ───────────────────────────────────────────────────

async fn text(request: ClientRequest) -> String {
    client::request(request).await.unwrap().body.text().await.unwrap()
}

#[tokio::test(flavor = "local")]
async fn connections_are_reused_after_a_whole_body_only() {
    let upstream = FakeUpstream::start(|req| match req.path.as_str() {
        "/stream" => Reply::sse().chunk("a").stall(),
        "/hint" => Reply::full(200, &[("keep-alive", "timeout=1")], "hint"),
        "/last" => Reply::full(200, &[("connection", "close")], "last").close(),
        path => Reply::full(200, &[], path.to_string()),
    })
    .await;
    let agent = Agent::pool();
    let fetch = |path: &str| ClientRequest::get(url(&format!("{}{path}", upstream.url())), agent.clone());
    assert_eq!(text(fetch("/1?x=y")).await, "/1?x=y");
    assert_eq!(text(fetch("/2")).await, "/2");
    assert_eq!(upstream.connections(), 1);
    assert_eq!(upstream.requests()[0].header("connection"), Some("keep-alive"));
    assert_eq!(upstream.requests()[0].header("host").unwrap(), format!("127.0.0.1:{}", upstream.port));

    let mut stream = client::request(fetch("/stream")).await.unwrap();
    assert_eq!(stream.body.next().await.unwrap().unwrap(), "a");
    drop(stream);
    upstream.all_closed().await;
    assert_eq!(text(fetch("/3")).await, "/3");
    assert_eq!(upstream.connections(), 2, "the abandoned stream took its connection with it");

    // One the server is about to close by its own word is not used again.
    assert_eq!(text(fetch("/hint")).await, "hint");
    assert_eq!(text(fetch("/4")).await, "/4");
    assert_eq!(upstream.connections(), 3);
    assert_eq!(text(fetch("/last")).await, "last");
    assert_eq!(text(fetch("/5")).await, "/5");
    assert_eq!(upstream.connections(), 4);
}

#[tokio::test(flavor = "local")]
async fn an_idle_connection_is_closed_when_its_time_is_up() {
    let upstream = FakeUpstream::start(|_| Reply::full(200, &[], "ok")).await;
    let pool = client::Pool::new(TlsOptions::default(), Some(20.0));
    assert_eq!(text(ClientRequest::get(url(&upstream.url()), Agent::Pool(pool.clone()))).await, "ok");
    assert_eq!(pool.idle_count(), 1);
    upstream.all_closed().await;
    assert_eq!(pool.idle_count(), 0);
}

#[tokio::test(flavor = "local")]
async fn bodies_are_framed_like_nodes() {
    let upstream = FakeUpstream::start(|_| Reply::full(200, &[], "")).await;
    let agent = Agent::pool();
    let post = |body| ClientRequest {
        method: "POST".into(),
        body,
        headers: Headers::from([("x-a", "1")]),
        ..ClientRequest::get(url(&upstream.url()), agent.clone())
    };
    let (tx, stream) = ByteStream::channel();
    tx.send(Ok(Bytes::from_static(b"str"))).unwrap();
    tx.send(Ok(Bytes::from_static(b"eam"))).unwrap();
    drop(tx);
    for body in [RequestBody::Empty, RequestBody::Full("full".into()), RequestBody::Stream(stream)] {
        client::request(post(body)).await.unwrap();
    }
    let seen: Vec<_> = upstream
        .requests()
        .iter()
        .map(|r| {
            (r.header("content-length").map(str::to_string), r.header("transfer-encoding").is_some(), r.body.clone())
        })
        .collect();
    assert_eq!(seen[0], (Some("0".into()), false, Bytes::new()));
    assert_eq!(seen[1], (Some("4".into()), false, "full".into()));
    assert_eq!(seen[2], (None, true, "stream".into()));
}

/// What is announced and not sent, a kept connection's next request is read as.
#[tokio::test(flavor = "local")]
async fn the_length_said_is_that_of_the_body_sent() {
    let upstream = FakeUpstream::start(|req| Reply::full(200, &[], req.path.clone())).await;
    let agent = Agent::pool();
    let full = || RequestBody::Full("full".into());
    let cases = [
        ("GET", RequestBody::Empty, None),
        ("get", RequestBody::Empty, None),
        ("HEAD", RequestBody::Empty, None),
        ("GET", RequestBody::Full(Bytes::new().into()), None),
        ("DELETE", RequestBody::Empty, Some("0")),
        ("OPTIONS", RequestBody::Empty, Some("0")),
        ("POST", RequestBody::Empty, Some("0")),
        ("POST", full(), Some("4")),
        ("DELETE", full(), Some("4")),
    ];
    let count = cases.len();
    for (n, (method, body, length)) in cases.into_iter().enumerate() {
        for said in [("content-length", "9"), ("transfer-encoding", "chunked")] {
            let request = ClientRequest {
                method: method.into(),
                body: match &body {
                    RequestBody::Full(bytes) => RequestBody::Full(bytes.clone()),
                    _ => RequestBody::Empty,
                },
                headers: Headers::from([said, ("x-last", "1")]),
                ..ClientRequest::get(url(&format!("{}/{n}", upstream.url())), agent.clone())
            };
            // One told of a body that does not come waits for it.
            let answer = within("the answer", client::request(request)).await.unwrap();
            if method == "HEAD" {
                // The stand-in answers with a body all the same, and the connection is given up.
                continue;
            }
            assert_eq!(answer.body.text().await.unwrap(), format!("/{n}"));
            let seen = upstream.requests().pop().unwrap();
            // Without one said, a method that usually has no body says nothing.
            let expected = length.filter(|l| *l != "0" || said.0 == "content-length" || method == "POST");
            assert_eq!(seen.header("content-length"), expected, "{method} {said:?}");
            assert_eq!(seen.header("transfer-encoding"), None);
            assert_eq!(seen.body.len(), length.map_or(0, |l| l.parse().unwrap()));
        }
    }
    assert_eq!(upstream.requests().len(), 2 * count);
}

#[tokio::test(flavor = "local")]
async fn transport_failures_carry_nodes_codes() {
    let upstream = FakeUpstream::start(|req| match req.path.as_str() {
        "/hangup" => Reply::default().close(),
        "/reset" => Reply::default().reset(),
        "/garbage" => Reply::raw("BLAH\r\n\r\n").close(),
        "/cut" => Reply::chunked(200, &[]).chunk("a").close(),
        _ => Reply::raw("HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nabc").close(),
    })
    .await;
    let failure = async |path: &str| -> Error {
        let request = ClientRequest::get(url(&format!("{}{path}", upstream.url())), Agent::pool());
        match client::request(request).await {
            Err(err) => err,
            Ok(response) => response.body.bytes().await.unwrap_err(),
        }
    };
    for (path, code, message) in [
        ("/hangup", "ECONNRESET", "socket hang up"),
        ("/reset", "ECONNRESET", "read ECONNRESET"),
        ("/garbage", "HPE_INVALID_CONSTANT", "Parse Error"),
        ("/cut", "ECONNRESET", "aborted"),
        ("/short", "ECONNRESET", "aborted"),
    ] {
        let err = failure(path).await;
        assert!(err.is(code) && err.message.starts_with(message), "{path}: {err:?}");
    }
    let port = closed_port().await;
    let refused = client::request(ClientRequest::get(url(&format!("http://127.0.0.1:{port}/")), Agent::pool())).await;
    assert_eq!(refused.err().unwrap().message, format!("connect ECONNREFUSED 127.0.0.1:{port}"));
}

#[tokio::test(flavor = "local")]
async fn a_connection_closed_while_idle_is_replaced_without_an_error() {
    let gate = Gate::new();
    let hold = gate.clone();
    let upstream = FakeUpstream::start(move |req| match req.path.as_str() {
        "/1" => Reply::full(200, &[], "1").wait(&hold).close(),
        _ => Reply::full(200, &[], "2"),
    })
    .await;
    let agent = Agent::pool();
    let fetch = |path: &str| ClientRequest::get(url(&format!("{}{path}", upstream.url())), agent.clone());
    assert_eq!(text(fetch("/1")).await, "1");
    gate.open();
    upstream.all_closed().await;
    assert_eq!(text(fetch("/2")).await, "2");
    assert_eq!(upstream.requests().len(), 2, "sent once");
}

#[tokio::test(flavor = "local")]
async fn a_101_gives_the_socket_and_the_bytes_behind_the_head() {
    let upstream = FakeUpstream::start(|_| {
        Reply::raw("HTTP/1.1 101 Switching\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\nahead").stall()
    })
    .await;
    let mut request = ClientRequest::get(url(&format!("{}/ws", upstream.url())), Agent::pool());
    request.headers = Headers::from([("connection", "Upgrade"), ("upgrade", "websocket")]);
    let response = client::request(request).await.unwrap();
    assert_eq!((response.status, response.status_text.as_str()), (101, "Switching"));
    let mut socket = response.upgrade.unwrap().socket().await.unwrap();
    let mut ahead = [0; 5];
    socket.read_exact(&mut ahead).await.unwrap();
    assert_eq!(&ahead, b"ahead");
    assert_eq!(upstream.open_connections(), 1);
    drop(socket);
    upstream.all_closed().await;
}

#[tokio::test(flavor = "local")]
async fn tls_verifies_the_chain_and_the_name() {
    let chain = generate_cert_chain(&["localhost".to_string()]).unwrap();
    let upstream =
        FakeUpstream::start_tls(&chain.leaf_cert_pem, &chain.leaf_key_pem, |_| Reply::full(200, &[], "tls")).await;
    let trusting = Agent::Pool(client::Pool::new(TlsOptions { ca: Some(chain.ca_cert_pem) }, None));
    let request = |host: &str, agent: &Agent| {
        ClientRequest::get(url(&format!("https://{host}:{}/", upstream.port)), agent.clone())
    };
    assert_eq!(text(request("localhost", &trusting)).await, "tls");
    assert_eq!(text(request("localhost", &trusting)).await, "tls");
    assert_eq!(upstream.connections(), 1);
    let wrong_name = client::request(request("127.0.0.1", &trusting)).await.err().unwrap();
    assert!(wrong_name.is("ERR_TLS_CERT_ALTNAME_INVALID"), "{wrong_name:?}");
    let untrusted = client::request(request("localhost", &Agent::pool())).await.err().unwrap();
    assert_eq!(untrusted.message, "unable to verify the first certificate");
}

#[tokio::test(flavor = "local")]
async fn headers_that_cannot_be_sent_are_a_type_error() {
    let mut request = ClientRequest::get(url("http://127.0.0.1:1/"), Agent::pool());
    request.headers = Headers::from([("x", "a\r\nb")]);
    let err = client::request(request).await.err().unwrap();
    assert_eq!((err.name.as_ref(), err.code()), ("TypeError", Some("ERR_INVALID_CHAR")));
}

#[test]
fn a_body_in_parts_is_cut_and_overwritten_without_a_copy() {
    let whole = Bytes::from_static(b"0123456789");
    let parts: super::Parts =
        [whole.slice(0..4), Bytes::new(), whole.slice(4..5), whole.slice(5..10)].into_iter().collect();
    assert_eq!((parts.len(), parts.iter().count(), parts.whole()), (10, 3, whole.clone()));
    assert!(super::Parts::from(whole.clone()).is_just(&whole) && !parts.is_just(&whole));
    assert!(super::Parts::from("").is_empty() && super::Parts::from("").is_just(&Bytes::new()));
    for (from, to) in [(0, 0), (0, 10), (3, 6), (4, 5), (9, 99), (10, 11)] {
        let slice = parts.slice(from..to);
        assert_eq!(slice.whole(), whole[from.min(10)..to.min(10)], "{from}..{to}");
        assert_eq!(slice.apart_from(&whole), 0);
    }
    for at in 0..9 {
        let out = parts.overwritten(at, Bytes::from_static(b"ab"));
        let expected = [&whole[..at], b"ab", &whole[at + 2..]].concat();
        assert_eq!((out.whole(), out.apart_from(&whole)), (Bytes::from(expected), 2), "{at}");
    }
}

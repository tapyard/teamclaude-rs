//! Outgoing proxies that note what they are asked for and then relay.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};

struct Listening {
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Run `serve` for each connection until dropped.
async fn listen<F, Fut>(serve: F) -> Listening
where
    F: Fn(TcpStream) -> Fut + 'static,
    Fut: Future<Output = Option<()>> + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback port");
    let port = listener.local_addr().expect("a bound address").port();
    let task = tokio::task::spawn_local(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            connections.spawn_local(serve(stream));
        }
    });
    Listening { port, task }
}

async fn relay(mut client: TcpStream, host: &str, port: u16, established: &[u8]) -> Option<()> {
    let mut target = TcpStream::connect((host, port)).await.ok()?;
    client.write_all(established).await.ok()?;
    copy_bidirectional(&mut client, &mut target).await.ok().map(|_| ())
}

/// What each CONNECT asked for: `host:port`, and the credentials it carried.
type Connects = Rc<RefCell<Vec<(String, Option<String>)>>>;

/// An HTTP CONNECT proxy.
pub struct ConnectProxy {
    listening: Listening,
    seen: Connects,
}

impl ConnectProxy {
    pub async fn start() -> Self {
        Self::with_auth(None).await
    }

    /// Refuse with 407 whoever does not present `user:pass`.
    pub async fn with_auth(required: Option<&str>) -> Self {
        let required = required.map(str::to_string);
        let seen = Connects::default();
        let log = seen.clone();
        let listening = listen(move |mut client| {
            let (log, required) = (log.clone(), required.clone());
            async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(client.read_u8().await.ok()?);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let target = head.strip_prefix("CONNECT ")?.split(' ').next()?.to_string();
                let auth = head
                    .lines()
                    .find_map(|l| l.split_once(": ").filter(|(n, _)| n.eq_ignore_ascii_case("proxy-authorization")))
                    .and_then(|(_, v)| base64::engine::general_purpose::STANDARD.decode(v.strip_prefix("Basic ")?).ok())
                    .map(|b| String::from_utf8_lossy(&b).into_owned());
                log.borrow_mut().push((target.clone(), auth.clone()));
                if required.is_some() && required != auth {
                    client.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await.ok()?;
                    return None;
                }
                let (host, port) = target.rsplit_once(':')?;
                let host = host.trim_start_matches('[').trim_end_matches(']');
                relay(client, host, port.parse().ok()?, b"HTTP/1.1 200 Connection Established\r\n\r\n").await
            }
        })
        .await;
        Self { listening, seen }
    }

    pub fn port(&self) -> u16 {
        self.listening.port
    }

    /// The `host:port` of every CONNECT so far.
    pub fn targets(&self) -> Vec<String> {
        self.seen.borrow().iter().map(|(t, _)| t.clone()).collect()
    }

    /// The credentials the last CONNECT carried.
    pub fn auth(&self) -> Option<String> {
        self.seen.borrow().last().and_then(|(_, a)| a.clone())
    }
}

/// What a SOCKS5 proxy was asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Socks5Seen {
    pub methods: Vec<u8>,
    pub auth: Option<String>,
    pub host: String,
    pub port: u16,
    pub atyp: u8,
}

/// A SOCKS5 proxy (RFC 1928 and 1929).
pub struct Socks5Proxy {
    listening: Listening,
    seen: Rc<RefCell<Socks5Seen>>,
    connects: Rc<Cell<usize>>,
}

impl Socks5Proxy {
    pub async fn start() -> Self {
        Self::with(None, 0).await
    }

    pub async fn with_auth(username: &str, password: &str) -> Self {
        Self::with(Some(format!("{username}:{password}")), 0).await
    }

    /// Answer every CONNECT with this reply code.
    pub async fn refusing(code: u8) -> Self {
        Self::with(None, code).await
    }

    async fn with(credentials: Option<String>, reply: u8) -> Self {
        let seen: Rc<RefCell<Socks5Seen>> = Rc::default();
        let connects: Rc<Cell<usize>> = Rc::default();
        let (log, count) = (seen.clone(), connects.clone());
        let listening = listen(move |mut client| {
            let (log, count, credentials) = (log.clone(), count.clone(), credentials.clone());
            async move {
                let _version = client.read_u8().await.ok()?;
                let mut methods = vec![0; client.read_u8().await.ok()? as usize];
                client.read_exact(&mut methods).await.ok()?;
                log.borrow_mut().methods = methods;
                if let Some(expected) = credentials {
                    client.write_all(&[5, 2]).await.ok()?;
                    let _version = client.read_u8().await.ok()?;
                    let user = read_string(&mut client).await?;
                    let password = read_string(&mut client).await?;
                    let given = format!("{user}:{password}");
                    log.borrow_mut().auth = Some(given.clone());
                    client.write_all(&[1, u8::from(given != expected)]).await.ok()?;
                    if given != expected {
                        // Hold the connection open: the client decides from the answer.
                        let _ = client.read_u8().await;
                        return None;
                    }
                } else {
                    client.write_all(&[5, 0]).await.ok()?;
                }
                let mut request = [0; 4];
                client.read_exact(&mut request).await.ok()?;
                let atyp = request[3];
                let host = match atyp {
                    1 => {
                        let mut ip = [0; 4];
                        client.read_exact(&mut ip).await.ok()?;
                        ip.map(|b| b.to_string()).join(".")
                    }
                    3 => read_string(&mut client).await?,
                    4 => {
                        let mut groups = Vec::new();
                        for _ in 0..8 {
                            groups.push(format!("{:x}", client.read_u16().await.ok()?));
                        }
                        groups.join(":")
                    }
                    _ => return None,
                };
                let port = client.read_u16().await.ok()?;
                {
                    let mut seen = log.borrow_mut();
                    (seen.atyp, seen.host, seen.port) = (atyp, host.clone(), port);
                }
                count.set(count.get() + 1);
                if reply != 0 {
                    client.write_all(&[5, reply, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
                    let _ = client.read_u8().await;
                    return None;
                }
                relay(client, &host, port, &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await
            }
        })
        .await;
        Self { listening, seen, connects }
    }

    pub fn port(&self) -> u16 {
        self.listening.port
    }

    /// The CONNECT requests so far.
    pub fn connections(&self) -> usize {
        self.connects.get()
    }

    pub fn seen(&self) -> Socks5Seen {
        self.seen.borrow().clone()
    }
}

async fn read_string(client: &mut TcpStream) -> Option<String> {
    let mut bytes = vec![0; client.read_u8().await.ok()? as usize];
    client.read_exact(&mut bytes).await.ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// What a SOCKS4 proxy was asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Socks4Seen {
    pub userid: String,
    pub host: String,
    pub port: u16,
    /// The name behind the `0.0.0.x` marker (SOCKS4a).
    pub domain: Option<String>,
}

/// A SOCKS4 and SOCKS4a proxy.
pub struct Socks4Proxy {
    listening: Listening,
    seen: Rc<RefCell<Socks4Seen>>,
}

impl Socks4Proxy {
    pub async fn start() -> Self {
        let seen: Rc<RefCell<Socks4Seen>> = Rc::default();
        let log = seen.clone();
        let listening = listen(move |mut client| {
            let log = log.clone();
            async move {
                assert_eq!(client.read_u16().await.ok()?, 0x0401, "VN 4, CD 1 (CONNECT)");
                let port = client.read_u16().await.ok()?;
                let mut ip = [0; 4];
                client.read_exact(&mut ip).await.ok()?;
                let userid = read_until_nul(&mut client).await?;
                let domain =
                    if ip[..3] == [0; 3] && ip[3] != 0 { Some(read_until_nul(&mut client).await?) } else { None };
                let host = domain.clone().unwrap_or_else(|| ip.map(|b| b.to_string()).join("."));
                *log.borrow_mut() = Socks4Seen { userid, host: host.clone(), port, domain };
                relay(client, &host, port, &[0, 0x5a, 0, 0, 0, 0, 0, 0]).await
            }
        })
        .await;
        Self { listening, seen }
    }

    pub fn port(&self) -> u16 {
        self.listening.port
    }

    pub fn seen(&self) -> Socks4Seen {
        self.seen.borrow().clone()
    }
}

async fn read_until_nul(client: &mut TcpStream) -> Option<String> {
    let mut bytes = Vec::new();
    loop {
        match client.read_u8().await.ok()? {
            0 => return Some(String::from_utf8_lossy(&bytes).into_owned()),
            b => bytes.push(b),
        }
    }
}

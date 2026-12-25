//! Name resolution and outgoing TCP connections, with Node's error texts and codes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use rustix::net::sockopt;
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, oneshot};

use crate::clock;
use crate::error::{Error, Result};

/// A replaceable resolver: a guarded lookup (forward_target.rs), or a stub in a test.
pub type Lookup = Rc<dyn Fn(String) -> LocalBoxFuture<'static, Result<Vec<IpAddr>>>>;

thread_local! {
    static OVERRIDE: RefCell<Option<Lookup>> = const { RefCell::new(None) };
}

/// How long one address may take before the next one is tried beside it (Node's
/// `autoSelectFamilyAttemptTimeout`).
const ATTEMPT_DELAY_MS: f64 = 250.0;

/// How many names are looked up at once. A lookup cannot be called off, and with a dead name server each holds a thread
/// of the pool for blocking work for many seconds; main.rs makes that pool twice as large, as libuv's is.
pub const LOOKUPS_AT_ONCE: usize = 2;

type Answer = Result<Vec<IpAddr>>;

thread_local! {
    static SLOTS: Rc<Semaphore> = Rc::new(Semaphore::new(LOOKUPS_AT_ONCE));
    /// The names being looked up or waiting for a slot, each with those who want the answer.
    static UNDER_WAY: RefCell<HashMap<String, Vec<oneshot::Sender<Answer>>>> = RefCell::default();
}

/// Use `f` instead of the system resolver on this thread until the guard is dropped. Tests only.
#[must_use = "the resolver is restored when the guard is dropped"]
pub fn override_lookup(f: Lookup) -> LookupGuard {
    LookupGuard { previous: OVERRIDE.replace(Some(f)) }
}

pub struct LookupGuard {
    previous: Option<Lookup>,
}

impl Drop for LookupGuard {
    fn drop(&mut self) {
        OVERRIDE.set(self.previous.take());
    }
}

/// `host` without the brackets a URL puts around an IPv6 literal.
pub fn unbracket(host: &str) -> &str {
    host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host)
}

/// `net.isIP(host)` as the parsed address.
pub fn parse_ip(host: &str) -> Option<IpAddr> {
    // Rust does not take a zone id, Node does.
    host.split_once('%').map_or(host, |(ip, _)| ip).parse().ok()
}

/// `dns.lookup(host, { all: true })`: every address, in the resolver's order.
pub async fn lookup(host: &str) -> Result<Vec<IpAddr>> {
    let host = unbracket(host);
    if let Some(ip) = parse_ip(host) {
        return Ok(vec![ip]);
    }
    let stub = OVERRIDE.with_borrow(Clone::clone);
    if let Some(stub) = stub {
        return stub(host.to_string()).await;
    }
    let (answer, answered) = oneshot::channel();
    let first = UNDER_WAY.with_borrow_mut(|all| {
        let waiting = all.entry(host.to_string()).or_default();
        waiting.push(answer);
        waiting.len() == 1
    });
    if first {
        // A task of its own: the caller who began it may go away while others wait for the same name.
        tokio::task::spawn_local(look_up(UnderWay(host.to_string())));
    }
    answered.await.unwrap_or_else(|_| Err(lookup_error(host, "ECANCELED")))
}

/// An entry of `UNDER_WAY`, gone with the task that answers it.
struct UnderWay(String);

impl UnderWay {
    fn take(&self) -> Vec<oneshot::Sender<Answer>> {
        UNDER_WAY.with_borrow_mut(|all| all.remove(&self.0)).unwrap_or_default()
    }

    fn abandoned(&self) -> bool {
        UNDER_WAY
            .with_borrow(|all| all.get(&self.0).is_none_or(|waiting| waiting.iter().all(oneshot::Sender::is_closed)))
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        self.take();
    }
}

async fn look_up(name: UnderWay) {
    let slots = SLOTS.with(Rc::clone);
    let _slot = slots.acquire().await;
    if name.abandoned() {
        return;
    }
    let found = resolve(&name.0).await;
    for waiting in name.take() {
        let _ = waiting.send(found.clone());
    }
}

/// What the system's resolver says.
async fn resolve(host: &str) -> Answer {
    match ask_system(host).await {
        Ok(found) => {
            let mut ips: Vec<IpAddr> = Vec::new();
            for addr in found {
                if !ips.contains(&addr.ip()) {
                    ips.push(addr.ip());
                }
            }
            if ips.is_empty() { Err(lookup_error(host, "ENOTFOUND")) } else { Ok(ips) }
        }
        Err(err) => {
            // std hides the EAI_* number behind gai_strerror's text (glibc's, then musl's).
            let text = err.to_string();
            let temporary = text.contains("Temporary failure") || text.contains("Try again");
            Err(lookup_error(host, if temporary { "EAI_AGAIN" } else { "ENOTFOUND" }))
        }
    }
}

async fn ask_system(host: &str) -> io::Result<Vec<SocketAddr>> {
    #[cfg(test)]
    if let Some(system) = tests::SYSTEM.with_borrow(Clone::clone) {
        let host = host.to_string();
        return tokio::task::spawn_blocking(move || system(&host)).await?;
    }
    Ok(tokio::net::lookup_host((host, 0)).await?.collect())
}

/// `getaddrinfo ENOTFOUND example.invalid`.
pub fn lookup_error(host: &str, code: &'static str) -> Error {
    Error::coded(code, format!("getaddrinfo {code} {host}"))
}

/// `net.connect({ host, port, autoSelectFamily: true })`: the addresses are tried in turn, alternating between
/// IPv6 and IPv4, each next one after a failure or 250 ms. (Node gives up on the slow attempt then; here it
/// stays in the race.) One failed address is its own error, several are an AggregateError.
pub async fn connect(host: &str, port: u16, guard: Option<&Lookup>) -> Result<TcpStream> {
    let addresses = match guard {
        Some(guarded) => guarded(unbracket(host).to_string()).await?,
        None => lookup(host).await?,
    };
    let mut pending = interleave(addresses).into_iter();
    let mut attempts = FuturesUnordered::new();
    let mut failures: Vec<(usize, Error)> = Vec::new();
    let mut started = 0;
    loop {
        if let Some(ip) = pending.next() {
            let order = started;
            started += 1;
            let addr = SocketAddr::new(ip, port);
            attempts.push(async move {
                match TcpStream::connect(addr).await {
                    Ok(stream) => Ok(stream),
                    Err(err) => Err((order, Error::connect(addr, &err))),
                }
            });
        } else if attempts.is_empty() {
            break;
        }
        let more = pending.len() > 0;
        let next = async {
            if more {
                clock::with_timeout(ATTEMPT_DELAY_MS, attempts.next()).await
            } else {
                Some(attempts.next().await)
            }
        };
        match next.await {
            Some(Some(Ok(stream))) => {
                let _ = stream.set_nodelay(true);
                keep_alive(&stream);
                return Ok(stream);
            }
            Some(Some(Err(failure))) => failures.push(failure),
            Some(None) | None => {}
        }
    }
    failures.sort_by_key(|(order, _)| *order);
    let mut errors: Vec<Error> = failures.into_iter().map(|(_, err)| err).collect();
    Err(match errors.len() {
        0 => lookup_error(host, "ENOTFOUND"),
        1 => errors.remove(0),
        _ => Error::aggregate(errors),
    })
}

/// Have the kernel ask whether the peer is still there, as Node's agents do (`keepAliveMsecs`, and what libuv makes of
/// it). A path that has died without a word (a NAT that forgot the connection, a host that lost its network) is then
/// noticed within seconds: an idle connection leaves the pool before a request is sent into it, and an answer that will
/// never come fails before its deadline.
fn keep_alive(stream: &TcpStream) {
    const EVERY: Duration = Duration::from_secs(1);
    const PROBES: u32 = 10;
    let _ = sockopt::set_socket_keepalive(stream, true);
    let _ = sockopt::set_tcp_keepidle(stream, EVERY);
    let _ = sockopt::set_tcp_keepintvl(stream, EVERY);
    let _ = sockopt::set_tcp_keepcnt(stream, PROBES);
}

/// Alternate the families, starting with that of the first address.
fn interleave(addresses: Vec<IpAddr>) -> Vec<IpAddr> {
    let Some(first_is_v4) = addresses.first().map(IpAddr::is_ipv4) else { return addresses };
    let (first, second): (Vec<_>, Vec<_>) = addresses.into_iter().partition(|ip| ip.is_ipv4() == first_is_v4);
    let mut out = Vec::with_capacity(first.len() + second.len());
    let mut second = second.into_iter();
    for ip in first {
        out.push(ip);
        out.extend(second.next());
    }
    out.extend(second);
    out
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Condvar, Mutex};

    use super::*;
    use crate::support::eventually;

    type System = Arc<dyn Fn(&str) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

    thread_local! {
        /// Stands for the system's resolver, on a thread of the pool.
        pub(super) static SYSTEM: RefCell<Option<System>> = const { RefCell::new(None) };
    }

    /// A name server that says nothing until it is `released`.
    #[derive(Default)]
    struct Silent {
        /// The names asked for, and whether they may be answered.
        state: Mutex<(Vec<String>, bool)>,
        changed: Condvar,
    }

    /// Answers when the test is over, however it ends: the runtime waits for the threads of its pool.
    struct Released(Arc<Silent>);

    impl std::ops::Deref for Released {
        type Target = Silent;
        fn deref(&self) -> &Silent {
            &self.0
        }
    }

    impl Drop for Released {
        fn drop(&mut self) {
            self.release();
        }
    }

    impl Silent {
        fn install() -> Released {
            let silent = Arc::<Self>::default();
            let asked = silent.clone();
            SYSTEM.set(Some(Arc::new(move |host| {
                let mut state = asked.state.lock().unwrap();
                state.0.push(host.to_string());
                drop(asked.changed.wait_while(state, |state| !state.1).unwrap());
                Ok(vec!["10.0.0.1:0".parse().unwrap()])
            })));
            Released(silent)
        }

        fn asked(&self) -> Vec<String> {
            self.state.lock().unwrap().0.clone()
        }

        fn release(&self) {
            self.state.lock().unwrap().1 = true;
            self.changed.notify_all();
        }
    }

    #[tokio::test(flavor = "local")]
    async fn one_lookup_serves_everybody_who_wants_the_name() {
        let silent = Silent::install();
        let mut callers: Vec<_> = (0..40).map(|_| tokio::task::spawn_local(lookup("one.test"))).collect();
        eventually("the lookup runs", || silent.asked().len() == 1).await;
        // The caller who began it goes away.
        let first = callers.remove(0);
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        silent.release();
        for caller in callers {
            assert_eq!(caller.await.unwrap().unwrap(), ["10.0.0.1".parse::<IpAddr>().unwrap()]);
        }
        assert_eq!(silent.asked(), ["one.test"]);
        // An answer is for those who waited for it, not a cache.
        lookup("one.test").await.unwrap();
        assert_eq!(silent.asked().len(), 2);
    }

    #[tokio::test(flavor = "local")]
    async fn hanging_lookups_leave_half_of_the_pool_alone() {
        let silent = Silent::install();
        let hosts = ["a.test", "b.test", "c.test", "d.test", "e.test"];
        let mut callers: Vec<_> = hosts.iter().map(|host| tokio::task::spawn_local(lookup(host))).collect();
        eventually("the slots are taken", || silent.asked().len() == LOOKUPS_AT_ONCE).await;
        // Whoever gives up while waiting for a slot costs none.
        callers.remove(3).abort();
        tokio::task::yield_now().await;
        assert_eq!(silent.asked().len(), LOOKUPS_AT_ONCE);
        silent.release();
        for caller in callers {
            caller.await.unwrap().unwrap();
        }
        let mut asked = silent.asked();
        asked.sort();
        assert_eq!(asked, ["a.test", "b.test", "c.test", "e.test"]);
    }

    fn stub(result: Result<Vec<IpAddr>>) -> Lookup {
        Rc::new(move |_| {
            let result = result.clone();
            Box::pin(async move { result })
        })
    }

    async fn dead_port() -> u16 {
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn families_alternate() {
        let ips = |list: &[&str]| list.iter().map(|s| s.parse().unwrap()).collect::<Vec<IpAddr>>();
        assert_eq!(
            interleave(ips(&["::1", "::2", "::3", "1.1.1.1", "2.2.2.2"])),
            ips(&["::1", "1.1.1.1", "::2", "2.2.2.2", "::3"])
        );
    }

    #[tokio::test(flavor = "local")]
    async fn a_dead_address_does_not_hide_a_live_one() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _guard = override_lookup(stub(Ok(vec!["127.0.0.2".parse().unwrap(), "127.0.0.1".parse().unwrap()])));
        let stream = connect("both.test", port, None).await.unwrap();
        assert_eq!(stream.peer_addr().unwrap().ip().to_string(), "127.0.0.1");
        // What `net.connect({ keepAlive: true, keepAliveInitialDelay: 1000 })` sets.
        assert!(sockopt::socket_keepalive(&stream).unwrap());
        let probes = (sockopt::tcp_keepidle(&stream), sockopt::tcp_keepintvl(&stream), sockopt::tcp_keepcnt(&stream));
        let second = Duration::from_secs(1);
        assert_eq!((probes.0.unwrap(), probes.1.unwrap(), probes.2.unwrap()), (second, second, 10));
    }

    #[tokio::test(flavor = "local")]
    async fn failures_read_as_in_node() {
        let port = dead_port().await;
        let err = connect("127.0.0.1", port, None).await.unwrap_err();
        assert_eq!(err.message, format!("connect ECONNREFUSED 127.0.0.1:{port}"));

        let _guard = override_lookup(stub(Ok(vec!["127.0.0.2".parse().unwrap(), "127.0.0.3".parse().unwrap()])));
        let err = connect("two.test", port, None).await.unwrap_err();
        assert_eq!((err.name.as_ref(), err.message.as_str(), err.code()), ("AggregateError", "", Some("ECONNREFUSED")));
        assert_eq!(err.errors[1].message, format!("connect ECONNREFUSED 127.0.0.3:{port}"));

        let _guard = override_lookup(stub(Err(lookup_error("x.test", "EAI_AGAIN"))));
        let err = connect("x.test", port, None).await.unwrap_err();
        assert_eq!((err.code(), err.message.as_str()), (Some("EAI_AGAIN"), "getaddrinfo EAI_AGAIN x.test"));
    }
}

//! Where the two transparent forward paths may lead (`src/forward-target.js`): the blind CONNECT tunnel and the
//! plain-HTTP relay.
//!
//! Both go to whatever host the client names. Local callers need no proxy key, so a tunnel to this machine's
//! loopback would turn a remote holder of a low-trust key into a local caller at our own listener, or into a
//! reader of the cloud metadata address. Loopback, the unspecified address and link-local are therefore refused:
//! by name before any dial, and by resolved address, since the name is the attacker's to choose. LAN addresses
//! are legitimate targets.

use std::net::IpAddr;
use std::rc::Rc;

use crate::error::Error;
use crate::transport::io::ListenerInfo;
use crate::transport::net::{Lookup, lookup, parse_ip};

/// The code of a lookup this policy refused; the caller answers 403 to it, not 502.
pub const FORBIDDEN_FORWARD: &str = "EFORBIDDENFORWARD";

/// The eight 16-bit groups of an IPv6 address; a zone id is dropped, a dotted tail folded into two groups.
pub fn v6_groups(ip: &str) -> Option<[u16; 8]> {
    match parse_ip(ip)? {
        IpAddr::V6(ip) => Some(ip.segments()),
        IpAddr::V4(_) => None,
    }
}

fn reason_for(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(ip) => match ip.octets() {
            [127, ..] => Some("loopback"),
            // Connecting to 0.0.0.0 lands on loopback.
            [0, ..] => Some("unspecified"),
            [169, 254, ..] => Some("link-local"),
            _ => None,
        },
        IpAddr::V6(ip) => match ip.segments() {
            [0, 0, 0, 0, 0, 0, 0, 0] => Some("unspecified"),
            [0, 0, 0, 0, 0, 0, 0, 1] => Some("loopback"),
            [first, ..] if first & 0xffc0 == 0xfe80 => Some("link-local"),
            // Mapped (::ffff:a.b.c.d) and compatible (::a.b.c.d) addresses are judged as the IPv4 one they carry.
            [0, 0, 0, 0, 0, 0 | 0xffff, high, low] => {
                reason_for(IpAddr::from([(high >> 8) as u8, high as u8, (low >> 8) as u8, low as u8]))
            }
            _ => None,
        },
    }
}

/// Why a literal address may not be a forward target, or `None` when it may.
pub fn forbidden_address_reason(ip: &str) -> Option<&'static str> {
    parse_ip(ip).and_then(reason_for)
}

pub fn is_forbidden_forward_address(ip: &str) -> bool {
    forbidden_address_reason(ip).is_some()
}

/// Why a forward to `host`, as the client named it, must be refused; with the address it resolved to, if known.
pub fn forbidden_forward_reason(host: &str, resolved: Option<&str>) -> Option<String> {
    let lower = host.to_lowercase();
    let name = lower.strip_suffix('.').unwrap_or(&lower);
    if name == "localhost" || name.ends_with(".localhost") {
        return Some(format!("{host} is a loopback name"));
    }
    let article = |word: &str| if word.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
    if let Some(why) = forbidden_address_reason(name) {
        return Some(format!("{host} is {} {why} address", article(why)));
    }
    let address = resolved?;
    let why = forbidden_address_reason(address)?;
    Some(format!("{host} resolves to {address}, {} {why} address", article(why)))
}

/// Tests only: let connections this server accepted be forwarded to loopback (and nowhere else that is refused).
pub fn allow_loopback_forward(server: &ListenerInfo) {
    server.loopback_forward_allowed.set(true);
}

/// The decision for a target and the address it resolved to; `listener` accepted the client's connection.
pub fn forward_refusal(host: &str, resolved: Option<&str>, listener: Option<&ListenerInfo>) -> Option<String> {
    let why = forbidden_forward_reason(host, resolved)?;
    let allowed = listener.is_some_and(|l| l.loopback_forward_allowed.get()) && why.contains("loopback");
    (!allowed).then_some(why)
}

/// A resolver that refuses the whole dial when any address of the host is forbidden, before the first packet.
/// All of them count: a name with a public A record and a loopback AAAA must not get through by luck.
pub fn guarded_lookup(listener: Option<Rc<ListenerInfo>>) -> Lookup {
    guarded_lookup_over(listener, Rc::new(|host| Box::pin(async move { lookup(&host).await })))
}

/// `guarded_lookup` on another resolver.
pub fn guarded_lookup_over(listener: Option<Rc<ListenerInfo>>, resolver: Lookup) -> Lookup {
    Rc::new(move |host| {
        let (listener, found) = (listener.clone(), resolver(host.clone()));
        Box::pin(async move {
            let addresses = found.await?;
            for address in &addresses {
                if let Some(why) = forward_refusal(&host, Some(&address.to_string()), listener.as_deref()) {
                    return Err(Error::coded(FORBIDDEN_FORWARD, format!("forward to {host} refused: {why}")));
                }
            }
            Ok(addresses)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::net::lookup_error;

    // js: forward-target.test.js:14
    #[test]
    fn loopback_unspecified_and_link_local_are_forbidden_in_every_spelling() {
        for (ip, why) in [
            ("127.0.0.1", "loopback"),
            ("127.255.0.9", "loopback"),
            ("::1", "loopback"),
            ("::ffff:127.0.0.1", "loopback"),
            ("::ffff:7f00:1", "loopback"),
            ("::127.0.0.1", "loopback"),
            ("0.0.0.0", "unspecified"),
            ("0.1.2.3", "unspecified"),
            ("::", "unspecified"),
            ("169.254.169.254", "link-local"),
            ("fe80::1", "link-local"),
            ("FE80::1%eth0", "link-local"),
            ("febf::1", "link-local"),
        ] {
            assert_eq!(forbidden_address_reason(ip), Some(why), "{ip}");
            assert!(is_forbidden_forward_address(ip), "{ip}");
        }
    }

    // js: forward-target.test.js:29
    #[test]
    fn public_and_lan_addresses_are_allowed() {
        for ip in [
            "8.8.8.8",
            "10.0.0.5",
            "172.16.4.4",
            "192.168.1.20",
            "2001:db8::1",
            "::ffff:10.0.0.5",
            "fec0::1",
            "fd00::1",
            "not-an-ip",
            "",
        ] {
            assert_eq!(forbidden_address_reason(ip), None, "{ip}");
        }
    }

    // js: forward-target.test.js:37
    #[test]
    fn refuses_by_name_for_the_obvious_spellings_and_by_address_otherwise() {
        let reason = |host: &str, address: Option<&str>| forbidden_forward_reason(host, address).unwrap_or_default();
        for host in ["localhost", "LOCALHOST.", "foo.localhost"] {
            assert!(reason(host, None).contains("loopback name"), "{host}");
        }
        for host in ["127.0.0.1", "::1"] {
            assert!(reason(host, None).contains("loopback address"), "{host}");
        }
        assert_eq!(reason("localtest.me", None), "");
        assert_eq!(reason("localtest.me", Some("127.0.0.1")), "localtest.me resolves to 127.0.0.1, a loopback address");
        assert!(reason("metadata.internal", Some("169.254.169.254")).contains("link-local"));
        assert_eq!(reason("example.com", Some("93.184.216.34")), "");
        assert_eq!(reason("nas.lan", Some("192.168.1.20")), "");
        assert_eq!(reason("0.0.0.0", None), "0.0.0.0 is an unspecified address");
    }

    fn table(rows: &'static [(&'static str, &'static [&'static str])]) -> Lookup {
        Rc::new(move |host| {
            let found = rows.iter().find(|(name, _)| *name == host).map(|(_, ips)| *ips);
            Box::pin(async move {
                let ips = found.ok_or_else(|| lookup_error(&host, "ENOTFOUND"))?;
                Ok(ips.iter().map(|ip| ip.parse().unwrap()).collect())
            })
        })
    }

    // js: forward-target.test.js:64
    #[tokio::test]
    async fn guarded_lookup_refuses_when_any_resolved_address_is_forbidden() {
        let lookup = guarded_lookup_over(
            None,
            table(&[
                ("good.example", &["93.184.216.34", "2606:2800::1"]),
                ("sneaky.example", &["93.184.216.34", "::1"]),
                ("metadata.example", &["169.254.169.254"]),
            ]),
        );
        let good = lookup("good.example".into()).await.unwrap();
        assert_eq!(good.iter().map(ToString::to_string).collect::<Vec<_>>(), ["93.184.216.34", "2606:2800::1"]);
        for host in ["sneaky.example", "metadata.example"] {
            let err = lookup(host.into()).await.unwrap_err();
            assert!(err.is(FORBIDDEN_FORWARD) && err.message.contains("refused"), "{host}: {err:?}");
        }
        assert!(lookup("missing.example".into()).await.unwrap_err().is("ENOTFOUND"));
    }

    // js: forward-target.test.js:88
    #[tokio::test]
    async fn the_test_hook_admits_loopback_only_and_only_for_its_server() {
        let rows = table(&[("me.example", &["127.0.0.1"]), ("link.example", &["169.254.1.1"])]);
        let server = Rc::new(ListenerInfo::default());
        allow_loopback_forward(&server);
        let registered = guarded_lookup_over(Some(server), rows.clone());
        let other = guarded_lookup_over(Some(Rc::default()), rows);
        assert_eq!(registered("me.example".into()).await.unwrap()[0].to_string(), "127.0.0.1");
        assert!(registered("link.example".into()).await.unwrap_err().is(FORBIDDEN_FORWARD));
        assert!(other("me.example".into()).await.unwrap_err().is(FORBIDDEN_FORWARD));
    }
}

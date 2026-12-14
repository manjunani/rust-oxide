//! Host checks for [`BrowserSession::navigate`](crate::session::BrowserSession::navigate).
//!
//! A session refuses to open private, loopback, link-local and other
//! non-public hosts unless the caller opts in with
//! [`BrowserSession::with_private_hosts_allowed`](crate::session::BrowserSession::with_private_hosts_allowed).
//! The URL usually comes from a model or from the message bus, and a
//! headless browser on the owner's machine can otherwise reach the router
//! admin page, a cloud metadata endpoint (`169.254.169.254`) or a local dev
//! server.
//!
//! What is checked:
//!
//! * The host as the browser parses it (WHATWG rules, via the `url` crate),
//!   so `http://0x7f.1/`, `http://2130706433/` and `http://[::ffff:127.0.0.1]/`
//!   are all seen as `127.0.0.1`.
//! * `localhost` and `*.localhost` by name.
//! * Every address a host name resolves to through a [`HostResolver`]
//!   (the system resolver by default). One non-public address is enough to
//!   refuse.
//!
//! What is **not** checked (gaps):
//!
//! * The browser resolves the name again on its own. A DNS server that
//!   answers differently the second time (DNS rebinding) is not caught here;
//!   the final-URL check after navigation only sees the host name.
//! * A name that does not resolve here is allowed through, since the browser
//!   normally cannot reach it either (a lookup slower than 5 s is refused).
//!   A browser behind a proxy that resolves names remotely is not covered.
//! * Only the URL passed to `navigate` and the page's final URL are checked.
//!   A redirect chain that ends on a private host is refused (and the page
//!   replaced with `about:blank`, so nothing of it can be extracted), but an
//!   intermediate hop through a private host has already been requested by
//!   then: its response cannot be read, its side effects (a GET) are not
//!   prevented. Sub-resources (images, scripts, iframes) and links a click
//!   follows are not checked.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use async_trait::async_trait;

/// How long the navigation check waits for a host name to resolve. A lookup
/// that takes longer refuses the navigation.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolves a host name to IP addresses for the navigation check.
#[async_trait]
pub trait HostResolver: Send + Sync {
    /// All addresses `host` resolves to. `port` is the URL's port, passed on
    /// for resolvers that need one.
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<IpAddr>>;
}

/// [`HostResolver`] backed by the operating system (`tokio::net::lookup_host`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemResolver;

#[async_trait]
impl HostResolver for SystemResolver {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((host, port))
            .await?
            .map(|addr| addr.ip())
            .collect())
    }
}

/// Is `ip` an address a browser driven by an agent should not reach by
/// default: loopback, private, link-local, carrier-grade NAT, multicast,
/// documentation, benchmarking, reserved or unspecified ranges, for IPv4 and
/// IPv6. IPv6 forms that embed an IPv4 address (mapped `::ffff:a.b.c.d`,
/// compatible `::a.b.c.d`, NAT64 `64:ff9b::/96`, 6to4 `2002::/16`) are judged
/// by that IPv4 address.
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_v4(v4),
        IpAddr::V6(v6) => is_non_public_v6(v6),
    }
}

fn is_non_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0                                      // 0.0.0.0/8 "this network"
        || a == 10                              // 10/8 private
        || (a == 100 && (64..128).contains(&b)) // 100.64/10 carrier-grade NAT
        || a == 127                             // loopback
        || (a == 169 && b == 254)               // link-local (cloud metadata)
        || (a == 172 && (16..32).contains(&b))  // 172.16/12 private
        || (a == 192 && b == 0 && c == 0)       // 192.0.0/24 IETF protocol
        || (a == 192 && b == 0 && c == 2)       // TEST-NET-1
        || (a == 192 && b == 168)               // 192.168/16 private
        || (a == 198 && (18..20).contains(&b))  // 198.18/15 benchmarking
        || (a == 198 && b == 51 && c == 100)    // TEST-NET-2
        || (a == 203 && b == 0 && c == 113)     // TEST-NET-3
        || a >= 224 // multicast, reserved 240/4, broadcast
}

fn is_non_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_non_public_v4(v4);
    }
    let seg = ip.segments();
    let embedded_tail = || {
        Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            seg[6] as u8,
            (seg[7] >> 8) as u8,
            seg[7] as u8,
        )
    };
    if ip.is_unspecified() || ip.is_loopback() {
        return true;
    }
    // ::a.b.c.d (deprecated IPv4-compatible form).
    if seg[..6].iter().all(|s| *s == 0) {
        return true;
    }
    // NAT64 well-known prefix 64:ff9b::/96.
    if seg[0] == 0x64 && seg[1] == 0xff9b && seg[2..6].iter().all(|s| *s == 0) {
        return is_non_public_v4(embedded_tail());
    }
    // 6to4 2002::/16 carries the IPv4 address in segments 1 and 2.
    if seg[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            seg[1] as u8,
            (seg[2] >> 8) as u8,
            seg[2] as u8,
        );
        return is_non_public_v4(v4);
    }
    (seg[0] & 0xfe00) == 0xfc00          // fc00::/7 unique local
        || (seg[0] & 0xffc0) == 0xfe80   // fe80::/10 link-local
        || (seg[0] & 0xffc0) == 0xfec0   // fec0::/10 site-local (deprecated)
        || (seg[0] & 0xff00) == 0xff00   // multicast
        || (seg[0] == 0x2001 && seg[1] == 0x0db8) // documentation
        || (seg[0] == 0x0100 && seg[1..4].iter().all(|s| *s == 0)) // discard 100::/64
}

/// Is `host` (a domain name) a name for this machine?
pub(crate) fn is_local_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost")
}

/// Why `url` points at a non-public host, or `None` if it does not (or has
/// no host to check). `resolver` is asked only for domain names.
pub(crate) async fn non_public_reason(
    url: &url::Url,
    resolver: &dyn HostResolver,
) -> Option<String> {
    let host = url.host()?;
    match host {
        url::Host::Ipv4(ip) => {
            is_non_public_v4(ip).then(|| format!("host {ip} is not a public address"))
        }
        url::Host::Ipv6(ip) => {
            is_non_public_v6(ip).then(|| format!("host [{ip}] is not a public address"))
        }
        url::Host::Domain(name) => {
            if is_local_name(name) {
                return Some(format!("host `{name}` is this machine"));
            }
            let port = url.port_or_known_default().unwrap_or(80);
            let lookup = tokio::time::timeout(RESOLVE_TIMEOUT, resolver.resolve(name, port));
            match lookup.await {
                Ok(Ok(addrs)) => addrs
                    .into_iter()
                    .find(|ip| is_non_public_ip(*ip))
                    .map(|ip| format!("host `{name}` resolves to non-public address {ip}")),
                Ok(Err(err)) => {
                    tracing::debug!(host = name, %err, "host did not resolve; leaving it to the browser");
                    None
                }
                // A slow answer is refused rather than waved through: the
                // browser's own lookup could get a different one.
                Err(_) => Some(format!(
                    "host `{name}` did not resolve within {} s",
                    RESOLVE_TIMEOUT.as_secs()
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_ipv4() {
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "127.255.0.9",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.7",
            "203.0.113.9",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "93.184.216.34",
            "172.32.0.1",
            "100.128.0.1",
            "1.1.1.1",
        ] {
            assert!(!is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn classifies_ipv6_including_embedded_ipv4() {
        for ip in [
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:c0a8:0101::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "100::1",
        ] {
            assert!(is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:0808:0808::1",
        ] {
            assert!(!is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn local_names() {
        assert!(is_local_name("localhost"));
        assert!(is_local_name("LOCALHOST."));
        assert!(is_local_name("app.localhost"));
        assert!(!is_local_name("localhost.example.com"));
    }
}

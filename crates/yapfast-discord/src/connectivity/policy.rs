//! Destination policy, IP usability validation, and test fixture hooks for
//! built-in Discord connectivity recovery.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, PoisonError, RwLock},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use url::Url;

/// Built-in process-scoped Discord block bypass mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BypassMode {
    /// Automatic fallback for eligible Discord destinations when direct access fails.
    #[default]
    AutoTurkey,
    /// Disabled: restores pre-feature direct (or manual proxy/priming) behavior.
    Off,
}

impl BypassMode {
    pub const fn is_auto(self) -> bool {
        matches!(self, Self::AutoTurkey)
    }
}

/// Transport protocol tracked independently in strategy caches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransportKind {
    Https,
    WebSocket,
}

/// High-level connectivity stage displayed in local Settings diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Dns,
    Api,
    Gateway,
    Cdn,
    VoiceStream,
}

/// Verified Discord apex domains eligible for automatic connectivity handling.
const ELIGIBLE_SUFFIXES: [&str; 6] = [
    "discord.com",
    "discordapp.com",
    "discordapp.net",
    "discord.gg",
    "discord.media",
    "discordcdn.com",
];

/// Normalizes and validates an ASCII DNS hostname (without port or brackets).
/// Rejects IP literals, empty labels, leading/trailing dots, whitespace,
/// control bytes, and invalid label characters.
pub fn normalize_dns_host(raw: &str) -> Option<String> {
    let host = raw.trim();
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return None;
    }
    if host.parse::<IpAddr>().is_ok() {
        return None;
    }
    let mut normalized = String::with_capacity(host.len());
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return None;
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
        if !normalized.is_empty() {
            normalized.push('.');
        }
        normalized.push_str(&label.to_ascii_lowercase());
    }
    // Reject localhost and synthetic local domains explicitly.
    if normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
    {
        return None;
    }
    Some(normalized)
}

/// Returns true iff `host` matches one of Yapfast's verified Discord domains on
/// an exact host or strict DNS label boundary.
pub fn is_eligible_discord_host(raw_host: &str) -> bool {
    let Some(host) = normalize_dns_host(raw_host) else {
        return false;
    };
    ELIGIBLE_SUFFIXES.iter().any(|suffix| {
        host == *suffix
            || (host.len() > suffix.len()
                && host.ends_with(suffix)
                && host.as_bytes()[host.len() - suffix.len() - 1] == b'.')
    })
}

/// Validates whether a `(host, port)` pair is allowed for production automatic
/// HTTPS/WSS treatment (or explicitly registered in an active test fixture).
pub fn is_eligible_destination(raw_host: &str, port: u16) -> bool {
    let Some(host) = normalize_dns_host(raw_host) else {
        return false;
    };
    if let Some(fixture) = active_fixture()
        && fixture.allows_destination(&host, port)
    {
        return true;
    }
    port == 443 && is_eligible_discord_host(&host)
}

/// Returns true iff `url` is an eligible `https://` Discord URL on port 443
/// (or an explicitly injected test fixture destination).
pub fn is_eligible_https_url(url: &Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let port = url.port_or_known_default().unwrap_or(0);
    is_eligible_destination(host, port)
}

/// Returns true iff a WebSocket URI (`wss://...` on port 443, or injected fixture)
/// is eligible for automatic connectivity handling.
pub fn is_eligible_ws_endpoint(scheme: &str, raw_host: &str, port: u16) -> bool {
    if scheme != "wss" {
        return false;
    }
    is_eligible_destination(raw_host, port)
}

/// Classifies an eligible Discord hostname into a concise diagnostics stage.
pub fn stage_for_host(raw_host: &str) -> Stage {
    let host = raw_host.trim().to_ascii_lowercase();
    if host == "discord.media" || host.ends_with(".discord.media") {
        Stage::VoiceStream
    } else if host == "discord.gg"
        || host.ends_with(".discord.gg")
        || host.starts_with("gateway")
        || host.starts_with("remote-auth-gateway")
    {
        Stage::Gateway
    } else if host == "cdn.discordapp.com"
        || host == "media.discordapp.net"
        || host == "discordapp.net"
        || host.ends_with(".discordapp.net")
        || host == "discordcdn.com"
        || host.ends_with(".discordcdn.com")
        || host.starts_with("cdn.")
    {
        Stage::Cdn
    } else {
        Stage::Api
    }
}

/// Returns true iff `ip` is a globally routable public IP address suitable for
/// real Discord endpoints. Rejects sinkholes, loopback, RFC1918, CGNAT,
/// link-local, documentation ranges, multicast, and reserved space.
pub fn is_usable_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_usable_public_v4(v4),
        IpAddr::V6(v6) => is_usable_public_v6(v6),
    }
}

fn is_usable_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    if ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
    {
        return false;
    }
    // 0.0.0.0/8 ("this network")
    if a == 0 {
        return false;
    }
    // 100.64.0.0/10 (Carrier-grade NAT / RFC 6598)
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }
    // 192.0.0.0/24 (IETF protocol assignments)
    if a == 192 && b == 0 && c == 0 {
        return false;
    }
    // 198.18.0.0/15 (Benchmarking)
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    // 240.0.0.0/4 (Reserved for future use)
    if a >= 240 {
        return false;
    }
    true
}

fn is_usable_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_usable_public_v4(mapped);
    }
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return false;
    }
    let seg = ip.segments();
    // fc00::/7 Unique Local Addresses
    if (seg[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // fe80::/10 Link-local
    if (seg[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // 2001:db8::/32 Documentation
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return false;
    }
    // 64:ff9b::/96 NAT64 well-known prefix and discard 100::/64
    if (seg[0] == 0x0064 && seg[1] == 0xff9b) || (seg[0] == 0x0100 && seg[1] == 0) {
        return false;
    }
    true
}

/// Orders candidate socket addresses with IPv4 ahead of IPv6 while preserving
/// relative order within each address family, mitigating broken ISP IPv6 paths.
pub fn order_ipv4_first(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut v4 = Vec::with_capacity(addrs.len());
    let mut v6 = Vec::new();
    for addr in addrs {
        if addr.is_ipv4() {
            v4.push(addr);
        } else {
            v6.push(addr);
        }
    }
    v4.extend(v6);
    v4
}

/// Filters addresses according to `allow_loopback` (only enabled inside explicit
/// local test fixtures) and deduplicates while preferring IPv4 first.
pub fn filter_usable_addrs(addrs: Vec<SocketAddr>, allow_loopback: bool) -> Vec<SocketAddr> {
    let mut out = Vec::with_capacity(addrs.len());
    for addr in order_ipv4_first(addrs) {
        let usable = if allow_loopback {
            addr.ip().is_loopback() || is_usable_public_ip(addr.ip())
        } else {
            is_usable_public_ip(addr.ip())
        };
        if usable && !out.contains(&addr) {
            out.push(addr);
        }
    }
    out
}

/// Timeouts governing strategy selection so fallback always finishes inside
/// outer HTTP/WS timeouts.
#[derive(Clone, Copy, Debug)]
pub struct FallbackBudget {
    pub system_dns_timeout: Duration,
    pub tcp_connect_timeout: Duration,
    pub tls_probe_timeout: Duration,
    pub doh_timeout: Duration,
    pub total_budget: Duration,
    pub fragment_delay: Duration,
    pub udp_direct_wait: Duration,
    pub udp_direct_asks: u32,
    pub udp_primed_wait: Duration,
    pub udp_primed_asks: u32,
}

impl Default for FallbackBudget {
    fn default() -> Self {
        Self {
            system_dns_timeout: Duration::from_millis(1500),
            tcp_connect_timeout: Duration::from_millis(2000),
            tls_probe_timeout: Duration::from_millis(2200),
            doh_timeout: Duration::from_millis(2000),
            total_budget: Duration::from_millis(8200),
            fragment_delay: Duration::from_millis(3),
            udp_direct_wait: Duration::from_secs(1),
            udp_direct_asks: 2,
            udp_primed_wait: Duration::from_secs(1),
            udp_primed_asks: 3,
        }
    }
}

/// Simulated system DNS callback used by deterministic loopback test fixtures.
pub type FixtureDnsFn = Arc<dyn Fn(&str, u16) -> Option<Vec<SocketAddr>> + Send + Sync>;

/// Explicit local test fixture configuration for deterministic loopback tests.
/// Production code never installs a fixture, so ordinary localhost and private
/// addresses remain excluded and production TLS roots are never weakened.
#[derive(Clone)]
pub struct TestFixture {
    /// Allowed `(lowercase_host, port)` destinations for loopback simulation.
    pub allowed_destinations: Vec<(String, u16)>,
    /// Simulated system DNS answers (returns `None` to simulate resolution error).
    pub system_dns: FixtureDnsFn,
    /// Local DoH endpoint (`(addr, sni_host, path)`) replacing public DoH servers.
    pub doh_endpoints: Vec<(SocketAddr, String, String)>,
    /// Optional test-only rustls `ClientConfig` trusting an ephemeral local CA.
    pub tls_config: Option<Arc<rustls::ClientConfig>>,
    /// Tighter local timeouts so test suites complete rapidly.
    pub budget: FallbackBudget,
    /// Optional port remapping when local fixtures listen on ephemeral ports
    /// while tests address standard port 443 or fixture ports.
    pub port_override: Option<u16>,
    /// When true, `system_dns` answers containing loopback IPs are accepted as
    /// usable (unless also marked as unusable in `unusable_ips`).
    pub allow_loopback_ips: bool,
    /// Optional set of IPs treated as unusable (e.g. simulating sinkhole answers).
    pub unusable_ips: Vec<IpAddr>,
}

impl TestFixture {
    pub fn allows_destination(&self, normalized_host: &str, port: u16) -> bool {
        self.allowed_destinations
            .iter()
            .any(|(h, p)| h == normalized_host && *p == port)
    }

    pub fn is_ip_usable(&self, ip: IpAddr) -> bool {
        if self.unusable_ips.contains(&ip) {
            return false;
        }
        if self.allow_loopback_ips && ip.is_loopback() {
            return true;
        }
        is_usable_public_ip(ip)
    }
}

static TEST_FIXTURE: RwLock<Option<Arc<TestFixture>>> = RwLock::new(None);

pub fn active_fixture() -> Option<Arc<TestFixture>> {
    TEST_FIXTURE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub fn current_budget() -> FallbackBudget {
    active_fixture().map(|f| f.budget).unwrap_or_default()
}

/// Installs a process-scoped test fixture until dropped.
/// Only intended for automated loopback tests so test traffic never reaches
/// public resolvers or Discord.
pub struct FixtureGuard {
    previous: Option<Arc<TestFixture>>,
}

impl FixtureGuard {
    pub fn install(fixture: TestFixture) -> Self {
        let mut slot = TEST_FIXTURE.write().unwrap_or_else(PoisonError::into_inner);
        let previous = slot.replace(Arc::new(fixture));
        drop(slot);
        super::invalidate_caches();
        Self { previous }
    }
}

impl Drop for FixtureGuard {
    fn drop(&mut self) {
        let mut slot = TEST_FIXTURE.write().unwrap_or_else(PoisonError::into_inner);
        *slot = self.previous.take();
        drop(slot);
        super::invalidate_caches();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_policy_enforces_exact_and_label_boundaries() {
        for ok in [
            "discord.com",
            "DISCORD.COM",
            "canary.discord.com",
            "ptb.discord.com",
            "cdn.discordapp.com",
            "media.discordapp.net",
            "images-ext-1.discordapp.net",
            "gateway.discord.gg",
            "remote-auth-gateway.discord.gg",
            "c-ams.discord.media",
            "rotterdam1234.discord.media",
            "cdn.discordcdn.com",
        ] {
            assert!(is_eligible_discord_host(ok), "expected eligible: {ok}");
            assert!(
                is_eligible_destination(ok, 443),
                "expected eligible on 443: {ok}"
            );
            assert!(
                !is_eligible_destination(ok, 8443),
                "non-443 must be rejected: {ok}"
            );
            assert!(
                !is_eligible_destination(ok, 80),
                "port 80 must be rejected: {ok}"
            );
        }

        for bad in [
            "",
            "localhost",
            "127.0.0.1",
            "::1",
            "discord.com.",
            ".discord.com",
            "notdiscord.com",
            "evil-discord.com",
            "discord.com.evil.com",
            "cdn.discordapp.com.attacker.net",
            "gateway.discord.gg.evil.org",
            "discord.media.local",
            "api.github.com",
            "translate.googleapis.com",
            "media.tenor.com",
            "storage.googleapis.com",
            "matrix.org",
            "bad host.discord.com",
            "a..discord.com",
            "-bad.discord.com",
        ] {
            assert!(!is_eligible_discord_host(bad), "expected rejected: {bad}");
            assert!(
                !is_eligible_destination(bad, 443),
                "expected rejected on 443: {bad}"
            );
        }
    }

    #[test]
    fn unusable_ips_rejected_and_ipv4_ordered_first() {
        for bad in [
            "0.0.0.0",
            "127.0.0.1",
            "127.0.0.53",
            "10.0.0.1",
            "100.64.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "192.168.1.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
        ] {
            let ip: IpAddr = bad.parse().unwrap();
            assert!(!is_usable_public_ip(ip), "expected unusable: {bad}");
        }

        for good in ["162.159.135.232", "1.1.1.1", "2606:4700::1111"] {
            let ip: IpAddr = good.parse().unwrap();
            assert!(is_usable_public_ip(ip), "expected usable: {good}");
        }

        let ordered = filter_usable_addrs(
            vec![
                "[2606:4700::1111]:443".parse().unwrap(),
                "127.0.0.1:443".parse().unwrap(),
                "162.159.135.232:443".parse().unwrap(),
                "162.159.135.232:443".parse().unwrap(),
            ],
            false,
        );
        assert_eq!(
            ordered,
            vec![
                "162.159.135.232:443".parse::<SocketAddr>().unwrap(),
                "[2606:4700::1111]:443".parse::<SocketAddr>().unwrap(),
            ]
        );
    }
}

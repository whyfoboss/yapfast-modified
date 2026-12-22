//! Application-only DNS resolution with validated RFC 8484 DNS-over-HTTPS
//! fallback, direct bootstrap IPs (no recursive system DNS), TTL caching, and
//! concurrent lookup coalescing.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Notify,
    time::timeout,
};

use super::policy::{
    FallbackBudget, TestFixture, active_fixture, filter_usable_addrs, is_usable_public_ip,
    normalize_dns_host, order_ipv4_first,
};

use super::tls_frag::{FragmentingTcpStream, Split};

/// Well-known RFC 8484 DoH resolvers reached directly by IP (no system DNS
/// lookup) while still validating their standard DNS-name TLS certificates.
pub const DOH_RESOLVERS: [(&str, &str, &str, &str); 4] = [
    (
        "Cloudflare",
        "1.1.1.1:443",
        "cloudflare-dns.com",
        "/dns-query",
    ),
    (
        "Google Public DNS",
        "8.8.8.8:443",
        "dns.google",
        "/dns-query",
    ),
    (
        "Cloudflare",
        "1.0.0.1:443",
        "cloudflare-dns.com",
        "/dns-query",
    ),
    (
        "Google Public DNS",
        "8.8.4.4:443",
        "dns.google",
        "/dns-query",
    ),
];

const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_AAAA: u16 = 28;
const DNS_CLASS_IN: u16 = 1;
const MIN_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_DNS_RESPONSE_BYTES: usize = 4096;
const MAX_HTTP_HEADER_BYTES: usize = 8192;
const MAX_CACHE_ENTRIES: usize = 128;

#[derive(Clone, Debug)]
pub struct SystemLookup {
    pub usable: Vec<SocketAddr>,
    pub raw_count: usize,
    pub had_unusable_only: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
struct CachedDohEntry {
    ips: Vec<IpAddr>,
    expires_at: Instant,
    resolver_name: &'static str,
}

#[derive(Default)]
struct DohCacheState {
    entries: HashMap<String, CachedDohEntry>,
    in_flight: HashMap<String, Arc<Notify>>,
}

static DOH_CACHE: Mutex<Option<DohCacheState>> = Mutex::new(None);

fn with_cache<T>(f: impl FnOnce(&mut DohCacheState) -> T) -> T {
    let mut guard = DOH_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(DohCacheState::default))
}

pub fn clear_cache() {
    with_cache(|state| {
        state.entries.clear();
        for notify in state.in_flight.values() {
            notify.notify_waiters();
        }
        state.in_flight.clear();
    });
}

/// Performs normal system DNS resolution with a bounded timeout and filters
/// out unusable/sinkhole addresses, preferring IPv4 ahead of IPv6.
pub async fn resolve_system(host: &str, port: u16, budget: FallbackBudget) -> SystemLookup {
    let fixture = active_fixture();
    let raw_addrs = if let Some(fixture) = fixture.as_ref() {
        match (fixture.system_dns)(host, port) {
            Some(addrs) => Ok(addrs),
            None => Err("system DNS fixture returned NXDOMAIN/error".to_owned()),
        }
    } else {
        match timeout(
            budget.system_dns_timeout,
            tokio::net::lookup_host((host, port)),
        )
        .await
        {
            Ok(Ok(iter)) => Ok(iter.collect::<Vec<_>>()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("system DNS timed out".to_owned()),
        }
    };

    match raw_addrs {
        Ok(addrs) => {
            let raw_count = addrs.len();
            let usable = match fixture.as_ref() {
                Some(fixture) => {
                    let mut out = Vec::with_capacity(addrs.len());
                    for addr in order_ipv4_first(addrs) {
                        if fixture.is_ip_usable(addr.ip()) && !out.contains(&addr) {
                            out.push(addr);
                        }
                    }
                    out
                }
                None => filter_usable_addrs(addrs, false),
            };
            let had_unusable_only = raw_count > 0 && usable.is_empty();
            SystemLookup {
                usable,
                raw_count,
                had_unusable_only,
                error: None,
            }
        }
        Err(error) => SystemLookup {
            usable: Vec::new(),
            raw_count: 0,
            had_unusable_only: false,
            error: Some(error),
        },
    }
}

/// Resolves an eligible Discord hostname using cached or live RFC 8484 DoH,
/// coalescing concurrent lookups for the same host.
pub async fn resolve_doh(
    host: &str,
    port: u16,
    budget: FallbackBudget,
    deadline: Instant,
) -> Result<(Vec<SocketAddr>, &'static str)> {
    let normalized = normalize_dns_host(host).context("invalid hostname for DoH")?;
    let fixture = active_fixture();
    let effective_port = fixture
        .as_ref()
        .and_then(|f| f.port_override)
        .unwrap_or(port);

    loop {
        let wait_notify = with_cache(|state| {
            let now = Instant::now();
            if let Some(entry) = state.entries.get(&normalized)
                && entry.expires_at > now
            {
                let addrs = entry
                    .ips
                    .iter()
                    .map(|ip| SocketAddr::new(*ip, effective_port))
                    .collect();
                return Ok(Some((addrs, entry.resolver_name)));
            }
            if let Some(notify) = state.in_flight.get(&normalized) {
                return Err(notify.clone());
            }
            let notify = Arc::new(Notify::new());
            state.in_flight.insert(normalized.clone(), notify);
            Ok(None)
        });

        match wait_notify {
            Ok(Some(hit)) => return Ok(hit),
            Err(notify) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    bail!("DoH resolution budget exhausted while waiting on coalesced query");
                }
                let _ = timeout(remaining, notify.notified()).await;
            }
            Ok(None) => {
                // Leader performs the query and always cleans up `in_flight` even on cancel.
                struct InFlightGuard {
                    host: String,
                }
                impl Drop for InFlightGuard {
                    fn drop(&mut self) {
                        with_cache(|state| {
                            if let Some(notify) = state.in_flight.remove(&self.host) {
                                notify.notify_waiters();
                            }
                        });
                    }
                }
                let _guard = InFlightGuard {
                    host: normalized.clone(),
                };

                let (ips, ttl, resolver_name) =
                    query_doh_uncached(&normalized, budget, deadline, fixture.as_deref()).await?;

                let expires_at = Instant::now() + ttl.clamp(MIN_CACHE_TTL, MAX_CACHE_TTL);
                with_cache(|state| {
                    if state.entries.len() >= MAX_CACHE_ENTRIES
                        && !state.entries.contains_key(&normalized)
                    {
                        let now = Instant::now();
                        state.entries.retain(|_, v| v.expires_at > now);
                        if state.entries.len() >= MAX_CACHE_ENTRIES {
                            state.entries.clear();
                        }
                    }
                    state.entries.insert(
                        normalized.clone(),
                        CachedDohEntry {
                            ips: ips.clone(),
                            expires_at,
                            resolver_name,
                        },
                    );
                });

                let addrs = ips
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, effective_port))
                    .collect();
                return Ok((addrs, resolver_name));
            }
        }
    }
}

async fn query_doh_uncached(
    host: &str,
    budget: FallbackBudget,
    deadline: Instant,
    fixture: Option<&TestFixture>,
) -> Result<(Vec<IpAddr>, Duration, &'static str)> {
    let tls = match fixture.and_then(|f| f.tls_config.clone()) {
        Some(cfg) => cfg,
        None => crate::websocket::config().context("could not initialize TLS for DoH")?,
    };

    let endpoints: Vec<(&'static str, SocketAddr, String, String)> = match fixture {
        Some(fixture) => fixture
            .doh_endpoints
            .iter()
            .map(|(addr, sni, path)| ("Local DoH fixture", *addr, sni.clone(), path.clone()))
            .collect(),
        None => DOH_RESOLVERS
            .iter()
            .filter_map(|(name, addr, sni, path)| {
                Some((
                    *name,
                    addr.parse().ok()?,
                    (*sni).to_owned(),
                    (*path).to_owned(),
                ))
            })
            .collect(),
    };

    if endpoints.is_empty() {
        bail!("no DoH resolvers configured");
    }

    let mut last_error = anyhow!("DoH resolution failed");
    // Alternate providers before trying their secondary IPs. Keep one shared
    // deadline for the A and AAAA queries and leave time for the next resolver.
    let count = endpoints.len();
    for (index, (name, addr, sni, path)) in endpoints.into_iter().enumerate() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let slots = (count - index).min(DOH_RESOLVERS.len()) as u32;
        let step_timeout = budget.doh_timeout.min(remaining / slots);
        let fragment_delay = (index >= 2).then_some(budget.fragment_delay);
        let query = query_single_resolver(addr, &sni, &path, host, &tls, fragment_delay, fixture);
        match timeout(step_timeout, query).await {
            Ok(Ok((ips, ttl))) if !ips.is_empty() => return Ok((ips, ttl, name)),
            Ok(Ok(_)) => {
                last_error = anyhow!("{name} returned no usable addresses for {host}");
            }
            Ok(Err(error)) => {
                tracing::debug!(resolver = name, %error, "DoH resolver attempt failed");
                last_error = error;
            }
            Err(_) => last_error = anyhow!("{name} DoH query timed out"),
        }
    }
    Err(last_error)
}

async fn query_single_resolver(
    addr: SocketAddr,
    sni: &str,
    path: &str,
    host: &str,
    tls: &Arc<rustls::ClientConfig>,
    fragment_delay: Option<Duration>,
    fixture: Option<&TestFixture>,
) -> Result<(Vec<IpAddr>, Duration)> {
    // Query IPv4 (A) first so broken ISP IPv6 paths cannot stall or win ahead of IPv4.
    let (mut ips, mut min_ttl) = doh_exchange(
        addr,
        sni,
        path,
        host,
        DNS_TYPE_A,
        tls,
        fragment_delay,
        fixture,
    )
    .await?;
    if ips.is_empty() {
        let (v6, v6_ttl) = doh_exchange(
            addr,
            sni,
            path,
            host,
            DNS_TYPE_AAAA,
            tls,
            fragment_delay,
            fixture,
        )
        .await?;
        ips = v6;
        min_ttl = v6_ttl;
    }
    Ok((ips, min_ttl))
}

#[allow(clippy::too_many_arguments)]
async fn doh_exchange(
    addr: SocketAddr,
    sni: &str,
    path: &str,
    host: &str,
    qtype: u16,
    tls: &Arc<rustls::ClientConfig>,
    fragment_delay: Option<Duration>,
    fixture: Option<&TestFixture>,
) -> Result<(Vec<IpAddr>, Duration)> {
    let txid: u16 = rand::random();
    let query = build_dns_query(txid, host, qtype)?;
    let server_name = rustls::pki_types::ServerName::try_from(sni.to_owned())
        .map_err(|_| anyhow!("invalid DoH server name"))?;

    let tcp = TcpStream::connect(addr)
        .await
        .context("could not connect to DoH resolver")?;
    let _ = tcp.set_nodelay(true);
    let tcp = if let Some(fragment_delay) = fragment_delay {
        FragmentingTcpStream::new(tcp, fragment_delay, Split::EarlyAndSni)
    } else {
        FragmentingTcpStream::new_passthrough(tcp)
    };
    let mut tls_stream = tokio_rustls::TlsConnector::from(tls.clone())
        .connect(server_name, tcp)
        .await
        .context("DoH TLS handshake failed")?;

    // Minimal RFC 8484 POST request: carries only the binary DNS query for
    // the eligible Discord hostname — no cookies, tokens, URLs, or account info.
    let header = format!(
        "POST {path} HTTP/1.1\r\n\
             Host: {sni}\r\n\
             Content-Type: application/dns-message\r\n\
             Accept: application/dns-message\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
        query.len()
    );
    tls_stream.write_all(header.as_bytes()).await?;
    tls_stream.write_all(&query).await?;
    tls_stream.flush().await?;

    let raw_dns = read_http_dns_body(&mut tls_stream).await?;

    let (parsed_ips, min_ttl) = parse_dns_response(&raw_dns, txid, host, qtype)?;
    let mut usable = Vec::with_capacity(parsed_ips.len());
    for ip in parsed_ips {
        let ok = match fixture {
            Some(f) => f.is_ip_usable(ip),
            None => is_usable_public_ip(ip),
        };
        if ok && !usable.contains(&ip) {
            usable.push(ip);
        }
    }
    Ok((usable, min_ttl))
}

async fn read_http_dns_body<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    let header_end;
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            bail!("DoH HTTP response headers too large");
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            bail!("DoH resolver closed connection before response headers");
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let head = std::str::from_utf8(&buf[..header_end - 4])
        .context("DoH response headers are not valid UTF-8")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status_code = status_line.split_whitespace().nth(1).unwrap_or_default();
    if status_code != "200" {
        bail!("DoH resolver answered HTTP {status_code}");
    }

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse::<usize>().ok();
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }

    let mut body = buf.split_off(header_end);
    if let Some(expected) = content_length {
        if expected > MAX_DNS_RESPONSE_BYTES {
            bail!("DoH response exceeds maximum DNS message size");
        }
        while body.len() < expected {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                bail!("DoH response truncated");
            }
            let take = n.min(expected - body.len());
            body.extend_from_slice(&chunk[..take]);
        }
        body.truncate(expected);
        return Ok(body);
    }

    while body.len() <= MAX_DNS_RESPONSE_BYTES + 256 {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }

    if chunked {
        return decode_chunked(&body);
    }
    if body.len() > MAX_DNS_RESPONSE_BYTES {
        bail!("DoH response exceeds maximum DNS message size");
    }
    Ok(body)
}

fn decode_chunked(mut raw: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") else {
            bail!("malformed chunked DoH response");
        };
        let size_str = std::str::from_utf8(&raw[..pos])
            .context("invalid chunk size")?
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        let size = usize::from_str_radix(size_str, 16).context("invalid hex chunk size")?;
        raw = &raw[pos + 2..];
        if size == 0 {
            break;
        }
        if out.len().saturating_add(size) > MAX_DNS_RESPONSE_BYTES {
            bail!("chunked DoH response exceeds maximum DNS message size");
        }
        if raw.len() < size + 2 || &raw[size..size + 2] != b"\r\n" {
            bail!("truncated chunked DoH response");
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
    Ok(out)
}

/// Encodes an RFC 1035 DNS query for `(host, qtype)` with RD=1.
pub fn build_dns_query(txid: u16, host: &str, qtype: u16) -> Result<Vec<u8>> {
    let normalized = normalize_dns_host(host).context("invalid DNS query hostname")?;
    let mut out = Vec::with_capacity(12 + normalized.len() + 6);
    out.extend_from_slice(&txid.to_be_bytes());
    // Flags: standard query, RD=1 (0x0100)
    out.extend_from_slice(&0x0100u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    out.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT = 0
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT = 0
    for label in normalized.split('.') {
        let len = u8::try_from(label.len()).context("DNS label too long")?;
        out.push(len);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0); // Root label
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    Ok(out)
}

/// Parses an RFC 1035 DNS wire response, validating TXID, flags, question
/// name, and strictly bounds-checking all labels and compression pointers.
pub fn parse_dns_response(
    packet: &[u8],
    expected_txid: u16,
    expected_host: &str,
    expected_qtype: u16,
) -> Result<(Vec<IpAddr>, Duration)> {
    if packet.len() < 12 || packet.len() > MAX_DNS_RESPONSE_BYTES {
        bail!("invalid DNS response length ({})", packet.len());
    }
    let txid = u16::from_be_bytes([packet[0], packet[1]]);
    if txid != expected_txid {
        bail!("DNS response TXID mismatch");
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let qr = (flags & 0x8000) != 0;
    let tc = (flags & 0x0200) != 0;
    let rcode = flags & 0x000f;
    if !qr {
        bail!("DNS packet is not a response");
    }
    if tc {
        bail!("DNS response was truncated");
    }
    if rcode != 0 {
        bail!("DNS response returned RCODE {rcode}");
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    let ancount = u16::from_be_bytes([packet[6], packet[7]]);
    if qdcount != 1 {
        bail!("unexpected DNS question count {qdcount}");
    }

    let mut offset = 12usize;
    let (qname, next_offset) = read_dns_name(packet, offset)?;
    offset = next_offset;
    if offset.checked_add(4).is_none_or(|end| end > packet.len()) {
        bail!("truncated DNS question section");
    }
    if !qname.eq_ignore_ascii_case(expected_host) {
        bail!("DNS response question hostname mismatch");
    }
    let qtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
    let qclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
    if qtype != expected_qtype || qclass != DNS_CLASS_IN {
        bail!("DNS response question type/class mismatch");
    }
    offset += 4;

    let mut ips = Vec::new();
    let mut min_ttl: Option<u32> = None;

    for _ in 0..ancount {
        let (_name, next) = read_dns_name(packet, offset)?;
        offset = next;
        if offset.checked_add(10).is_none_or(|end| end > packet.len()) {
            bail!("truncated DNS answer header");
        }
        let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let rclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        let ttl = u32::from_be_bytes([
            packet[offset + 4],
            packet[offset + 5],
            packet[offset + 6],
            packet[offset + 7],
        ]);
        let rdlen = usize::from(u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]));
        offset += 10;
        let Some(rdata_end) = offset.checked_add(rdlen) else {
            bail!("DNS rdata length overflow");
        };
        if rdata_end > packet.len() {
            bail!("truncated DNS answer rdata");
        }
        let rdata = &packet[offset..rdata_end];
        offset = rdata_end;

        if rclass != DNS_CLASS_IN {
            continue;
        }
        match (rtype, rdata.len()) {
            (DNS_TYPE_A, 4) if expected_qtype == DNS_TYPE_A => {
                ips.push(IpAddr::V4(Ipv4Addr::new(
                    rdata[0], rdata[1], rdata[2], rdata[3],
                )));
                min_ttl = Some(min_ttl.map_or(ttl, |cur| cur.min(ttl)));
            }
            (DNS_TYPE_AAAA, 16) if expected_qtype == DNS_TYPE_AAAA => {
                let octets: [u8; 16] = rdata.try_into().expect("checked 16 bytes");
                ips.push(IpAddr::V6(Ipv6Addr::from(octets)));
                min_ttl = Some(min_ttl.map_or(ttl, |cur| cur.min(ttl)));
            }
            _ => {}
        }
    }

    let ttl = Duration::from_secs(u64::from(min_ttl.unwrap_or(60)));
    Ok((ips, ttl))
}

fn read_dns_name(packet: &[u8], start: usize) -> Result<(String, usize)> {
    let mut name = String::new();
    let mut pos = start;
    let mut jumped = false;
    let mut end_after_first_jump = start;
    let mut hops = 0usize;

    loop {
        if pos >= packet.len() {
            bail!("DNS name extends past packet end");
        }
        let len = packet[pos];
        if len == 0 {
            if !jumped {
                end_after_first_jump = pos + 1;
            }
            break;
        }
        if (len & 0xc0) == 0xc0 {
            if pos + 1 >= packet.len() {
                bail!("truncated DNS compression pointer");
            }
            let target = usize::from(u16::from_be_bytes([len & 0x3f, packet[pos + 1]]));
            // Pointer must point strictly backwards to prevent compression loops.
            if target >= pos || target >= packet.len() {
                bail!("invalid DNS compression pointer");
            }
            hops += 1;
            if hops > 16 {
                bail!("too many DNS compression pointer hops");
            }
            if !jumped {
                end_after_first_jump = pos + 2;
                jumped = true;
            }
            pos = target;
            continue;
        }
        if (len & 0xc0) != 0 {
            bail!("unsupported DNS label type");
        }
        let label_len = usize::from(len);
        pos += 1;
        let Some(label_end) = pos.checked_add(label_len) else {
            bail!("DNS label length overflow");
        };
        if label_end > packet.len() {
            bail!("truncated DNS label");
        }
        let label =
            std::str::from_utf8(&packet[pos..label_end]).context("DNS label is not valid UTF-8")?;
        if !name.is_empty() {
            name.push('.');
        }
        if name.len() + label.len() > 253 {
            bail!("DNS name exceeds 253 bytes");
        }
        name.push_str(label);
        pos = label_end;
    }

    Ok((name, end_after_first_jump))
}

/// Helper used by local tests to construct a valid RFC 1035 wire DNS response
/// for a given query packet.
#[cfg(test)]
pub fn build_test_dns_response(query: &[u8], ips: &[IpAddr], ttl_secs: u32) -> Vec<u8> {
    assert!(query.len() >= 12);
    let txid = [query[0], query[1]];
    let (_, q_end_name) = read_dns_name(query, 12).unwrap();
    let question_end = q_end_name + 4;
    let qtype = u16::from_be_bytes([query[q_end_name], query[q_end_name + 1]]);
    let matching: Vec<IpAddr> = ips
        .iter()
        .copied()
        .filter(|ip| {
            matches!(
                (qtype, ip),
                (DNS_TYPE_A, IpAddr::V4(_)) | (DNS_TYPE_AAAA, IpAddr::V6(_))
            )
        })
        .collect();

    let mut out = Vec::new();
    out.extend_from_slice(&txid);
    out.extend_from_slice(&0x8180u16.to_be_bytes()); // QR=1, RD=1, RA=1, RCODE=0
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    out.extend_from_slice(&(matching.len() as u16).to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[12..question_end]);

    for ip in matching {
        // Pointer back to QNAME at offset 12 (0xC00C)
        out.extend_from_slice(&[0xc0, 0x0c]);
        match ip {
            IpAddr::V4(v4) => {
                out.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
                out.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
                out.extend_from_slice(&ttl_secs.to_be_bytes());
                out.extend_from_slice(&4u16.to_be_bytes());
                out.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                out.extend_from_slice(&DNS_TYPE_AAAA.to_be_bytes());
                out.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
                out.extend_from_slice(&ttl_secs.to_be_bytes());
                out.extend_from_slice(&16u16.to_be_bytes());
                out.extend_from_slice(&v6.octets());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_parses_rfc1035_wire_messages() {
        let query = build_dns_query(0x4242, "discord.com", DNS_TYPE_A).unwrap();
        let response = build_test_dns_response(
            &query,
            &[
                IpAddr::V4(Ipv4Addr::new(162, 159, 135, 232)),
                IpAddr::V4(Ipv4Addr::new(162, 159, 136, 232)),
            ],
            120,
        );
        let (ips, ttl) = parse_dns_response(&response, 0x4242, "discord.com", DNS_TYPE_A).unwrap();
        assert_eq!(
            ips,
            vec![
                IpAddr::V4(Ipv4Addr::new(162, 159, 135, 232)),
                IpAddr::V4(Ipv4Addr::new(162, 159, 136, 232)),
            ]
        );
        assert_eq!(ttl, Duration::from_secs(120));

        // Wrong TXID rejected.
        assert!(parse_dns_response(&response, 0x1111, "discord.com", DNS_TYPE_A).is_err());
        // Wrong hostname rejected.
        assert!(parse_dns_response(&response, 0x4242, "other.com", DNS_TYPE_A).is_err());
        // Compression loop rejected.
        let mut loop_pkt = response.clone();
        loop_pkt[12] = 0xc0;
        loop_pkt[13] = 0x0c;
        assert!(parse_dns_response(&loop_pkt, 0x4242, "discord.com", DNS_TYPE_A).is_err());
    }
}

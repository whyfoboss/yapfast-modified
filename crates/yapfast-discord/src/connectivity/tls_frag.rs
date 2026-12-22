//! RFC 8446 §5.1 standards-compatible TLS ClientHello record fragmentation.
//!
//! Splits the initial ClientHello `TLSPlaintext` record into multiple valid
//! non-empty `TLSPlaintext` records whose concatenated handshake payload is
//! bit-for-bit identical to the original ClientHello, placing a record boundary
//! inside the SNI hostname (specifically cutting the `"discord"` label) and
//! flushing each record separately with `TCP_NODELAY`.

use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use anyhow::{Result, bail};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    time::Sleep,
};

pub const TLS_CONTENT_TYPE_HANDSHAKE: u8 = 0x16;
pub const TLS_CONTENT_TYPE_ALERT: u8 = 0x15;
pub const TLS_HANDSHAKE_CLIENT_HELLO: u8 = 0x01;
pub const TLS_RECORD_HEADER_LEN: usize = 5;
pub const MAX_TLS_RECORD_PAYLOAD: usize = 16_384;
/// Upper bound on buffering the initial ClientHello record.
pub const MAX_CLIENT_HELLO_RECORD: usize = TLS_RECORD_HEADER_LEN + MAX_TLS_RECORD_PAYLOAD;

/// Locates the SNI hostname byte range `[start..end)` inside a TLS ClientHello
/// handshake message payload (starting at `HandshakeType = 0x01`).
pub fn find_client_hello_sni_range(payload: &[u8]) -> Option<(usize, usize)> {
    // HandshakeType (1) + uint24 length (3) + legacy_version (2) + random (32) = 38
    if payload.len() < 39 || payload[0] != TLS_HANDSHAKE_CLIENT_HELLO {
        return None;
    }
    let hs_len = ((usize::from(payload[1])) << 16)
        | ((usize::from(payload[2])) << 8)
        | usize::from(payload[3]);
    let end = 4usize.checked_add(hs_len)?;
    if end > payload.len() {
        return None;
    }
    let body = &payload[..end];
    let mut pos = 38;

    // legacy_session_id
    let sid_len = usize::from(*body.get(pos)?);
    pos = pos.checked_add(1)?.checked_add(sid_len)?;

    // cipher_suites
    let cs_len = usize::from(u16::from_be_bytes([*body.get(pos)?, *body.get(pos + 1)?]));
    pos = pos.checked_add(2)?.checked_add(cs_len)?;

    // legacy_compression_methods
    let cm_len = usize::from(*body.get(pos)?);
    pos = pos.checked_add(1)?.checked_add(cm_len)?;

    // extensions
    let ext_total = usize::from(u16::from_be_bytes([*body.get(pos)?, *body.get(pos + 1)?]));
    pos = pos.checked_add(2)?;
    let ext_end = pos.checked_add(ext_total)?;
    if ext_end > body.len() {
        return None;
    }

    while pos + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let ext_len = usize::from(u16::from_be_bytes([body[pos + 2], body[pos + 3]]));
        pos += 4;
        let next = pos.checked_add(ext_len)?;
        if next > ext_end {
            return None;
        }
        if ext_type == 0x0000 {
            // server_name_list: list_len (2), name_type (1), name_len (2), host_name
            if ext_len < 5 {
                return None;
            }
            let list_len = usize::from(u16::from_be_bytes([body[pos], body[pos + 1]]));
            let list_end = pos + 2 + list_len;
            if list_end > next {
                return None;
            }
            let mut item = pos + 2;
            while item + 3 <= list_end {
                let name_type = body[item];
                let name_len = usize::from(u16::from_be_bytes([body[item + 1], body[item + 2]]));
                let name_start = item + 3;
                let name_end = name_start.checked_add(name_len)?;
                if name_end > list_end {
                    return None;
                }
                if name_type == 0 && name_len > 0 {
                    return Some((name_start, name_end));
                }
                item = name_end;
            }
            return None;
        }
        pos = next;
    }
    None
}

/// Chooses the split offset inside `payload` so the TLS record boundary falls
/// directly inside the SNI hostname — cutting inside `"discord"` when present
/// so neither fragment contains `"discord"` or the full domain name.
fn choose_sni_split(payload: &[u8]) -> usize {
    if let Some((start, end)) = find_client_hello_sni_range(payload) {
        let sni = &payload[start..end];
        if sni.len() >= 2 {
            // Prefer cutting right inside the "discord" substring (`dis` | `cord...`)
            // so subdomains like `remote-auth-gateway.discord.gg` cannot leave
            // `discord.gg` intact in the second record.
            let lower: Vec<u8> = sni.iter().map(u8::to_ascii_lowercase).collect();
            if let Some(rel) = lower.windows(7).position(|w| w == b"discord") {
                return start + rel + 3;
            }
            return start + (sni.len() / 2).max(1);
        }
    }
    (payload.len() / 2).clamp(1, payload.len().saturating_sub(1))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    Sni,
    EarlyAndSni,
}

/// Splits a ClientHello into non-empty RFC 8446 §5.1 records without changing
/// the handshake payload or the server name.
///
/// Returns `None` if `record` is not a complete single Handshake ClientHello
/// record or is too short to split.
pub fn fragment_client_hello_record(record: &[u8], split: Split) -> Option<Vec<Vec<u8>>> {
    if record.len() < TLS_RECORD_HEADER_LEN + 2 {
        return None;
    }
    if record[0] != TLS_CONTENT_TYPE_HANDSHAKE {
        return None;
    }
    let ver_hi = record[1];
    let ver_lo = record[2];
    if ver_hi != 0x03 {
        return None;
    }
    let declared_len = usize::from(u16::from_be_bytes([record[3], record[4]]));
    if !(2..=MAX_TLS_RECORD_PAYLOAD).contains(&declared_len) {
        return None;
    }
    if record.len() != TLS_RECORD_HEADER_LEN + declared_len {
        return None;
    }
    let payload = &record[TLS_RECORD_HEADER_LEN..];
    if payload[0] != TLS_HANDSHAKE_CLIENT_HELLO {
        return None;
    }

    let sni_split = choose_sni_split(payload);
    if sni_split == 0 || sni_split >= payload.len() {
        return None;
    }

    // If SNI sits after a large post-quantum key share (>1000 bytes), also
    // split an early prefix so the first TCP segment stays small (<1 MSS).
    let mut points = Vec::with_capacity(3);
    if split == Split::EarlyAndSni && sni_split > 1 {
        // Leave only the handshake type in the first record, before its length.
        points.push(1);
    }
    if sni_split > 1000 {
        points.push(512usize);
    }
    points.push(sni_split);

    let mut out = Vec::with_capacity(points.len() + 1);
    let mut prev = 0usize;
    for split in points {
        out.push(wrap_tls_record(ver_hi, ver_lo, &payload[prev..split]));
        prev = split;
    }
    out.push(wrap_tls_record(ver_hi, ver_lo, &payload[prev..]));
    Some(out)
}

fn wrap_tls_record(ver_hi: u8, ver_lo: u8, fragment: &[u8]) -> Vec<u8> {
    debug_assert!(!fragment.is_empty() && fragment.len() <= MAX_TLS_RECORD_PAYLOAD);
    let len = fragment.len() as u16;
    let mut rec = Vec::with_capacity(TLS_RECORD_HEADER_LEN + fragment.len());
    rec.push(TLS_CONTENT_TYPE_HANDSHAKE);
    rec.push(ver_hi);
    rec.push(ver_lo);
    rec.extend_from_slice(&len.to_be_bytes());
    rec.extend_from_slice(fragment);
    rec
}

/// Reads the initial TLS record (bounded at `MAX_CLIENT_HELLO_RECORD`) from
/// `stream` without consuming any subsequent bytes.
pub async fn read_initial_tls_record<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Vec<u8>> {
    let mut header = [0u8; TLS_RECORD_HEADER_LEN];
    stream.read_exact(&mut header).await?;
    if header[0] != TLS_CONTENT_TYPE_HANDSHAKE || header[1] != 0x03 {
        bail!("expected TLS Handshake record from client");
    }
    let len = usize::from(u16::from_be_bytes([header[3], header[4]]));
    if len == 0 || len > MAX_TLS_RECORD_PAYLOAD {
        bail!("invalid TLS ClientHello record length ({len})");
    }
    let mut record = vec![0u8; TLS_RECORD_HEADER_LEN + len];
    record[..TLS_RECORD_HEADER_LEN].copy_from_slice(&header);
    stream
        .read_exact(&mut record[TLS_RECORD_HEADER_LEN..])
        .await?;
    Ok(record)
}

/// Writes fragmented TLS ClientHello records over `tcp` with `TCP_NODELAY`,
/// flushing each record separately with a brief inter-record pause so Windows
/// Winsock transmits distinct TCP segments instead of coalescing them.
pub async fn write_fragmented_client_hello(
    tcp: &mut TcpStream,
    raw_record: &[u8],
    inter_record_delay: Duration,
    split: Split,
) -> io::Result<bool> {
    let _ = tcp.set_nodelay(true);
    let Some(records) = fragment_client_hello_record(raw_record, split) else {
        tcp.write_all(raw_record).await?;
        tcp.flush().await?;
        return Ok(false);
    };
    for (idx, rec) in records.iter().enumerate() {
        tcp.write_all(rec).await?;
        tcp.flush().await?;
        if idx + 1 < records.len() && !inter_record_delay.is_zero() {
            tokio::time::sleep(inter_record_delay).await;
        }
    }
    Ok(true)
}

/// In-process `AsyncRead + AsyncWrite` wrapper around `TcpStream` that
/// intercepts only the first TLS ClientHello record written by `tokio_rustls`,
/// fragments it into RFC 8446 §5.1 records with separate flushed writes, and
/// then transitions to zero-overhead pass-through for the rest of the stream.
#[derive(Debug)]
pub struct FragmentingTcpStream {
    inner: TcpStream,
    delay: Duration,
    state: FragState,
}

#[derive(Debug)]
enum FragState {
    /// Collecting the first TLS Handshake record from `rustls`.
    Collecting {
        split: Split,
        buf: Vec<u8>,
        expected: Option<usize>,
    },
    /// Writing the fragmented records one by one with `flush` + async sleep.
    Flushing {
        records: Vec<Vec<u8>>,
        record_idx: usize,
        byte_offset: usize,
        needs_flush: bool,
        sleep: Option<Pin<Box<Sleep>>>,
    },
    /// Pass-through for all subsequent TLS traffic.
    PassThrough,
}

impl FragmentingTcpStream {
    pub fn new(inner: TcpStream, delay: Duration, split: Split) -> Self {
        let _ = inner.set_nodelay(true);
        Self {
            inner,
            delay,
            state: FragState::Collecting {
                split,
                buf: Vec::with_capacity(2048),
                expected: None,
            },
        }
    }

    pub fn new_passthrough(inner: TcpStream) -> Self {
        let _ = inner.set_nodelay(true);
        Self {
            inner,
            delay: Duration::ZERO,
            state: FragState::PassThrough,
        }
    }

    pub fn into_inner(self) -> TcpStream {
        self.inner
    }

    fn poll_flush_fragments(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            let FragState::Flushing {
                records,
                record_idx,
                byte_offset,
                needs_flush,
                sleep,
            } = &mut self.state
            else {
                return Poll::Ready(Ok(()));
            };

            if let Some(timer) = sleep.as_mut() {
                match timer.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(()) => *sleep = None,
                }
            }

            if *record_idx >= records.len() {
                self.state = FragState::PassThrough;
                return Poll::Ready(Ok(()));
            }

            let rec = &records[*record_idx];
            if *byte_offset < rec.len() {
                match Pin::new(&mut self.inner).poll_write(cx, &rec[*byte_offset..]) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "socket closed while writing fragmented ClientHello",
                        )));
                    }
                    Poll::Ready(Ok(n)) => {
                        *byte_offset += n;
                        if *byte_offset == rec.len() {
                            *needs_flush = true;
                        }
                        continue;
                    }
                }
            }

            if *needs_flush {
                match Pin::new(&mut self.inner).poll_flush(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Ready(Ok(())) => {
                        *needs_flush = false;
                        *record_idx += 1;
                        *byte_offset = 0;
                        if *record_idx < records.len() && !self.delay.is_zero() {
                            *sleep = Some(Box::pin(tokio::time::sleep(self.delay)));
                        }
                        continue;
                    }
                }
            }
        }
    }
}

impl AsyncRead for FragmentingTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // Ensure any queued ClientHello fragments have been driven out before waiting on reads.
        if matches!(self.state, FragState::Flushing { .. }) {
            let _ = self.poll_flush_fragments(cx)?;
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for FragmentingTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.as_mut().get_mut();
        match &mut this.state {
            FragState::PassThrough => Pin::new(&mut this.inner).poll_write(cx, buf),
            FragState::Flushing { .. } => match this.poll_flush_fragments(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_write(cx, buf),
            },
            FragState::Collecting {
                split,
                buf: collected,
                expected,
            } => {
                if buf.is_empty() {
                    return Poll::Ready(Ok(0));
                }
                // Non-TLS or malformed first byte falls straight back to pass-through.
                if collected.is_empty() && buf[0] != TLS_CONTENT_TYPE_HANDSHAKE {
                    this.state = FragState::PassThrough;
                    return Pin::new(&mut this.inner).poll_write(cx, buf);
                }

                let mut consumed = 0usize;
                if expected.is_none() {
                    let need_header = TLS_RECORD_HEADER_LEN - collected.len();
                    let take = need_header.min(buf.len());
                    collected.extend_from_slice(&buf[..take]);
                    consumed += take;
                    if collected.len() == TLS_RECORD_HEADER_LEN {
                        let rec_len = usize::from(u16::from_be_bytes([collected[3], collected[4]]));
                        if collected[1] != 0x03 || !(2..=MAX_TLS_RECORD_PAYLOAD).contains(&rec_len)
                        {
                            let raw = std::mem::take(collected);
                            this.state = FragState::Flushing {
                                records: vec![raw],
                                record_idx: 0,
                                byte_offset: 0,
                                needs_flush: false,
                                sleep: None,
                            };
                            let _ = this.poll_flush_fragments(cx)?;
                            return Poll::Ready(Ok(consumed));
                        }
                        *expected = Some(TLS_RECORD_HEADER_LEN + rec_len);
                    }
                }

                if let Some(total) = *expected {
                    let remaining = total.saturating_sub(collected.len());
                    let avail = buf.len() - consumed;
                    let take = remaining.min(avail);
                    collected.extend_from_slice(&buf[consumed..consumed + take]);
                    consumed += take;

                    if collected.len() == total {
                        let raw = std::mem::take(collected);
                        let records =
                            fragment_client_hello_record(&raw, *split).unwrap_or_else(|| vec![raw]);
                        this.state = FragState::Flushing {
                            records,
                            record_idx: 0,
                            byte_offset: 0,
                            needs_flush: false,
                            sleep: None,
                        };
                        // Kick off the first write immediately.
                        if let Poll::Ready(Err(err)) = this.poll_flush_fragments(cx) {
                            return Poll::Ready(Err(err));
                        }
                    }
                }

                Poll::Ready(Ok(consumed))
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if matches!(this.state, FragState::Flushing { .. }) {
            match this.poll_flush_fragments(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => {}
            }
        }
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if matches!(this.state, FragState::Flushing { .. }) {
            match this.poll_flush_fragments(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => {}
            }
        }
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_client_hello_record(sni: &str) -> Vec<u8> {
        let sni_bytes = sni.as_bytes();
        // Build server_name extension payload
        let mut sni_ext = Vec::new();
        let list_len = (1 + 2 + sni_bytes.len()) as u16;
        sni_ext.extend_from_slice(&list_len.to_be_bytes());
        sni_ext.push(0x00); // host_name
        sni_ext.extend_from_slice(&(sni_bytes.len() as u16).to_be_bytes());
        sni_ext.extend_from_slice(sni_bytes);

        let mut exts = Vec::new();
        exts.extend_from_slice(&0x0000u16.to_be_bytes()); // server_name type
        exts.extend_from_slice(&(sni_ext.len() as u16).to_be_bytes());
        exts.extend_from_slice(&sni_ext);

        let mut ch_body = Vec::new();
        ch_body.extend_from_slice(&[0x03, 0x03]); // legacy_version TLS 1.2
        ch_body.extend_from_slice(&[0xaa; 32]); // random
        ch_body.push(0); // session_id_len
        ch_body.extend_from_slice(&2u16.to_be_bytes()); // cipher_suites_len
        ch_body.extend_from_slice(&[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
        ch_body.push(1); // compression_methods_len
        ch_body.push(0); // null compression
        ch_body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        ch_body.extend_from_slice(&exts);

        let mut hs = Vec::new();
        hs.push(TLS_HANDSHAKE_CLIENT_HELLO);
        let len = ch_body.len();
        hs.push(((len >> 16) & 0xff) as u8);
        hs.push(((len >> 8) & 0xff) as u8);
        hs.push((len & 0xff) as u8);
        hs.extend_from_slice(&ch_body);

        wrap_tls_record(0x03, 0x01, &hs)
    }

    #[test]
    fn fragments_client_hello_across_sni_and_reassembles_identically() {
        for host in [
            "discord.com",
            "remote-auth-gateway.discord.gg",
            "cdn.discordapp.com",
            "images-ext-1.discordapp.net",
            "rotterdam12345.discord.media",
        ] {
            let original = synthetic_client_hello_record(host);
            for (split, count) in [(Split::Sni, 2), (Split::EarlyAndSni, 3)] {
                let records =
                    fragment_client_hello_record(&original, split).expect("should fragment");
                assert_eq!(records.len(), count, "unexpected record count for {host}");

                let mut reassembled = Vec::new();
                for rec in &records {
                    assert_eq!(rec[0], TLS_CONTENT_TYPE_HANDSHAKE);
                    assert_eq!(&rec[1..3], &[0x03, 0x01]);
                    let payload_len = usize::from(u16::from_be_bytes([rec[3], rec[4]]));
                    assert!(payload_len > 0);
                    assert_eq!(rec.len(), TLS_RECORD_HEADER_LEN + payload_len);
                    let frag = &rec[TLS_RECORD_HEADER_LEN..];
                    // Neither record may contain "discord" contiguously.
                    let lower: Vec<u8> = frag.iter().map(u8::to_ascii_lowercase).collect();
                    assert!(
                        !lower.windows(7).any(|w| w == b"discord"),
                        "fragment still contained 'discord' for {host}"
                    );
                    reassembled.extend_from_slice(frag);
                }
                assert_eq!(
                    reassembled.as_slice(),
                    &original[TLS_RECORD_HEADER_LEN..],
                    "reassembled handshake payload must match original bit-for-bit"
                );
            }
        }
    }
}

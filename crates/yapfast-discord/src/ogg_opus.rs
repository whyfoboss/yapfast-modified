//! Pure-Rust RFC 7845 OggOpus container muxer and waveform generator for
//! Discord voice messages, built directly on top of [`crate::opus::Encoder`].

use anyhow::{Result, bail};
use base64::Engine;

use crate::opus::{Application, Encoder};

const SAMPLE_RATE: u32 = 48_000;
const FRAME_SAMPLES: usize = 960; // 20 ms at 48 kHz mono
const PRE_SKIP: u16 = 312; // standard libopus algorithmic delay at 48 kHz
const VOICE_BITRATE: i32 = 24_000;
const MAX_WAVEFORM_SAMPLES: usize = 256;
const PACKETS_PER_PAGE: usize = 25; // ~0.5 s per Ogg page

/// Encoded OggOpus audio + Discord voice-message attachment metadata.
#[derive(Clone, Debug)]
pub struct EncodedVoiceMessage {
    pub ogg: Vec<u8>,
    pub duration_secs: f64,
    pub waveform_base64: String,
}

/// Encodes 48 kHz mono 16-bit PCM into a valid RFC 7845 OggOpus file plus
/// Discord's base64 waveform preview (`<= 256` bytes).
pub fn encode_voice_message(pcm: &[i16]) -> Result<EncodedVoiceMessage> {
    if pcm.is_empty() {
        bail!("cannot encode an empty voice recording");
    }
    let duration_secs = (pcm.len() as f64) / f64::from(SAMPLE_RATE);
    let waveform = compute_waveform(pcm);
    let waveform_base64 = base64::engine::general_purpose::STANDARD.encode(&waveform);

    let mut encoder = Encoder::new(1, Application::Voice, VOICE_BITRATE)?;
    let mut packets: Vec<Vec<u8>> = Vec::with_capacity(pcm.len().div_ceil(FRAME_SAMPLES));
    let mut float_frame = [0.0f32; FRAME_SAMPLES];
    let mut out_buf = [0u8; 4096];

    for chunk in pcm.chunks(FRAME_SAMPLES) {
        for (dst, &sample) in float_frame.iter_mut().zip(chunk.iter()) {
            *dst = f32::from(sample) / 32768.0;
        }
        if chunk.len() < FRAME_SAMPLES {
            float_frame[chunk.len()..].fill(0.0);
        }
        let len = encoder.encode_float(&float_frame, &mut out_buf)?;
        packets.push(out_buf[..len].to_vec());
    }

    let serial = make_serial(pcm.len());
    let mut ogg = Vec::with_capacity(packets.iter().map(Vec::len).sum::<usize>() + 512);
    let mut seq = 0u32;

    // Page 0: BOS OpusHead (19 bytes).
    let head = opus_head_packet();
    write_ogg_page(&mut ogg, 0x02, 0, serial, &mut seq, &[head.as_slice()]);

    // Page 1: OpusTags.
    let tags = opus_tags_packet();
    write_ogg_page(&mut ogg, 0x00, 0, serial, &mut seq, &[tags.as_slice()]);

    // Audio pages.
    let total_samples = pcm.len() as u64 + u64::from(PRE_SKIP);
    let mut page_chunks: Vec<Vec<&[u8]>> = Vec::new();
    let mut current: Vec<&[u8]> = Vec::new();
    let mut current_segments = 0usize;
    for packet in &packets {
        let segs = packet.len() / 255 + 1;
        if !current.is_empty()
            && (current.len() >= PACKETS_PER_PAGE || current_segments + segs > 255)
        {
            page_chunks.push(std::mem::take(&mut current));
            current_segments = 0;
        }
        current.push(packet.as_slice());
        current_segments += segs;
    }
    if !current.is_empty() {
        page_chunks.push(current);
    }
    let mut encoded_samples = u64::from(PRE_SKIP);
    for (idx, group) in page_chunks.iter().enumerate() {
        let is_last = idx + 1 == page_chunks.len();
        encoded_samples = encoded_samples.saturating_add((group.len() * FRAME_SAMPLES) as u64);
        let granule = if is_last {
            total_samples
        } else {
            encoded_samples
        };
        let header_type = if is_last { 0x04 } else { 0x00 };
        write_ogg_page(&mut ogg, header_type, granule, serial, &mut seq, group);
    }

    Ok(EncodedVoiceMessage {
        ogg,
        duration_secs,
        waveform_base64,
    })
}

/// Computes up to 256 normalized amplitude samples (`0..=255`) matching
/// Discord's voice message waveform bar rendering.
pub fn compute_waveform(pcm: &[i16]) -> Vec<u8> {
    if pcm.is_empty() {
        return vec![0];
    }
    let count = (pcm.len() / 2400).clamp(16, MAX_WAVEFORM_SAMPLES);
    let count = count.min(pcm.len());
    let mut raw = Vec::with_capacity(count);
    let mut peak_rms = 0.0f64;
    for i in 0..count {
        let start = i * pcm.len() / count;
        let end = ((i + 1) * pcm.len() / count).max(start + 1).min(pcm.len());
        let slice = &pcm[start..end];
        let sum_sq: f64 = slice
            .iter()
            .map(|&s| {
                let f = f64::from(s) / 32768.0;
                f * f
            })
            .sum();
        let rms = (sum_sq / slice.len() as f64).sqrt();
        if rms > peak_rms {
            peak_rms = rms;
        }
        raw.push(rms);
    }
    let scale = if peak_rms > 0.02 { peak_rms } else { 1.0 };
    raw.into_iter()
        .map(|v| ((v / scale).sqrt().clamp(0.0, 1.0) * 255.0).round() as u8)
        .collect()
}

fn opus_head_packet() -> [u8; 19] {
    let mut buf = [0u8; 19];
    buf[0..8].copy_from_slice(b"OpusHead");
    buf[8] = 1; // version
    buf[9] = 1; // mono
    buf[10..12].copy_from_slice(&PRE_SKIP.to_le_bytes());
    buf[12..16].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    buf[16..18].copy_from_slice(&0i16.to_le_bytes()); // output gain
    buf[18] = 0; // channel mapping family 0
    buf
}

fn opus_tags_packet() -> Vec<u8> {
    let vendor = b"yapfast";
    let mut buf = Vec::with_capacity(8 + 4 + vendor.len() + 4);
    buf.extend_from_slice(b"OpusTags");
    buf.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    buf.extend_from_slice(vendor);
    buf.extend_from_slice(&0u32.to_le_bytes()); // 0 comments
    buf
}

fn make_serial(seed: usize) -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    nanos ^ (seed as u32).wrapping_mul(0x9E37_79B9)
}

fn write_ogg_page(
    out: &mut Vec<u8>,
    header_type: u8,
    granule: u64,
    serial: u32,
    seq: &mut u32,
    packets: &[&[u8]],
) {
    let mut segments = Vec::with_capacity(packets.len() * 2);
    for pkt in packets {
        let mut rem = pkt.len();
        while rem >= 255 {
            segments.push(255u8);
            rem -= 255;
        }
        segments.push(rem as u8);
    }
    if segments.is_empty() {
        return;
    }

    let total_pages = segments.len().div_ceil(255);
    let mut pkt_idx = 0usize;
    let mut pkt_off = 0usize;
    let mut continued = (header_type & 0x01) != 0;

    for (page_idx, seg_chunk) in segments.chunks(255).enumerate() {
        let is_first = page_idx == 0;
        let is_last = page_idx + 1 == total_pages;
        let mut flags = 0u8;
        if continued {
            flags |= 0x01;
        }
        if is_first {
            flags |= header_type & 0x02;
        }
        if is_last {
            flags |= header_type & 0x04;
        }
        let page_granule = if is_last { granule } else { u64::MAX };
        let body_len: usize = seg_chunk.iter().map(|&b| usize::from(b)).sum();

        let start = out.len();
        out.extend_from_slice(b"OggS");
        out.push(0); // stream structure version
        out.push(flags);
        out.extend_from_slice(&page_granule.to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&(*seq).to_le_bytes());
        let crc_pos = out.len();
        out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
        out.push(u8::try_from(seg_chunk.len()).expect("segment chunk capped at 255"));
        out.extend_from_slice(seg_chunk);

        let mut remaining = body_len;
        while remaining > 0 {
            let pkt = packets[pkt_idx];
            let avail = pkt.len() - pkt_off;
            if avail == 0 {
                pkt_idx += 1;
                pkt_off = 0;
                continue;
            }
            let take = avail.min(remaining);
            out.extend_from_slice(&pkt[pkt_off..pkt_off + take]);
            pkt_off += take;
            remaining -= take;
            if pkt_off == pkt.len() {
                pkt_idx += 1;
                pkt_off = 0;
            }
        }

        let crc = ogg_crc32(&out[start..]);
        out[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_le_bytes());
        *seq = seq.wrapping_add(1);
        continued = seg_chunk.last().copied() == Some(255);
    }
}

/// Official Ogg CRC32 (polynomial `0x04c11db7`, MSB-first, init 0, no final xor).
fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04c1_1db7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_ogg_opus_pages_and_waveform() {
        // 0.5 seconds of 440 Hz sine wave at 48 kHz mono.
        let samples: Vec<i16> = (0..24_000)
            .map(|i| {
                let t = i as f64 / f64::from(SAMPLE_RATE);
                ((t * 440.0 * std::f64::consts::TAU).sin() * 16_000.0) as i16
            })
            .collect();
        let encoded = encode_voice_message(&samples).expect("encode voice message");
        assert!((encoded.duration_secs - 0.5).abs() < 0.001);
        assert!(encoded.ogg.starts_with(b"OggS"));

        let decoded_wave = base64::engine::general_purpose::STANDARD
            .decode(&encoded.waveform_base64)
            .expect("valid base64 waveform");
        assert!(!decoded_wave.is_empty() && decoded_wave.len() <= MAX_WAVEFORM_SAMPLES);
        assert!(decoded_wave.iter().any(|&v| v > 128));

        // Walk all OggS pages and verify structure, BOS/EOS flags, and CRC32.
        let mut cursor = 0usize;
        let mut pages = 0usize;
        while cursor < encoded.ogg.len() {
            assert_eq!(&encoded.ogg[cursor..cursor + 4], b"OggS");
            let header_type = encoded.ogg[cursor + 5];
            let seg_count = usize::from(encoded.ogg[cursor + 26]);
            let body_len: usize = encoded.ogg[cursor + 27..cursor + 27 + seg_count]
                .iter()
                .map(|&b| usize::from(b))
                .sum();
            let page_len = 27 + seg_count + body_len;
            let mut page = encoded.ogg[cursor..cursor + page_len].to_vec();
            let stored_crc = u32::from_le_bytes(page[22..26].try_into().unwrap());
            page[22..26].fill(0);
            assert_eq!(stored_crc, ogg_crc32(&page), "CRC mismatch on page {pages}");
            if pages == 0 {
                assert_eq!(header_type, 0x02);
                assert_eq!(&page[27 + seg_count..27 + seg_count + 8], b"OpusHead");
            } else if pages == 1 {
                assert_eq!(&page[27 + seg_count..27 + seg_count + 8], b"OpusTags");
            }
            if cursor + page_len == encoded.ogg.len() {
                assert_eq!(header_type & 0x04, 0x04, "last page must set EOS");
            }
            cursor += page_len;
            pages += 1;
        }
        assert!(pages >= 3);
    }

    #[test]
    fn write_ogg_page_splits_more_than_255_segments_without_truncation() {
        let large: Vec<u8> = (0..70_000usize).map(|i| (i % 251) as u8).collect();
        let mut out = Vec::new();
        let mut seq = 0u32;
        write_ogg_page(&mut out, 0x06, 12345, 7, &mut seq, &[large.as_slice()]);
        assert_eq!(seq, 2);

        let mut cursor = 0usize;
        let mut reconstructed = Vec::new();
        let mut pages = 0usize;
        while cursor < out.len() {
            assert_eq!(&out[cursor..cursor + 4], b"OggS");
            let flags = out[cursor + 5];
            let seg_count = usize::from(out[cursor + 26]);
            assert!(seg_count <= 255);
            let body_len: usize = out[cursor + 27..cursor + 27 + seg_count]
                .iter()
                .map(|&b| usize::from(b))
                .sum();
            let page_len = 27 + seg_count + body_len;
            let mut page = out[cursor..cursor + page_len].to_vec();
            let stored_crc = u32::from_le_bytes(page[22..26].try_into().unwrap());
            page[22..26].fill(0);
            assert_eq!(stored_crc, ogg_crc32(&page));
            if pages == 0 {
                assert_eq!(flags, 0x02);
            } else {
                assert_eq!(flags, 0x05, "continued + EOS on second page");
            }
            reconstructed.extend_from_slice(&out[cursor + 27 + seg_count..cursor + page_len]);
            cursor += page_len;
            pages += 1;
        }
        assert_eq!(pages, 2);
        assert_eq!(reconstructed, large);
    }
}

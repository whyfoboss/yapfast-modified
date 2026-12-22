//! RTP for Go Live video: packetizing and reassembling VP8 (RFC 7741),
//! H264 (RFC 6184), H265 (RFC 7798) and AV1 (AOM's RTP payload format)
//! frames, Discord's "rtpsize" transport encryption, and the
//! RTCP that goes with them.

use aes_gcm::{Aes256Gcm, KeyInit, aead::AeadInPlace};
use anyhow::{Result, anyhow, bail};
use chacha20poly1305::XChaCha20Poly1305;

/// The payload types Yapfast offers Discord, as Discord's clients number them.
pub const OPUS: u8 = 120;
pub const H264: u8 = 101;
pub const H264_RTX: u8 = 102;
pub const VP8: u8 = 105;
pub const VP8_RTX: u8 = 106;
pub const H265: u8 = 103;
pub const H265_RTX: u8 = 104;
pub const AV1: u8 = 107;
pub const AV1_RTX: u8 = 108;

/// The video codecs Yapfast sends or receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Codec {
    Vp8,
    H264,
    H265,
    Av1,
}

impl Codec {
    pub fn from_payload_type(payload_type: u8) -> Option<Self> {
        match payload_type {
            VP8 => Some(Self::Vp8),
            H264 => Some(Self::H264),
            H265 => Some(Self::H265),
            AV1 => Some(Self::Av1),
            _ => None,
        }
    }

    /// As Discord names it in session descriptions.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "VP8" => Some(Self::Vp8),
            "H264" => Some(Self::H264),
            "H265" => Some(Self::H265),
            "AV1" => Some(Self::Av1),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Vp8 => "VP8",
            Self::H264 => "H264",
            Self::H265 => "H265",
            Self::Av1 => "AV1",
        }
    }

    /// The payload types of the codec and of its retransmissions.
    pub fn payload_types(self) -> (u8, u8) {
        match self {
            Self::Vp8 => (VP8, VP8_RTX),
            Self::H264 => (H264, H264_RTX),
            Self::H265 => (H265, H265_RTX),
            Self::Av1 => (AV1, AV1_RTX),
        }
    }
}

/// Frame bytes per packet, leaving room for headers, the tag and the nonce
/// within a typical path MTU.
const CHUNK: usize = 1100;
/// RTP's fixed header.
const HEADER: usize = 12;
/// The stream id op 12 declares a stream under. Each video packet names it
/// in an extension, which is how Discord ties the packet to the stream.
pub const STREAM_RID: &str = "100";
/// One-byte extension ids in the numbering a Discord client sends with,
/// which isn't the numbering in Discord's WebRTC SDP: there id 5 is playout
/// delay, here it's the transport-wide sequence number, and a packet with a
/// malformed one is dropped. Discord's own clients also send a playout
/// delay of 0/0 as id 6; from Yapfast, Discord's iOS app shows that stream
/// black, so Yapfast leaves it out.
const TRANSPORT_SEQUENCE: u8 = 5;
const CONTENT_TYPE: u8 = 7;
const RID: u8 = 11;
/// The stream id on a retransmission, in place of [`RID`].
const REPAIRED_RID: u8 = 12;
/// The extension block's size: its preamble, then three words of elements.
const EXTENSIONS: usize = 4 + 12;

/// An RTP packet carrying one Opus frame from `ssrc`, with `timestamp` in
/// 48 kHz samples and no extensions, as a call's audio goes. The marker
/// starts a burst of sound.
pub fn opus_packet(ssrc: u32, sequence: u16, timestamp: u32, marker: bool, opus: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(HEADER + opus.len() + 20);
    packet.extend_from_slice(&[0x80, u8::from(marker) << 7 | OPUS]);
    packet.extend_from_slice(&sequence.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet.extend_from_slice(opus);
    packet
}

/// Cuts encoded frames into RTP packets for one SSRC.
pub struct Packetizer {
    ssrc: u32,
    codec: Codec,
    sequence: u16,
    /// Retransmissions' own numbering, on the RTX SSRC.
    rtx_sequence: u16,
    /// Counts every packet sent, for Discord's congestion control.
    transport: u16,
    picture: u16,
}

impl Packetizer {
    pub fn new(ssrc: u32, codec: Codec) -> Self {
        Self {
            ssrc,
            codec,
            sequence: rand::random(),
            rtx_sequence: rand::random(),
            transport: 1,
            picture: rand::random::<u16>() & 0x7fff,
        }
    }

    /// Packetizes frames in `codec` from the next one, keeping the numbering.
    pub fn set_codec(&mut self, codec: Codec) {
        self.codec = codec;
    }

    /// The packets carrying `frame`, unencrypted, with `timestamp` in the
    /// 90 kHz clock. The last one has the marker bit. AV1 marks a keyframe
    /// in its first packet; the other codecs' payloads show it themselves.
    pub fn packets(&mut self, frame: &[u8], timestamp: u32, keyframe: bool) -> Vec<Vec<u8>> {
        let payloads = match self.codec {
            Codec::Vp8 => self.vp8_payloads(frame),
            Codec::H264 => h264_payloads(frame),
            Codec::H265 => h265_payloads(frame),
            Codec::Av1 => av1_payloads(frame, keyframe),
        };
        let count = payloads.len();
        let payload_type = self.codec.payload_types().0;
        payloads
            .into_iter()
            .enumerate()
            .map(|(index, payload)| {
                let packet = self.header(
                    payload_type,
                    index + 1 == count,
                    self.sequence,
                    timestamp,
                    self.ssrc,
                    RID,
                    &payload,
                );
                self.sequence = self.sequence.wrapping_add(1);
                packet
            })
            .collect()
    }

    /// A packet sent before, again: on `rtx_ssrc` with the RTX payload type
    /// and numbering, the original sequence number before its payload
    /// (RFC 4588), and the repaired stream id. None for a packet that isn't
    /// this packetizer's video.
    pub fn retransmit(&mut self, original: &[u8], rtx_ssrc: u32) -> Option<Vec<u8>> {
        let sent = parse(original)?;
        // In the codec the packet went out in, which may not be today's.
        let codec = Codec::from_payload_type(sent.payload_type)?;
        let rtx_payload_type = codec.payload_types().1;
        if sent.ssrc != self.ssrc {
            return None;
        }
        let payload = [&sent.sequence.to_be_bytes()[..], sent.payload].concat();
        let packet = self.header(
            rtx_payload_type,
            sent.marker,
            self.rtx_sequence,
            sent.timestamp,
            rtx_ssrc,
            REPAIRED_RID,
            &payload,
        );
        self.rtx_sequence = self.rtx_sequence.wrapping_add(1);
        Some(packet)
    }

    /// An RTP packet with the extensions a Discord client sends, naming
    /// the stream with `rid`, and the next transport sequence number.
    #[allow(clippy::too_many_arguments)]
    fn header(
        &mut self,
        payload_type: u8,
        marker: bool,
        sequence: u16,
        timestamp: u32,
        ssrc: u32,
        rid: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut packet = Vec::with_capacity(HEADER + EXTENSIONS + payload.len() + 20);
        // Version 2 with the extension bit.
        packet.extend_from_slice(&[0x90, u8::from(marker) << 7 | payload_type]);
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&ssrc.to_be_bytes());
        packet.extend_from_slice(&[0xbe, 0xde, 0, ((EXTENSIONS - 4) / 4) as u8]);
        let mut extension = |id: u8, value: &[u8]| {
            packet.push(id << 4 | (value.len() - 1) as u8);
            packet.extend_from_slice(value);
        };
        extension(TRANSPORT_SEQUENCE, &self.transport.to_be_bytes());
        // Screen content.
        extension(CONTENT_TYPE, &[1]);
        extension(rid, STREAM_RID.as_bytes());
        packet.resize(HEADER + EXTENSIONS, 0);
        packet.extend_from_slice(payload);
        self.transport = self.transport.wrapping_add(1);
        packet
    }

    /// VP8 payloads: each chunk after the extended payload descriptor with
    /// a 15-bit picture id; S marks the start of the frame's first partition.
    fn vp8_payloads(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        let payloads = frame
            .chunks(CHUNK)
            .enumerate()
            .map(|(index, chunk)| {
                let start = if index == 0 { 0x10 } else { 0 };
                let mut payload = vec![0x80 | start, 0x80];
                payload.extend_from_slice(&(0x8000 | self.picture).to_be_bytes());
                payload.extend_from_slice(chunk);
                payload
            })
            .collect();
        self.picture = (self.picture + 1) & 0x7fff;
        payloads
    }
}

/// H264 payloads in packetization mode 1: a NAL unit that fits goes whole,
/// a bigger one in fragmentation units (FU-A).
fn h264_payloads(frame: &[u8]) -> Vec<Vec<u8>> {
    let mut payloads = vec![];
    for unit in nal_units(frame) {
        let Some((&header, body)) = unit.split_first() else {
            continue;
        };
        if unit.len() <= CHUNK {
            payloads.push(unit.to_vec());
            continue;
        }
        let chunks: Vec<&[u8]> = body.chunks(CHUNK - 2).collect();
        let last = chunks.len() - 1;
        for (index, chunk) in chunks.into_iter().enumerate() {
            // The indicator keeps the unit's F and NRI bits; the FU header
            // its type, with start and end flags.
            let mut fragment = header & 0x1f;
            if index == 0 {
                fragment |= 0x80;
            }
            if index == last {
                fragment |= 0x40;
            }
            let mut payload = vec![(header & 0xe0) | 28, fragment];
            payload.extend_from_slice(chunk);
            payloads.push(payload);
        }
    }
    payloads
}

/// RFC 7798's payloads for an H265 access unit: each NAL unit whole when it
/// fits, and a larger one as fragmentation units (type 49), whose payload
/// header keeps the unit's F bit, layer and temporal id, and whose FU header
/// carries its type with start and end flags.
fn h265_payloads(frame: &[u8]) -> Vec<Vec<u8>> {
    let mut payloads = vec![];
    for unit in nal_units(frame) {
        if unit.len() <= CHUNK {
            payloads.push(unit.to_vec());
            continue;
        }
        let ([first, second], body) = (unit.first_chunk().copied().unwrap_or_default(), &unit[2..]);
        let kind = (first >> 1) & 0x3f;
        let chunks: Vec<&[u8]> = body.chunks(CHUNK - 3).collect();
        let last = chunks.len() - 1;
        for (index, chunk) in chunks.into_iter().enumerate() {
            let mut fragment = kind;
            if index == 0 {
                fragment |= 0x80;
            }
            if index == last {
                fragment |= 0x40;
            }
            let mut payload = vec![(first & 0x81) | (49 << 1), second, fragment];
            payload.extend_from_slice(chunk);
            payloads.push(payload);
        }
    }
    payloads
}

/// AV1 OBU types the packetizer and DAVE handle apart.
const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;
const OBU_TILE_LIST: u8 = 8;
const OBU_PADDING: u8 = 15;
/// An OBU header's extension and size flags.
const OBU_EXTENSION: u8 = 0x04;
const OBU_HAS_SIZE: u8 = 0x02;

/// The OBUs of an AV1 temporal unit, each as an OBU element: its header
/// (and extension) without the size flag, then its payload. As libwebrtc's
/// packetizer reads them: an OBU without a size runs to the end of the
/// frame, as DAVE leaves the last one with its trailer after it; temporal
/// delimiters, tile lists and padding are dropped. None when an OBU runs
/// past the frame, or sets a bit its header keeps clear.
pub fn obu_elements(frame: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut elements = vec![];
    let mut rest = frame;
    while let Some(&header) = rest.first() {
        // The forbidden bit and the reserved one.
        if header & 0x81 != 0 {
            return None;
        }
        let header_size = if header & OBU_EXTENSION != 0 { 2 } else { 1 };
        let headers = rest.get(..header_size)?;
        // The extension's reserved bits, after the temporal and spatial ids.
        if headers
            .get(1)
            .is_some_and(|extension| extension & 0x07 != 0)
        {
            return None;
        }
        rest = &rest[header_size..];
        let payload_size = if header & OBU_HAS_SIZE != 0 {
            let (size, used) = read_leb128(rest)?;
            rest = &rest[used..];
            size
        } else {
            rest.len()
        };
        let payload = rest.get(..payload_size)?;
        rest = &rest[payload_size..];
        if matches!(
            (header >> 3) & 0x0f,
            OBU_TEMPORAL_DELIMITER | OBU_TILE_LIST | OBU_PADDING
        ) {
            continue;
        }
        let mut element = Vec::with_capacity(header_size + payload.len());
        element.push(header & !OBU_HAS_SIZE);
        element.extend_from_slice(&headers[1..]);
        element.extend_from_slice(payload);
        elements.push(element);
    }
    Some(elements)
}

/// Zero-allocation check for whether an AV1 temporal unit contains an
/// `OBU_SEQUENCE_HEADER` (type 1), even when the RTP `N` flag was not set.
pub fn av1_has_sequence_header(mut rest: &[u8]) -> bool {
    while let Some(&header) = rest.first() {
        if header & 0x81 != 0 {
            return false;
        }
        let header_size = if header & OBU_EXTENSION != 0 { 2 } else { 1 };
        let Some(headers) = rest.get(..header_size) else {
            return false;
        };
        if headers
            .get(1)
            .is_some_and(|extension| extension & 0x07 != 0)
        {
            return false;
        }
        rest = &rest[header_size..];
        let payload_size = if header & OBU_HAS_SIZE != 0 {
            let Some((size, used)) = read_leb128(rest) else {
                return false;
            };
            rest = &rest[used..];
            size
        } else {
            rest.len()
        };
        if rest.len() < payload_size {
            return false;
        }
        if (header >> 3) & 0x0f == OBU_SEQUENCE_HEADER {
            return true;
        }
        rest = &rest[payload_size..];
    }
    false
}

/// A recovery keyframe in a live AV1 sequence, after DAVE decryption.
/// Accepts shown or hidden `KEY_FRAME`s (including K-SVC base layers and
/// delayed random-access frames), `reduced_still_picture_header` frames, and
/// shown `INTRA_ONLY_FRAME`s emitted by encoders on PLI recovery.
pub(crate) fn av1_recovery_keyframe(mut unit: &[u8]) -> bool {
    let mut reduced_still_picture = false;
    while let Some(&header) = unit.first() {
        let header_size = if header & OBU_EXTENSION != 0 { 2 } else { 1 };
        let Some(mut payload) = unit.get(header_size..) else {
            return false;
        };
        let size = if header & OBU_HAS_SIZE != 0 {
            let Some((size, used)) = read_leb128(payload) else {
                return false;
            };
            payload = &payload[used..];
            size
        } else {
            payload.len()
        };
        let Some((obu, rest)) = payload.split_at_checked(size) else {
            return false;
        };
        match (header >> 3) & 0x0f {
            OBU_SEQUENCE_HEADER => {
                reduced_still_picture = obu.first().is_some_and(|&byte| byte & 0x08 != 0);
            }
            3 | 6 => {
                if reduced_still_picture {
                    return true;
                }
                let Some(&byte) = obu.first() else {
                    return false;
                };
                if byte & 0xe0 == 0x00 || byte & 0xf0 == 0x50 {
                    return true;
                }
                if byte & 0x80 == 0 {
                    return false;
                }
            }
            _ => {}
        }
        unit = rest;
    }
    false
}

/// AV1 payloads as AOM's RTP payload format lays them out: an aggregation
/// header, then OBU elements, each after its LEB128 length but for the last
/// when the packet holds three or fewer (W). An element too large for a
/// packet carries on in the next: Y marks the packet it continues from, Z
/// the one it continues in. N marks a keyframe's first packet when it
/// starts with the sequence header, as libwebrtc's packetizer marks it, and
/// receivers take a frame starting so for a keyframe. OBUs of different
/// temporal or spatial layers never share a packet. A malformed frame gives
/// no packets.
fn av1_payloads(frame: &[u8], keyframe: bool) -> Vec<Vec<u8>> {
    let elements = (frame.len() <= MAX_FRAME)
        .then(|| obu_elements(frame))
        .flatten();
    let Some(elements) = elements else {
        tracing::warn!(size = frame.len(), "a malformed AV1 frame");
        return vec![];
    };
    // Each packet's pieces of elements, whether its first piece continues
    // the last packet's and its last carries on in the next.
    let mut packets: Vec<(Vec<&[u8]>, bool, bool)> = vec![];
    let mut pieces: Vec<&[u8]> = vec![];
    let (mut used, mut continues) = (1, false);
    // The temporal and spatial ids of the packet's OBUs that give them.
    let mut packet_layer = None;
    for element in &elements {
        let layer = (element[0] & OBU_EXTENSION != 0).then(|| element[1] & 0xf8);
        if layer.is_some() && packet_layer.is_some() && layer != packet_layer {
            packets.push((std::mem::take(&mut pieces), continues, false));
            (used, continues, packet_layer) = (1, false, None);
        }
        packet_layer = packet_layer.or(layer);
        let mut rest = element.as_slice();
        loop {
            // Room for a piece after a length of up to two bytes, which
            // covers anything up to CHUNK.
            if CHUNK.saturating_sub(used) < 3 {
                packets.push((std::mem::take(&mut pieces), continues, false));
                (used, continues, packet_layer) = (1, false, layer);
            }
            let take = rest.len().min(CHUNK - used - 2);
            pieces.push(&rest[..take]);
            used += leb128_size(take) + take;
            rest = &rest[take..];
            if rest.is_empty() {
                break;
            }
            packets.push((std::mem::take(&mut pieces), continues, true));
            (used, continues, packet_layer) = (1, true, layer);
        }
    }
    if !pieces.is_empty() {
        packets.push((pieces, continues, false));
    }
    let starts_sequence = keyframe
        && elements
            .first()
            .is_some_and(|element| (element[0] >> 3) & 0x0f == OBU_SEQUENCE_HEADER);
    packets
        .into_iter()
        .enumerate()
        .map(|(index, (pieces, continues, carries_on))| {
            let count = if pieces.len() <= 3 { pieces.len() } else { 0 };
            let mut header = (count as u8) << 4;
            if continues {
                header |= 0x80;
            }
            if carries_on {
                header |= 0x40;
            }
            if index == 0 && starts_sequence {
                header |= 0x08;
            }
            let mut payload = vec![header];
            for (at, piece) in pieces.iter().enumerate() {
                if count == 0 || at + 1 < count {
                    write_leb128(piece.len(), &mut payload);
                }
                payload.extend_from_slice(piece);
            }
            payload
        })
        .collect()
}

/// An unsigned LEB128 number and the bytes it took: at most eight, as AV1
/// allows.
fn read_leb128(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0u64;
    for (index, &byte) in bytes.iter().enumerate().take(8) {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((usize::try_from(value).ok()?, index + 1));
        }
    }
    None
}

fn write_leb128(mut value: usize, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn leb128_size(value: usize) -> usize {
    (usize::BITS - value.max(1).leading_zeros()).div_ceil(7) as usize
}

/// The NAL units of an Annex B access unit, without their start codes. As
/// libwebrtc finds them: a start code is 0 0 1, with at most one more zero
/// before it, so bytes of a unit that happen to be zero stay in it.
pub fn nal_units(frame: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut at = 0;
    while at + 3 <= frame.len() {
        if frame[at..at + 3] == [0, 0, 1] {
            let code = if at > 0 && frame[at - 1] == 0 {
                at - 1
            } else {
                at
            };
            starts.push((code, at + 3));
            at += 3;
        } else {
            at += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(index, &(_, start))| {
            let end = starts.get(index + 1).map_or(frame.len(), |&(code, _)| code);
            &frame[start..end.max(start)]
        })
        .filter(|unit| !unit.is_empty())
        .collect()
}

/// A decrypted RTP packet.
#[derive(Debug)]
pub struct Packet<'a> {
    pub payload_type: u8,
    pub marker: bool,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

/// Reads the 16-bit transport-wide sequence number (one-byte extension `0xBE 0xDE`,
/// ID [`TRANSPORT_SEQUENCE`] = 5, length 2) from a decrypted RTP packet.
/// Returns `None` for packets without extensions or without a valid ID 5 entry.
pub fn transport_sequence(packet: &[u8]) -> Option<u16> {
    let first = *packet.first()?;
    if first >> 6 != 2 || first & 0x10 == 0 || packet.len() < HEADER {
        return None;
    }
    let ext_start = HEADER + usize::from(first & 0x0f) * 4;
    let preamble = packet.get(ext_start..ext_start + 4)?;
    if preamble[0] != 0xbe || preamble[1] != 0xde {
        return None;
    }
    let words = u16::from_be_bytes([preamble[2], preamble[3]]);
    let mut body = packet.get(ext_start + 4..ext_start + 4 + usize::from(words) * 4)?;
    while let Some(&header) = body.first() {
        if header == 0 {
            body = &body[1..];
            continue;
        }
        let id = header >> 4;
        if id == 15 {
            break;
        }
        let len = usize::from(header & 0x0f) + 1;
        let data = body.get(1..1 + len)?;
        if id == TRANSPORT_SEQUENCE && len == 2 {
            return Some(u16::from_be_bytes([data[0], data[1]]));
        }
        body = &body[1 + len..];
    }
    None
}

/// Reads a decrypted RTP packet, skipping CSRCs, extensions and padding.
pub fn parse(packet: &[u8]) -> Option<Packet<'_>> {
    let first = *packet.first()?;
    if first >> 6 != 2 || packet.len() < HEADER {
        return None;
    }
    let mut start = HEADER + usize::from(first & 0x0f) * 4;
    if first & 0x10 != 0 {
        let words = u16::from_be_bytes([*packet.get(start + 2)?, *packet.get(start + 3)?]);
        start += 4 + usize::from(words) * 4;
    }
    let padding = if first & 0x20 != 0 {
        usize::from(*packet.last()?)
    } else {
        0
    };
    let end = packet.len().checked_sub(padding)?;
    Some(Packet {
        payload_type: packet[1] & 0x7f,
        marker: packet[1] & 0x80 != 0,
        sequence: u16::from_be_bytes([packet[2], packet[3]]),
        timestamp: u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
        ssrc: u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]),
        payload: packet.get(start..end)?,
    })
}

/// A whole received frame, as the sender encoded it.
#[derive(Debug, PartialEq, Eq)]
pub struct Assembled {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub timestamp: u32,
}

/// The largest frame put together, far above a 4K keyframe.
const MAX_FRAME: usize = 8 << 20;

/// Puts one SSRC's packets back together into frames. Damaged frames are
/// dropped. Live playback can offer subsequent intact frames to its decoder.
pub struct Assembler {
    codec: Codec,
    frame: Vec<u8>,
    timestamp: Option<u32>,
    expected: Option<u16>,
    damaged: bool,
    awaiting_key_after_prefix: bool,
    keyframe: bool,
    waiting: bool,
    /// AV1: the frame's latest OBU element, written once the next begins
    /// or the frame ends, and whether it carries on in the next packet.
    obu: Vec<u8>,
    obu_open: bool,
    /// H264/H265: whether an RFC 6184 FU-A (type 28) or RFC 7798 FU (type 49)
    /// started with S=1 and has not yet seen E=1.
    fu_open: bool,
}

/// What a packet completed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pushed {
    pub frame: Option<Assembled>,
    /// A frame was lost, or none came yet to decode from, so the sender
    /// should send a keyframe.
    pub lost: bool,
}

impl Assembler {
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            frame: vec![],
            timestamp: None,
            expected: None,
            damaged: false,
            awaiting_key_after_prefix: false,
            keyframe: false,
            waiting: true,
            obu: vec![],
            obu_open: false,
            fu_open: false,
        }
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn is_waiting(&self) -> bool {
        self.waiting
    }

    /// Drops frames until the next keyframe, as after one the decoder never
    /// got.
    pub fn wait_for_keyframe(&mut self) {
        self.waiting = true;
    }

    /// Marks the assembler synced once a post-decryption recovery keyframe has
    /// been verified (used for AV1, where keyframe type is encrypted inside the
    /// frame header).
    pub(crate) fn confirm_keyframe(&mut self) {
        self.waiting = false;
    }

    /// Discards any partially assembled frame and waits for a fresh keyframe.
    pub fn reset(&mut self) {
        self.frame.clear();
        self.timestamp = None;
        self.expected = None;
        self.damaged = false;
        self.awaiting_key_after_prefix = false;
        self.keyframe = false;
        self.waiting = true;
        self.obu.clear();
        self.obu_open = false;
        self.fu_open = false;
    }

    pub fn push(&mut self, packet: &Packet) -> Pushed {
        self.push_packet(packet, false, false)
    }

    pub(crate) fn push_for_decryption(
        &mut self,
        packet: &Packet,
        continue_playback: bool,
    ) -> Pushed {
        self.push_packet(packet, self.codec == Codec::Av1, continue_playback)
    }

    fn push_packet(
        &mut self,
        packet: &Packet,
        keyframe_after_decryption: bool,
        continue_playback: bool,
    ) -> Pushed {
        let gap = self
            .expected
            .is_some_and(|expected| expected != packet.sequence);
        if packet.payload.is_empty() {
            // Padding, sent to probe the path: no part of a frame, but a gap
            // before it still counts against the next packet.
            if !gap {
                self.expected = Some(packet.sequence.wrapping_add(1));
            }
            self.waiting |= gap && !continue_playback;
            return Pushed {
                frame: None,
                lost: gap,
            };
        }
        self.expected = Some(packet.sequence.wrapping_add(1));
        let mut lost = gap;
        if self.timestamp != Some(packet.timestamp) {
            // The last frame never saw its marker.
            lost |= self.timestamp.is_some();
            self.waiting |= lost && !continue_playback;
            self.frame.clear();
            self.obu.clear();
            self.obu_open = false;
            self.fu_open = false;
            self.timestamp = Some(packet.timestamp);
            // A preceding gap only damaged older frames when this packet
            // cleanly starts a recovery/keyframe boundary, or (during live
            // playback) the intact first slice of a new picture.
            let starts_sequence = starts_clean_keyframe(self.codec, packet.payload);
            let starts_live = (continue_playback || keyframe_after_decryption)
                && starts_clean_live_picture(self.codec, packet.payload);
            self.awaiting_key_after_prefix =
                gap && !starts_sequence && is_prefix_only_access_unit(self.codec, packet.payload);
            self.damaged = gap && !starts_sequence && !starts_live;
            self.keyframe = false;
        } else if gap {
            self.damaged = true;
            self.awaiting_key_after_prefix = false;
        } else if self.awaiting_key_after_prefix {
            if starts_clean_keyframe(self.codec, packet.payload)
                || ((continue_playback || keyframe_after_decryption)
                    && starts_clean_live_picture(self.codec, packet.payload))
            {
                self.damaged = false;
                self.awaiting_key_after_prefix = false;
            } else if !is_prefix_only_access_unit(self.codec, packet.payload) {
                self.awaiting_key_after_prefix = false;
            }
        }
        let first = self.frame.is_empty();
        match self.codec {
            Codec::Vp8 => self.vp8(packet.payload, first),
            Codec::H264 => self.h264(packet.payload),
            Codec::H265 => self.h265(packet.payload),
            Codec::Av1 => self.av1(packet.payload),
        }
        // Packets that never end their frame would grow it without end, as
        // would AV1 packets whose element always carries on.
        if self.frame.len() + self.obu.len() > MAX_FRAME {
            self.frame = Vec::new();
            self.obu = Vec::new();
            self.damaged = true;
        }
        if !packet.marker {
            lost |= self.damaged;
            self.waiting |= lost && !continue_playback;
            return Pushed { frame: None, lost };
        }
        if self.codec == Codec::Av1 {
            // An element still carrying on when the frame ended.
            self.damaged |= std::mem::take(&mut self.obu_open);
            self.write_obu(false);
        } else if matches!(self.codec, Codec::H264 | Codec::H265) {
            // An FU still open when the access unit ended means its end fragment was lost.
            self.damaged |= std::mem::take(&mut self.fu_open);
        }
        let data = std::mem::take(&mut self.frame);
        self.timestamp = None;
        if self.damaged || data.is_empty() {
            self.waiting |= !continue_playback;
            return Pushed {
                frame: None,
                lost: true,
            };
        }
        if self.waiting && !self.keyframe && !keyframe_after_decryption {
            return Pushed {
                frame: None,
                lost: true,
            };
        }
        if !keyframe_after_decryption || self.keyframe {
            self.waiting = false;
        }
        Pushed {
            frame: Some(Assembled {
                data,
                keyframe: self.keyframe,
                timestamp: packet.timestamp,
            }),
            lost,
        }
    }

    fn vp8(&mut self, payload: &[u8], first: bool) {
        let Some(&descriptor) = payload.first() else {
            self.damaged = true;
            return;
        };
        let mut at = 1;
        if descriptor & 0x80 != 0 {
            let Some(&extended) = payload.get(1) else {
                self.damaged = true;
                return;
            };
            at = 2;
            if extended & 0x80 != 0 {
                at += if payload.get(2).is_some_and(|byte| byte & 0x80 != 0) {
                    2
                } else {
                    1
                };
            }
            if extended & 0x40 != 0 {
                at += 1;
            }
            if extended & 0x30 != 0 {
                at += 1;
            }
        }
        let start = descriptor & 0x10 != 0 && descriptor & 0x07 == 0;
        if first != start {
            self.damaged = true;
        }
        let Some(data) = payload.get(at..) else {
            self.damaged = true;
            return;
        };
        if first {
            // A keyframe's frame tag has bit 0 clear.
            self.keyframe = data.first().is_some_and(|tag| tag & 1 == 0);
        }
        self.frame.extend_from_slice(data);
    }

    /// AV1's OBU elements, written as OBUs that give their size but for
    /// the last, as DAVE left it: its decryptor reads the frame as the
    /// sender sealed it. N marks a new sequence, but a recovery keyframe can
    /// reuse the current sequence and is identified after decryption.
    fn av1(&mut self, payload: &[u8]) {
        let Some((&header, mut rest)) = payload.split_first() else {
            self.damaged = true;
            return;
        };
        let (continues, carries_on) = (header & 0x80 != 0, header & 0x40 != 0);
        let count = usize::from((header >> 4) & 0x03);
        self.keyframe |= header & 0x08 != 0;
        if continues != self.obu_open {
            // A continuation without its start, or a start while the last
            // element waits for its end.
            self.damaged = true;
            self.obu.clear();
            if continues {
                return;
            }
        }
        let mut index = 0;
        while !rest.is_empty() {
            index += 1;
            let size = if index == count {
                rest.len()
            } else {
                let Some((size, used)) = read_leb128(rest) else {
                    self.damaged = true;
                    return;
                };
                rest = &rest[used..];
                size
            };
            let Some(element) = rest.get(..size) else {
                self.damaged = true;
                return;
            };
            rest = &rest[size..];
            if !(index == 1 && continues) {
                self.write_obu(true);
            }
            self.obu.extend_from_slice(element);
        }
        self.obu_open = carries_on;
    }

    /// Writes the OBU element held as an OBU, with its size or without.
    fn write_obu(&mut self, sized: bool) {
        let Some(&header) = self.obu.first() else {
            return;
        };
        let header_size = if header & OBU_EXTENSION != 0 { 2 } else { 1 };
        let Some(extension) = self.obu.get(1..header_size) else {
            self.damaged = true;
            self.obu.clear();
            return;
        };
        if sized {
            self.frame.push(header | OBU_HAS_SIZE);
            self.frame.extend_from_slice(extension);
            write_leb128(self.obu.len() - header_size, &mut self.frame);
        } else {
            self.frame.push(header & !OBU_HAS_SIZE);
            self.frame.extend_from_slice(extension);
        }
        self.frame.extend_from_slice(&self.obu[header_size..]);
        self.obu.clear();
    }

    /// Writes NAL units in Annex B form with four-byte start codes, the form
    /// DAVE expects.
    /// RFC 7798: whole units, aggregation packets (48) and fragmentation
    /// units (49). Random access units (types 16 to 21) make a keyframe.
    fn h265(&mut self, payload: &[u8]) {
        let [first, second] = match payload.first_chunk() {
            Some(header) => *header,
            None => {
                self.damaged = true;
                return;
            }
        };
        let random_access = |kind: u8| (16..=21).contains(&kind);
        let unit = |frame: &mut Vec<u8>, keyframe: &mut bool, nal: &[u8]| {
            *keyframe |= nal
                .first()
                .is_some_and(|header| random_access((header >> 1) & 0x3f));
            frame.extend_from_slice(&[0, 0, 0, 1]);
            frame.extend_from_slice(nal);
        };
        match (first >> 1) & 0x3f {
            0..=47 => {
                if std::mem::take(&mut self.fu_open) {
                    self.damaged = true;
                }
                unit(&mut self.frame, &mut self.keyframe, payload);
            }
            48 => {
                if std::mem::take(&mut self.fu_open) {
                    self.damaged = true;
                }
                let mut rest = &payload[2..];
                while rest.len() >= 2 {
                    let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                    if size == 0 {
                        self.damaged = true;
                        return;
                    }
                    let Some(nal) = rest.get(2..2 + size) else {
                        self.damaged = true;
                        return;
                    };
                    unit(&mut self.frame, &mut self.keyframe, nal);
                    rest = &rest[2 + size..];
                }
            }
            49 => {
                let Some(&fragment) = payload.get(2) else {
                    self.damaged = true;
                    self.fu_open = false;
                    return;
                };
                let start = fragment & 0x80 != 0;
                let end = fragment & 0x40 != 0;
                if start {
                    if self.fu_open {
                        // Previous FU never ended with E=1.
                        self.damaged = true;
                    }
                    let kind = fragment & 0x3f;
                    self.keyframe |= random_access(kind);
                    let header = (first & 0x81) | (kind << 1);
                    self.frame.extend_from_slice(&[0, 0, 0, 1, header, second]);
                    self.frame.extend_from_slice(&payload[3..]);
                    self.fu_open = !end;
                } else if !self.fu_open {
                    // Continuation fragment without an active FU start (even if
                    // prefix AUD/VPS/SPS/PPS NALs already populated `self.frame`).
                    self.damaged = true;
                } else {
                    self.frame.extend_from_slice(&payload[3..]);
                    if end {
                        self.fu_open = false;
                    }
                }
            }
            _ => {}
        }
    }

    fn h264(&mut self, payload: &[u8]) {
        let Some(&indicator) = payload.first() else {
            self.damaged = true;
            return;
        };
        let unit = |frame: &mut Vec<u8>, keyframe: &mut bool, nal: &[u8]| {
            *keyframe |= nal.first().is_some_and(|header| header & 0x1f == 5);
            frame.extend_from_slice(&[0, 0, 0, 1]);
            frame.extend_from_slice(nal);
        };
        match indicator & 0x1f {
            1..=23 => {
                if std::mem::take(&mut self.fu_open) {
                    self.damaged = true;
                }
                unit(&mut self.frame, &mut self.keyframe, payload);
            }
            // STAP-A: sizes and units after the indicator.
            24 => {
                if std::mem::take(&mut self.fu_open) {
                    self.damaged = true;
                }
                let mut rest = &payload[1..];
                while rest.len() >= 2 {
                    let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                    if size == 0 {
                        self.damaged = true;
                        return;
                    }
                    let Some(nal) = rest.get(2..2 + size) else {
                        self.damaged = true;
                        return;
                    };
                    unit(&mut self.frame, &mut self.keyframe, nal);
                    rest = &rest[2 + size..];
                }
            }
            // FU-A: one unit across packets, its header rebuilt from the
            // indicator and the fragment header.
            28 => {
                let Some(&header) = payload.get(1) else {
                    self.damaged = true;
                    self.fu_open = false;
                    return;
                };
                let start = header & 0x80 != 0;
                let end = header & 0x40 != 0;
                let data = &payload[2..];
                if start {
                    if self.fu_open {
                        // Previous FU-A never ended with E=1.
                        self.damaged = true;
                    }
                    let nal_header = (indicator & 0xe0) | (header & 0x1f);
                    self.keyframe |= header & 0x1f == 5;
                    self.frame.extend_from_slice(&[0, 0, 0, 1, nal_header]);
                    self.frame.extend_from_slice(data);
                    self.fu_open = !end;
                } else if !self.fu_open {
                    // Continuation fragment without an active FU-A start (even if
                    // prefix AUD/SPS/PPS NALs already populated `self.frame`).
                    self.damaged = true;
                } else {
                    self.frame.extend_from_slice(data);
                    if end {
                        self.fu_open = false;
                    }
                }
            }
            _ => {}
        }
    }
}

/// Whether an Annex B H264 access unit contains only non-reference coded slices
/// (`nal_ref_idc == 0`, NAL type 1) alongside any non-VCL metadata (AUD/SEI).
/// Dropping or failing to decode such a temporal-layer frame leaves the
/// reference picture buffer intact and must not flush or stall playback.
pub fn h264_non_ref_slice(frame: &[u8]) -> bool {
    let mut i = 0;
    let len = frame.len();
    let mut saw_vcl = false;
    let mut nal_start: Option<usize> = None;
    let check_nal = |nal: &[u8], saw_vcl: &mut bool| -> bool {
        let Some(&header) = nal.first() else {
            return true;
        };
        let nal_type = header & 0x1f;
        if (1..=5).contains(&nal_type) {
            *saw_vcl = true;
            // Only non-IDR coded slices with nal_ref_idc == 0 are droppable.
            nal_type == 1 && (header & 0x60) == 0
        } else {
            true
        }
    };
    while i < len {
        let sc = if i + 4 <= len && frame[i..i + 4] == [0, 0, 0, 1] {
            Some(4)
        } else if i + 3 <= len && frame[i..i + 3] == [0, 0, 1] {
            Some(3)
        } else {
            None
        };
        if let Some(sc_len) = sc {
            if let Some(start) = nal_start
                && !check_nal(&frame[start..i], &mut saw_vcl)
            {
                return false;
            }
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nal_start
        && !check_nal(&frame[start..len], &mut saw_vcl)
    {
        return false;
    }
    saw_vcl
}

fn h264_is_key_nal(nal_type: u8) -> bool {
    matches!(nal_type, 5 | 7 | 8)
}

fn h264_is_prefix_nal(nal_type: u8) -> bool {
    matches!(nal_type, 6 | 9)
}

fn h265_is_key_nal(nal_type: u8) -> bool {
    matches!(nal_type, 16..=21 | 32..=34)
}

fn h265_is_prefix_nal(nal_type: u8) -> bool {
    matches!(nal_type, 35 | 39 | 40)
}

/// Whether an Annex B H265 access unit contains only RASL leading pictures
/// (types 8/9), non-reference slices (types 0/2/4/6), or non-VCL metadata.
/// Dropping or failing to decode such a unit leaves the reference chain intact
/// and must not flush the decoder or freeze playback waiting for an IDR.
pub fn h265_non_ref_or_rasl(frame: &[u8]) -> bool {
    let mut i = 0;
    let len = frame.len();
    let mut saw_vcl = false;
    let mut nal_start: Option<usize> = None;
    let check_nal = |nal: &[u8], saw_vcl: &mut bool| -> bool {
        let Some(&header) = nal.first() else {
            return true;
        };
        let nal_type = (header >> 1) & 0x3f;
        if nal_type <= 31 {
            *saw_vcl = true;
            // TRAIL_N (0), TSA_N (2), STSA_N (4), RADL_N (6), RASL_N (8), RASL_R (9).
            matches!(nal_type, 0 | 2 | 4 | 6 | 8 | 9)
        } else {
            true
        }
    };
    while i < len {
        let sc = if i + 4 <= len && frame[i..i + 4] == [0, 0, 0, 1] {
            Some(4)
        } else if i + 3 <= len && frame[i..i + 3] == [0, 0, 1] {
            Some(3)
        } else {
            None
        };
        if let Some(sc_len) = sc {
            if let Some(start) = nal_start
                && !check_nal(&frame[start..i], &mut saw_vcl)
            {
                return false;
            }
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nal_start
        && !check_nal(&frame[start..len], &mut saw_vcl)
    {
        return false;
    }
    saw_vcl || nal_start.is_some()
}

/// Whether `payload` carries only non-VCL prefix NAL units (AUD / SEI) that
/// precede either a keyframe or a P-frame in an access unit.
fn is_prefix_only_access_unit(codec: Codec, payload: &[u8]) -> bool {
    match codec {
        Codec::H264 => {
            let Some(&indicator) = payload.first() else {
                return false;
            };
            match indicator & 0x1f {
                kind @ 1..=23 => h264_is_prefix_nal(kind),
                24 => {
                    let mut rest = &payload[1..];
                    let mut saw = false;
                    while rest.len() >= 2 {
                        let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                        let Some(nal) = rest.get(2..2 + size) else {
                            return false;
                        };
                        let Some(&header) = nal.first() else {
                            return false;
                        };
                        if !h264_is_prefix_nal(header & 0x1f) {
                            return false;
                        }
                        saw = true;
                        rest = &rest[2 + size..];
                    }
                    saw && rest.is_empty()
                }
                _ => false,
            }
        }
        Codec::H265 => {
            let Some(&[first, _]) = payload.first_chunk::<2>() else {
                return false;
            };
            match (first >> 1) & 0x3f {
                kind @ 0..=47 => h265_is_prefix_nal(kind),
                48 => {
                    let mut rest = &payload[2..];
                    let mut saw = false;
                    while rest.len() >= 2 {
                        let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                        let Some(nal) = rest.get(2..2 + size) else {
                            return false;
                        };
                        if nal.len() < 2 || !h265_is_prefix_nal((nal[0] >> 1) & 0x3f) {
                            return false;
                        }
                        saw = true;
                        rest = &rest[2 + size..];
                    }
                    saw && rest.is_empty()
                }
                _ => false,
            }
        }
        Codec::Av1 | Codec::Vp8 => false,
    }
}

/// Whether `payload` cleanly starts a new picture (first VCL slice of the
/// picture, or a keyframe/parameter set boundary), so a preceding gap after a
/// finished frame (e.g. lost padding probe or dropped non-ref frame) does not
/// needlessly discard this intact frame during live playback.
fn starts_clean_live_picture(codec: Codec, payload: &[u8]) -> bool {
    if starts_clean_keyframe(codec, payload) {
        return true;
    }
    match codec {
        Codec::H265 => {
            // Under DAVE E2EE only the 2-byte H265 VCL NAL header is unencrypted;
            // byte 2 (`first_slice_segment_in_pic_flag`) is AES-GCM ciphertext and
            // MUST be verified after decryption via `starts_at_first_slice`.
            let Some(&[first, _]) = payload.first_chunk::<2>() else {
                return false;
            };
            match (first >> 1) & 0x3f {
                0..=31 => payload.len() >= 3,
                48 => {
                    let mut rest = &payload[2..];
                    while rest.len() >= 2 {
                        let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                        let Some(nal) = rest.get(2..2 + size) else {
                            return false;
                        };
                        if nal.len() < 2 {
                            return false;
                        }
                        let kind = (nal[0] >> 1) & 0x3f;
                        if h265_is_key_nal(kind) {
                            return true;
                        }
                        if kind <= 31 {
                            return nal.len() >= 3;
                        }
                        if !h265_is_prefix_nal(kind) {
                            return false;
                        }
                        rest = &rest[2 + size..];
                    }
                    false
                }
                49 => {
                    let Some(&fu) = payload.get(2) else {
                        return false;
                    };
                    let start = fu & 0x80 != 0;
                    let kind = fu & 0x3f;
                    start && kind <= 31 && payload.len() >= 4
                }
                _ => false,
            }
        }
        Codec::H264 => {
            // Under DAVE E2EE only the 1-byte H264 NAL header is unencrypted;
            // byte 1 (`first_mb_in_slice`) is AES-GCM ciphertext and MUST be
            // verified after decryption via `starts_at_first_slice`.
            let Some(&indicator) = payload.first() else {
                return false;
            };
            match indicator & 0x1f {
                1..=5 => payload.len() >= 2,
                24 => {
                    let mut rest = &payload[1..];
                    while rest.len() >= 2 {
                        let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                        let Some(nal) = rest.get(2..2 + size) else {
                            return false;
                        };
                        let Some(&header) = nal.first() else {
                            return false;
                        };
                        let kind = header & 0x1f;
                        if h264_is_key_nal(kind) {
                            return true;
                        }
                        if (1..=5).contains(&kind) {
                            return nal.len() >= 2;
                        }
                        if !h264_is_prefix_nal(kind) {
                            return false;
                        }
                        rest = &rest[2 + size..];
                    }
                    false
                }
                28 => {
                    let Some(&fu) = payload.get(1) else {
                        return false;
                    };
                    let start = fu & 0x80 != 0;
                    let kind = fu & 0x1f;
                    start && (1..=5).contains(&kind) && payload.len() >= 3
                }
                _ => false,
            }
        }
        Codec::Vp8 => payload
            .first()
            .is_some_and(|&descriptor| descriptor & 0x10 != 0 && descriptor & 0x07 == 0),
        Codec::Av1 => {
            let Some((&agg, rest)) = payload.split_first() else {
                return false;
            };
            // Z=1 continues an OBU element from a preceding lost packet.
            if agg & 0x80 != 0 {
                return false;
            }
            let count = (agg >> 4) & 0x03;
            let obu = if count == 1 {
                rest
            } else {
                let Some((size, used)) = read_leb128(rest) else {
                    return false;
                };
                if size == 0 {
                    return false;
                }
                let Some(obu) = rest.get(used..).and_then(|tail| tail.get(..size)) else {
                    return false;
                };
                obu
            };
            obu.first()
                .is_some_and(|&header| matches!((header >> 3) & 0x0f, 1 | 2 | 3 | 6))
        }
    }
}

/// Verifies on a decrypted Annex B frame that its first coded VCL slice begins
/// at the start of the picture (`first_slice_segment_in_pic_flag == 1` for H265,
/// `first_mb_in_slice == 0` for H264). Used after a preceding RTP packet gap so
/// unencrypted multi-slice trailing slices are rejected without touching DAVE
/// ciphertext pre-decryption.
pub(crate) fn starts_at_first_slice(codec: Codec, frame: &[u8]) -> bool {
    match codec {
        Codec::H265 => {
            for nal in nal_units(frame) {
                let Some(&header) = nal.first() else {
                    continue;
                };
                let kind = (header >> 1) & 0x3f;
                if kind <= 31 {
                    return nal.get(2).is_some_and(|&b| b & 0x80 != 0);
                }
            }
            false
        }
        Codec::H264 => {
            for nal in nal_units(frame) {
                let Some(&header) = nal.first() else {
                    continue;
                };
                let kind = header & 0x1f;
                if (1..=5).contains(&kind) {
                    return nal.get(1).is_some_and(|&b| b & 0x80 != 0);
                }
            }
            false
        }
        Codec::Av1 | Codec::Vp8 => true,
    }
}

/// Whether `payload` begins an intact keyframe or parameter set boundary, so a
/// packet gap in an earlier frame does not poison this new frame.
fn starts_clean_keyframe(codec: Codec, payload: &[u8]) -> bool {
    match codec {
        // AV1: N=1 marks a new coded sequence and Z=0 means it starts at this packet.
        Codec::Av1 => !payload.is_empty() && (payload[0] & 0x88) == 0x08,
        Codec::H264 => {
            let Some(&indicator) = payload.first() else {
                return false;
            };
            match indicator & 0x1f {
                kind @ 1..=23 => h264_is_key_nal(kind),
                // STAP-A: skip prefix AUD/SEI NALs and check the first substantive NAL.
                24 => {
                    let mut rest = &payload[1..];
                    while rest.len() >= 2 {
                        let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                        let Some(nal) = rest.get(2..2 + size) else {
                            return false;
                        };
                        let Some(&header) = nal.first() else {
                            return false;
                        };
                        let nal_type = header & 0x1f;
                        if h264_is_key_nal(nal_type) {
                            return true;
                        }
                        if !h264_is_prefix_nal(nal_type) {
                            return false;
                        }
                        rest = &rest[2 + size..];
                    }
                    false
                }
                // FU-A: must have the Start bit set.
                28 => {
                    payload.len() >= 2
                        && (payload[1] & 0x80) != 0
                        && h264_is_key_nal(payload[1] & 0x1f)
                }
                _ => false,
            }
        }
        Codec::H265 => {
            let Some(&[first, _]) = payload.first_chunk::<2>() else {
                return false;
            };
            match (first >> 1) & 0x3f {
                kind @ 0..=47 => h265_is_key_nal(kind),
                // AP: skip prefix AUD/SEI NALs and check the first substantive NAL.
                48 => {
                    let mut rest = &payload[2..];
                    while rest.len() >= 2 {
                        let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                        let Some(nal) = rest.get(2..2 + size) else {
                            return false;
                        };
                        if nal.len() < 2 {
                            return false;
                        }
                        let kind = (nal[0] >> 1) & 0x3f;
                        if h265_is_key_nal(kind) {
                            return true;
                        }
                        if !h265_is_prefix_nal(kind) {
                            return false;
                        }
                        rest = &rest[2 + size..];
                    }
                    false
                }
                // FU: must have the Start bit set.
                49 => {
                    payload.len() >= 3
                        && (payload[2] & 0x80) != 0
                        && h265_is_key_nal(payload[2] & 0x3f)
                }
                _ => false,
            }
        }
        Codec::Vp8 => {
            let Some(&descriptor) = payload.first() else {
                return false;
            };
            // S=1 and PID=0 required for partition 0 start.
            if descriptor & 0x10 == 0 || descriptor & 0x07 != 0 {
                return false;
            }
            let mut at = 1;
            if descriptor & 0x80 != 0 {
                let Some(&extended) = payload.get(1) else {
                    return false;
                };
                at = 2;
                if extended & 0x80 != 0 {
                    at += if payload.get(2).is_some_and(|byte| byte & 0x80 != 0) {
                        2
                    } else {
                        1
                    };
                }
                if extended & 0x40 != 0 {
                    at += 1;
                }
                if extended & 0x30 != 0 {
                    at += 1;
                }
            }
            // Bit 0 of the VP8 uncompressed data chunk is 0 for keyframes.
            payload.get(at).is_some_and(|&tag| tag & 1 == 0)
        }
    }
}

/// A picture loss indication from `sender` about `media`: RTCP asking for a keyframe.
pub fn picture_loss(sender: u32, media: u32) -> Vec<u8> {
    let mut packet = vec![0x81, 206, 0, 2];
    packet.extend_from_slice(&sender.to_be_bytes());
    packet.extend_from_slice(&media.to_be_bytes());
    packet
}

/// A Full Intra Request (RFC 5104, FMT=4) from `sender` targeting `media`
/// with rolling command sequence number `seq`.
pub fn full_intra_request(sender: u32, media: u32, seq: u8) -> Vec<u8> {
    let mut packet = vec![0x84, 206, 0, 4];
    packet.extend_from_slice(&sender.to_be_bytes());
    packet.extend_from_slice(&0u32.to_be_bytes());
    packet.extend_from_slice(&media.to_be_bytes());
    packet.extend_from_slice(&[seq, 0, 0, 0]);
    packet
}

/// An RTCP sender report from `ssrc`: that `timestamp` in the RTP clock
/// is `now` in wall-clock time, after `packets` packets carrying `octets`
/// bytes of payload. Receivers use it to place the stream in time.
pub fn sender_report(
    ssrc: u32,
    now: std::time::SystemTime,
    timestamp: u32,
    packets: u32,
    octets: u32,
) -> Vec<u8> {
    // NTP counts from 1900, the Unix clock from 1970.
    const NTP_UNIX: u64 = 2_208_988_800;
    let since = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = (since.as_secs() + NTP_UNIX) as u32;
    let fraction = ((u64::from(since.subsec_nanos()) << 32) / 1_000_000_000) as u32;
    let mut packet = vec![0x80, 200, 0, 6];
    for word in [ssrc, seconds, fraction, timestamp, packets, octets] {
        packet.extend_from_slice(&word.to_be_bytes());
    }
    packet
}

/// The bytes authenticated but not encrypted at the start of an RTP packet:
/// the fixed header, CSRCs, and the extension preamble but not its body.
pub fn rtp_clear_len(packet: &[u8]) -> Option<usize> {
    let first = *packet.first()?;
    let csrcs = usize::from(first & 0x0f) * 4;
    let extension = if first & 0x10 != 0 { 4 } else { 0 };
    let clear = HEADER + csrcs + extension;
    (packet.len() >= clear).then_some(clear)
}

/// RTCP's clear part: its header and the sender's SSRC.
pub const RTCP_CLEAR: usize = 8;

enum Cipher {
    Aes(Box<Aes256Gcm>),
    XChaCha(XChaCha20Poly1305),
}

/// Discord's transport encryption: the clear part is authenticated data,
/// the rest is encrypted, then the tag and a 32-bit counter, which is the
/// start of the nonce, follow.
pub struct Transport {
    cipher: Cipher,
    counter: u32,
}

const TAG: usize = 16;

impl Transport {
    /// The modes Yapfast asks for, best first.
    pub const MODES: [&str; 2] = ["aead_aes256_gcm_rtpsize", "aead_xchacha20_poly1305_rtpsize"];

    pub fn new(mode: &str, key: &[u8]) -> Result<Self> {
        let cipher = match mode {
            "aead_aes256_gcm_rtpsize" => Cipher::Aes(Box::new(
                Aes256Gcm::new_from_slice(key)
                    .map_err(|_| anyhow!("the stream key isn't 32 bytes"))?,
            )),
            "aead_xchacha20_poly1305_rtpsize" => Cipher::XChaCha(
                XChaCha20Poly1305::new_from_slice(key)
                    .map_err(|_| anyhow!("the stream key isn't 32 bytes"))?,
            ),
            _ => bail!("Discord chose an encryption mode Yapfast doesn't know: {mode}"),
        };
        Ok(Self {
            cipher,
            counter: rand::random(),
        })
    }

    /// Encrypts `packet` after its first `clear` bytes, in place.
    pub fn seal(&mut self, packet: &mut Vec<u8>, clear: usize) -> Result<()> {
        let counter = self.counter.to_be_bytes();
        self.counter = self.counter.wrapping_add(1);
        let (header, body) = packet.split_at_mut(clear);
        let tag = match &self.cipher {
            Cipher::Aes(cipher) => {
                let mut nonce = aes_gcm::Nonce::default();
                nonce[..4].copy_from_slice(&counter);
                cipher
                    .encrypt_in_place_detached(&nonce, header, body)
                    .map(|tag| tag.to_vec())
            }
            Cipher::XChaCha(cipher) => {
                let mut nonce = chacha20poly1305::XNonce::default();
                nonce[..4].copy_from_slice(&counter);
                cipher
                    .encrypt_in_place_detached(&nonce, header, body)
                    .map(|tag| tag.to_vec())
            }
        }
        .map_err(|_| anyhow!("could not encrypt a stream packet"))?;
        packet.extend_from_slice(&tag);
        packet.extend_from_slice(&counter);
        Ok(())
    }

    /// Decrypts a sealed packet into `out`, reusing its heap allocation on hot
    /// UDP receive paths. Returns `false` when the packet is truncated or fails
    /// authentication.
    pub fn open_into(&self, packet: &[u8], clear: usize, out: &mut Vec<u8>) -> bool {
        if packet.len() < clear + TAG + 4 {
            return false;
        }
        let (rest, counter) = packet.split_at(packet.len() - 4);
        let (sealed, tag) = rest.split_at(rest.len() - TAG);
        out.clear();
        out.extend_from_slice(sealed);
        let (header, body) = out.split_at_mut(clear);
        let opened = match &self.cipher {
            Cipher::Aes(cipher) => {
                let mut nonce = aes_gcm::Nonce::default();
                nonce[..4].copy_from_slice(counter);
                cipher.decrypt_in_place_detached(&nonce, header, body, tag.into())
            }
            Cipher::XChaCha(cipher) => {
                let mut nonce = chacha20poly1305::XNonce::default();
                nonce[..4].copy_from_slice(counter);
                cipher.decrypt_in_place_detached(&nonce, header, body, tag.into())
            }
        };
        if opened.is_err() {
            out.clear();
            return false;
        }
        true
    }

    /// Decrypts a sealed packet, returning its clear part and plaintext.
    pub fn open(&self, packet: &[u8], clear: usize) -> Option<Vec<u8>> {
        let mut whole = Vec::new();
        self.open_into(packet, clear, &mut whole).then_some(whole)
    }
}

/// Whether a decrypted compound RTCP packet asks for a keyframe, with a
/// picture loss indication or a full intra request.
pub fn wants_keyframe(mut rtcp: &[u8]) -> bool {
    while rtcp.len() >= 4 {
        let format = rtcp[0] & 0x1f;
        let kind = rtcp[1];
        // Payload-specific feedback: 1 is PLI, 4 is FIR.
        if kind == 206 && (format == 1 || format == 4) {
            return true;
        }
        let length = (usize::from(u16::from_be_bytes([rtcp[2], rtcp[3]])) + 1) * 4;
        rtcp = rtcp.get(length..).unwrap_or_default();
    }
    false
}

/// The packets in a decrypted compound RTCP packet, as `type/format` and
/// what each says, for the log: 200 is a sender report, 201 a receiver
/// report, 204 an application-defined packet, 206/1 a picture loss
/// indication and 206/15 a receiver's bitrate estimate (REMB).
pub fn rtcp_kinds(mut rtcp: &[u8]) -> Vec<(String, String)> {
    let mut kinds = vec![];
    while rtcp.len() >= 4 {
        let (kind, format) = (rtcp[1], rtcp[0] & 0x1f);
        let length = (usize::from(u16::from_be_bytes([rtcp[2], rtcp[3]])) + 1) * 4;
        let packet = &rtcp[..length.min(rtcp.len())];
        kinds.push((
            format!("{kind}/{format}"),
            describe_rtcp(kind, format, packet),
        ));
        rtcp = rtcp.get(length..).unwrap_or_default();
    }
    kinds
}

fn describe_rtcp(kind: u8, format: u8, packet: &[u8]) -> String {
    let word = |at: usize| {
        packet
            .get(at..at + 4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap_or_default()))
    };
    match (kind, format) {
        // A sender report's blocks follow its 20 bytes of sender information.
        (200 | 201, _) => {
            let first = if kind == 200 { 28 } else { 8 };
            let blocks = (0..usize::from(format))
                .filter_map(|block| {
                    let at = first + block * 24;
                    let lost = word(at + 4)?;
                    Some(format!(
                        "ssrc {} lost {}/256 total {} highest {} jitter {} lsr {} dlsr {}",
                        word(at)?,
                        lost >> 24,
                        lost & 0x00ff_ffff,
                        word(at + 8)?,
                        word(at + 12)?,
                        word(at + 16)?,
                        word(at + 20)?
                    ))
                })
                .collect::<Vec<_>>()
                .join("; ");
            format!("from {}: {blocks}", word(4).unwrap_or_default())
        }
        (205, 15) => "twcc".into(),
        (206, 15) => remb(packet)
            .map(|(bitrate, ssrcs)| format!("{bitrate} bit/s for {ssrcs:?}"))
            .unwrap_or_default(),
        // Discord's own; unknown, so shown whole.
        (204, _) => {
            let data: String = packet
                .iter()
                .take(40)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("subtype {format}: {data}")
        }
        _ => String::new(),
    }
}

/// A receiver's bitrate estimate (REMB) in one RTCP packet: the bit/s it
/// thinks the path carries, and the SSRCs that covers.
fn remb(packet: &[u8]) -> Option<(u64, Vec<u32>)> {
    if packet.get(1) != Some(&206) || packet[0] & 0x1f != 15 || packet.get(12..16)? != b"REMB" {
        return None;
    }
    let count = usize::from(*packet.get(16)?);
    let exponent = packet.get(17)? >> 2;
    let mantissa = u32::from_be_bytes(packet.get(16..20)?.try_into().ok()?) & 0x3_ffff;
    let ssrcs = (0..count)
        .filter_map(|index| {
            let at = 20 + index * 4;
            Some(u32::from_be_bytes(packet.get(at..at + 4)?.try_into().ok()?))
        })
        .collect();
    Some((u64::from(mantissa) << exponent, ssrcs))
}

/// The lowest bitrate a decrypted compound RTCP packet estimates for `ssrc`.
pub fn bandwidth_estimate(mut rtcp: &[u8], ssrc: u32) -> Option<u64> {
    let mut lowest = None;
    while rtcp.len() >= 4 {
        let length = (usize::from(u16::from_be_bytes([rtcp[2], rtcp[3]])) + 1) * 4;
        if let Some((bitrate, ssrcs)) = remb(&rtcp[..length.min(rtcp.len())])
            && ssrcs.contains(&ssrc)
        {
            lowest = Some(lowest.map_or(bitrate, |lowest: u64| lowest.min(bitrate)));
        }
        rtcp = rtcp.get(length..).unwrap_or_default();
    }
    lowest
}

/// An RTCP REMB packet estimating `bitrate` for `ssrcs`.
pub fn remb_packet(sender: u32, ssrcs: &[u32], bitrate: u64) -> Vec<u8> {
    let mut exponent = 0u8;
    let mut mantissa = bitrate;
    while mantissa > 0x3_ffff && exponent < 63 {
        mantissa >>= 1;
        exponent += 1;
    }
    let count = ssrcs.len().min(255) as u8;
    let length = 4 + u16::from(count);
    let mut packet = vec![0x8f, 206, (length >> 8) as u8, length as u8];
    packet.extend_from_slice(&sender.to_be_bytes());
    packet.extend_from_slice(&0u32.to_be_bytes());
    packet.extend_from_slice(b"REMB");
    let exp_mantissa = (u32::from(exponent) << 18) | (mantissa as u32 & 0x3_ffff);
    packet.push(count);
    packet.push((exp_mantissa >> 16) as u8);
    packet.push((exp_mantissa >> 8) as u8);
    packet.push(exp_mantissa as u8);
    for &ssrc in ssrcs.iter().take(255) {
        packet.extend_from_slice(&ssrc.to_be_bytes());
    }
    packet
}

/// Maximum packet statuses emitted in a single RTCP TWCC feedback message.
/// Large enough to cover high-bitrate 60 fps keyframe bursts without dropping sequence numbers.
const TWCC_MAX_REPORT_PACKETS: usize = 512;
/// Drop stored TWCC arrival timestamps older than this window.
const TWCC_MAX_HISTORY: std::time::Duration = std::time::Duration::from_secs(1);
/// Hard cap on stored TWCC arrival entries to keep memory strictly bounded.
const TWCC_MAX_STORED: usize = 1024;
/// Unwrap discontinuity threshold (e.g. SFU transport sequence reset).
const TWCC_RESET_JUMP: i64 = 4096;

/// Bounded accumulator and RTCP serializer for transport-wide congestion control
/// feedback (`draft-holmer-rmcat-transport-wide-cc-extensions-01`, PT 205 / FMT 15).
pub struct TwccFeedback {
    epoch: std::time::Instant,
    highest_seq: Option<i64>,
    next_base_seq: Option<i64>,
    new_min_seq: Option<i64>,
    new_max_seq: Option<i64>,
    received: std::collections::BTreeMap<i64, std::time::Instant>,
    fb_pkt_count: u8,
}

impl TwccFeedback {
    pub fn new(epoch: std::time::Instant) -> Self {
        Self {
            epoch,
            highest_seq: None,
            next_base_seq: None,
            new_min_seq: None,
            new_max_seq: None,
            received: std::collections::BTreeMap::new(),
            fb_pkt_count: 0,
        }
    }

    /// Records the arrival time of a decrypted RTP packet carrying extension ID 5.
    pub fn record(&mut self, seq: u16, arrived: std::time::Instant) {
        self.prune_older_than(arrived);
        let unwrapped = match self.highest_seq {
            None => i64::from(seq),
            Some(high) => {
                let delta = i64::from(seq.wrapping_sub(high as u16) as i16);
                let candidate = high + delta;
                if delta.abs() > TWCC_RESET_JUMP {
                    self.received.clear();
                    self.highest_seq = None;
                    self.next_base_seq = None;
                    self.new_min_seq = None;
                    self.new_max_seq = None;
                    i64::from(seq)
                } else {
                    candidate
                }
            }
        };
        if self.highest_seq.is_none_or(|high| unwrapped > high) {
            self.highest_seq = Some(unwrapped);
        }
        if self.next_base_seq.is_none() {
            self.next_base_seq = Some(unwrapped);
        }
        self.received.entry(unwrapped).or_insert(arrived);
        while self.received.len() > TWCC_MAX_STORED {
            self.received.pop_first();
        }
        self.new_min_seq = Some(self.new_min_seq.map_or(unwrapped, |m| m.min(unwrapped)));
        self.new_max_seq = Some(self.new_max_seq.map_or(unwrapped, |m| m.max(unwrapped)));
    }

    /// Resets stored arrival history after a synchronous local stall (such as an
    /// MLS commit) while keeping `fb_pkt_count` monotonic, preventing bunched
    /// kernel-buffered reads from looking like network congestion or packet loss.
    pub fn reset_after_local_stall(&mut self) {
        self.received.clear();
        self.highest_seq = None;
        self.next_base_seq = None;
        self.new_min_seq = None;
        self.new_max_seq = None;
    }

    fn prune_older_than(&mut self, now: std::time::Instant) {
        self.received
            .retain(|_, arrived| now.saturating_duration_since(*arrived) <= TWCC_MAX_HISTORY);
        if self.received.is_empty() {
            self.next_base_seq = None;
        }
    }

    /// Builds an unencrypted RTCP TWCC feedback packet (PT 205, FMT 15) if at least
    /// one packet with extension ID 5 arrived since the previous call.
    pub fn build_feedback(
        &mut self,
        sender_ssrc: u32,
        media_ssrc: u32,
        now: std::time::Instant,
    ) -> Option<Vec<u8>> {
        self.prune_older_than(now);
        let (min_new, max_new) = (self.new_min_seq.take()?, self.new_max_seq.take()?);
        let (&first_present, _) = self.received.first_key_value()?;
        let (&last_present, _) = self.received.last_key_value()?;
        let end = last_present.min(max_new).max(first_present);
        let raw_start = self.next_base_seq.map_or(min_new, |next| next.min(min_new));
        let min_allowed = end - (TWCC_MAX_REPORT_PACKETS as i64 - 1);
        let start = raw_start.max(min_allowed).min(end);

        let first_arrived = (start..=end).find_map(|seq| self.received.get(&seq).copied())?;
        let first_tick = twcc_tick_250us(self.epoch, first_arrived);
        let ref_time_64ms = first_tick.div_euclid(256);
        let mut prev_tick = ref_time_64ms * 256;

        let count = (end - start + 1) as usize;
        let mut symbols = Vec::with_capacity(count);
        let mut deltas = Vec::with_capacity(count * 2);
        for seq in start..=end {
            let Some(&arrived) = self.received.get(&seq) else {
                symbols.push(0u8);
                continue;
            };
            let tick = twcc_tick_250us(self.epoch, arrived);
            let clamped = (tick - prev_tick).clamp(i64::from(i16::MIN), i64::from(i16::MAX));
            prev_tick += clamped;
            if (0..=255).contains(&clamped) {
                symbols.push(1u8);
                deltas.push(clamped as u8);
            } else {
                symbols.push(2u8);
                deltas.extend_from_slice(&(clamped as i16).to_be_bytes());
            }
        }

        let mut chunks = Vec::with_capacity(symbols.len().div_ceil(7));
        let mut pos = 0;
        while pos < symbols.len() {
            let sym = symbols[pos];
            let mut run = 1usize;
            while pos + run < symbols.len() && symbols[pos + run] == sym && run < 0x1fff {
                run += 1;
            }
            let remaining = symbols.len() - pos;
            if run >= 7 || run == remaining {
                chunks.push((u16::from(sym) << 13) | (run as u16));
                pos += run;
                continue;
            }
            let one_bit_len = remaining.min(14);
            if symbols[pos..pos + one_bit_len].iter().all(|&s| s <= 1) {
                let mut chunk = 0x8000u16;
                for (bit, &s) in symbols[pos..pos + one_bit_len].iter().enumerate() {
                    if s == 1 {
                        chunk |= 1u16 << (13 - bit);
                    }
                }
                chunks.push(chunk);
                pos += one_bit_len;
            } else {
                let two_bit_len = remaining.min(7);
                let mut chunk = 0xC000u16;
                for (slot, &s) in symbols[pos..pos + two_bit_len].iter().enumerate() {
                    chunk |= u16::from(s & 0x03) << (12 - slot * 2);
                }
                chunks.push(chunk);
                pos += two_bit_len;
            }
        }

        self.next_base_seq = Some(self.next_base_seq.map_or(end + 1, |next| next.max(end + 1)));

        let unpadded_len = 20 + chunks.len() * 2 + deltas.len();
        let pad_len = (4 - (unpadded_len % 4)) % 4;
        let total_len = unpadded_len + pad_len;
        let length_words_minus_one = (total_len / 4 - 1) as u16;
        let first_byte = 0x80 | if pad_len > 0 { 0x20 } else { 0 } | 15;
        let mut packet = Vec::with_capacity(total_len + 20);
        packet.push(first_byte);
        packet.push(205);
        packet.extend_from_slice(&length_words_minus_one.to_be_bytes());
        packet.extend_from_slice(&sender_ssrc.to_be_bytes());
        packet.extend_from_slice(&media_ssrc.to_be_bytes());
        packet.extend_from_slice(&(start as u16).to_be_bytes());
        packet.extend_from_slice(&(count as u16).to_be_bytes());
        let ref24 = (ref_time_64ms & 0x00ff_ffff) as u32;
        packet.push((ref24 >> 16) as u8);
        packet.push((ref24 >> 8) as u8);
        packet.push(ref24 as u8);
        packet.push(self.fb_pkt_count);
        self.fb_pkt_count = self.fb_pkt_count.wrapping_add(1);
        for chunk in chunks {
            packet.extend_from_slice(&chunk.to_be_bytes());
        }
        packet.extend_from_slice(&deltas);
        if pad_len > 0 {
            packet.resize(total_len - 1, 0);
            packet.push(pad_len as u8);
        }
        Some(packet)
    }
}

fn twcc_tick_250us(epoch: std::time::Instant, arrived: std::time::Instant) -> i64 {
    let us = if arrived >= epoch {
        arrived.duration_since(epoch).as_micros() as i64
    } else {
        -(epoch.duration_since(arrived).as_micros() as i64)
    };
    us.div_euclid(250)
}

/// The video packets sent lately, unencrypted, to resend when a viewer
/// reports one lost: about two seconds at 9 Mbit/s.
pub struct History {
    packets: Vec<Option<(u16, Vec<u8>)>>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            packets: vec![None; 2048],
        }
    }
}

impl History {
    pub fn remember(&mut self, packet: &[u8]) {
        if let Some(sent) = parse(packet) {
            let slot = usize::from(sent.sequence) % self.packets.len();
            self.packets[slot] = Some((sent.sequence, packet.to_vec()));
        }
    }

    pub fn get(&self, sequence: u16) -> Option<&[u8]> {
        match &self.packets[usize::from(sequence) % self.packets.len()] {
            Some((kept, packet)) if *kept == sequence => Some(packet),
            _ => None,
        }
    }
}

/// The sequence numbers of `media` packets that generic NACKs (RTCP 205,
/// format 1) in a decrypted compound packet report lost: each entry names
/// one, and a bitmask the 16 after it.
pub fn nacked(mut rtcp: &[u8], media: u32) -> Vec<u16> {
    let mut lost = vec![];
    while rtcp.len() >= 4 {
        let length = (usize::from(u16::from_be_bytes([rtcp[2], rtcp[3]])) + 1) * 4;
        let packet = &rtcp[..length.min(rtcp.len())];
        if packet[1] == 205
            && packet[0] & 0x1f == 1
            && packet.get(8..12) == Some(&media.to_be_bytes()[..])
        {
            for entry in packet[12..].chunks_exact(4) {
                let first = u16::from_be_bytes([entry[0], entry[1]]);
                let mask = u16::from_be_bytes([entry[2], entry[3]]);
                lost.push(first);
                lost.extend(
                    (0..16)
                        .filter(|bit| mask & (1 << bit) != 0)
                        .map(|bit| first.wrapping_add(bit + 1)),
                );
            }
        }
        rtcp = rtcp.get(length..).unwrap_or_default();
    }
    lost
}

/// Whether a datagram is RTCP rather than RTP, by its packet type.
pub fn is_rtcp(packet: &[u8]) -> bool {
    packet.get(1).is_some_and(|kind| (192..=223).contains(kind))
}

/// A generic NACK (RTCP 205, format 1) from `sender` asking for `media`'s
/// packets `lost` again, in the order given: each entry names one, and a
/// bitmask the 16 after it.
pub fn nack(sender: u32, media: u32, lost: &[u16]) -> Vec<u8> {
    let mut entries: Vec<(u16, u16)> = vec![];
    for &sequence in lost {
        match entries.last_mut() {
            Some((first, mask)) if (1..=16).contains(&sequence.wrapping_sub(*first)) => {
                *mask |= 1 << (sequence.wrapping_sub(*first) - 1);
            }
            _ => entries.push((sequence, 0)),
        }
    }
    let words = 2 + entries.len() as u16;
    let mut packet = vec![0x81, 205];
    packet.extend_from_slice(&words.to_be_bytes());
    packet.extend_from_slice(&sender.to_be_bytes());
    packet.extend_from_slice(&media.to_be_bytes());
    for (first, mask) in entries {
        packet.extend_from_slice(&first.to_be_bytes());
        packet.extend_from_slice(&mask.to_be_bytes());
    }
    packet
}

/// A received video packet, kept until those before it arrive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub payload_type: u8,
    pub marker: bool,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: Vec<u8>,
}

impl Held {
    pub fn new(packet: &Packet) -> Self {
        Self {
            payload_type: packet.payload_type,
            marker: packet.marker,
            sequence: packet.sequence,
            timestamp: packet.timestamp,
            ssrc: packet.ssrc,
            payload: packet.payload.to_vec(),
        }
    }

    pub fn packet(&self) -> Packet<'_> {
        Packet {
            payload_type: self.payload_type,
            marker: self.marker,
            sequence: self.sequence,
            timestamp: self.timestamp,
            ssrc: self.ssrc,
            payload: &self.payload,
        }
    }

    /// The packet a retransmission on `media`'s RTX SSRC carries (RFC 4588):
    /// its sequence number, then its payload. None for padding, which a
    /// server sends there to probe the path.
    pub fn unwrap_rtx(packet: &Packet, media: u32) -> Option<Self> {
        let (sequence, payload) = packet.payload.split_first_chunk::<2>()?;
        if payload.is_empty() {
            return None;
        }
        let payload_type = [Codec::Vp8, Codec::H264, Codec::H265, Codec::Av1]
            .into_iter()
            .map(Codec::payload_types)
            .find(|&(_, rtx)| rtx == packet.payload_type)
            .map_or(packet.payload_type, |(media, _)| media);
        Some(Self {
            payload_type,
            marker: packet.marker,
            sequence: u16::from_be_bytes(*sequence),
            timestamp: packet.timestamp,
            ssrc: media,
            payload: payload.to_vec(),
        })
    }
}

/// How long a missing packet is waited for, how often it's asked for again,
/// and how many times, before the frames after it go to the assembler
/// without it. Discord's servers are a few tens of milliseconds away.
const GIVE_UP: std::time::Duration = std::time::Duration::from_millis(250);
const ASK_AGAIN: std::time::Duration = std::time::Duration::from_millis(40);
const ASKS: u32 = 6;
/// Packets held at most while one is missing (~0.35-1.0 s across 9-25 Mbit/s).
const HELD: usize = 1000;
/// Missing packets waited for at most, and asked for at once: a sender
/// skipping far ahead again and again would otherwise run up thousands, and
/// a request too large to send.
const MAX_MISSING: usize = HELD;
const MAX_ASKED: usize = 256;
/// Fast-retransmit threshold: once this many higher-sequence packets arrive
/// past a gap, request NACK immediately without waiting for `reorder_grace`.
const FAST_NACK_GAP: u64 = 3;

/// How long a reorder buffer tolerates consecutive backward-looking packets
/// after forward progress stops before treating the sequence space as jumped.
const RESYNC_AFTER: std::time::Duration = std::time::Duration::from_millis(150);
const RESYNC_PACKETS: u32 = 12;

/// Puts one SSRC's packets back in sequence for the assembler, as they can
/// arrive out of order, and asks for missing ones again (NACK), as Discord's
/// client does, rather than losing every frame until the next keyframe.
#[derive(Default)]
pub struct Reorder {
    /// The extended sequence number of the next packet to hand on.
    next: Option<u64>,
    highest: Option<u64>,
    held: std::collections::BTreeMap<u64, (Held, std::time::Instant)>,
    missing: std::collections::BTreeMap<u64, Missing>,
    /// For receiver reports: the first extended sequence number, and the
    /// packets received since.
    first: Option<u64>,
    received: u64,
    last_progress: Option<std::time::Instant>,
    consecutive_late: u32,
    resyncs: u64,
    last_recovery_rtt: Option<(std::time::Duration, u32)>,
    last_arrival: Option<(std::time::Instant, u32)>,
    jitter: f64,
}

struct Missing {
    since: std::time::Instant,
    first_asked: Option<std::time::Instant>,
    asked: Option<std::time::Instant>,
    asks: u32,
}

/// What a packet was to the reorder buffer.
#[derive(Debug, PartialEq, Eq)]
pub enum Arrival {
    New,
    /// One it was waiting for, probably resent.
    Recovered,
    /// A duplicate, or too late: the packets after it went on without it.
    Late,
}

impl Reorder {
    /// `sequence` extended to 64 bits, nearest the highest seen so far.
    fn extend(&self, sequence: u16) -> u64 {
        match self.highest {
            None => (1 << 32) + u64::from(sequence),
            Some(highest) => {
                let step = sequence.wrapping_sub(highest as u16) as i16;
                highest.wrapping_add_signed(i64::from(step))
            }
        }
    }

    /// RTX can only repair a gap in this epoch. A delayed duplicate must never
    /// establish the initial sequence or trigger the primary's restart detector.
    pub(crate) fn missing_packet(&self, sequence: u16) -> bool {
        self.missing.contains_key(&self.extend(sequence))
    }

    pub fn insert(&mut self, packet: Held, now: std::time::Instant) -> Arrival {
        let sequence = self.extend(packet.sequence);
        let next = *self.next.get_or_insert(sequence);
        self.first.get_or_insert(sequence);
        if sequence < next {
            if self.held.is_empty() {
                self.consecutive_late = self.consecutive_late.saturating_add(1);
                if self.consecutive_late >= RESYNC_PACKETS
                    && self
                        .last_progress
                        .is_some_and(|at| now.duration_since(at) >= RESYNC_AFTER)
                {
                    let next_epoch = ((self.highest.unwrap_or(1 << 32) >> 16) + 1) << 16;
                    let resynced = next_epoch + u64::from(packet.sequence);
                    self.missing.clear();
                    self.next = Some(resynced);
                    self.highest = Some(resynced);
                    self.first = Some(resynced);
                    self.received = 1;
                    self.consecutive_late = 0;
                    self.last_progress = Some(now);
                    self.resyncs += 1;
                    self.held.insert(resynced, (packet, now));
                    return Arrival::New;
                }
            }
            return Arrival::Late;
        }
        if self.held.contains_key(&sequence) {
            return Arrival::Late;
        }
        self.consecutive_late = 0;
        self.last_progress = Some(now);
        self.received += 1;
        let recovered_entry = self.missing.remove(&sequence);
        let recovered = recovered_entry.is_some();
        if let Some(entry) = recovered_entry {
            if let Some(first_asked) = entry.first_asked {
                let sample = now.saturating_duration_since(first_asked);
                if sample >= std::time::Duration::from_millis(2)
                    && sample <= std::time::Duration::from_secs(2)
                {
                    self.last_recovery_rtt = Some((sample, entry.asks));
                }
            }
        } else if !packet.payload.is_empty() {
            // RFC 3550 interarrival jitter estimator (90 kHz video RTP clock).
            if let Some((prev_at, prev_ts)) = self.last_arrival {
                let arrival_ticks = now.saturating_duration_since(prev_at).as_secs_f64() * 90_000.0;
                let ts_delta = i64::from(packet.timestamp.wrapping_sub(prev_ts) as i32) as f64;
                let transit_diff = (arrival_ticks - ts_delta).abs();
                if transit_diff < 90_000.0 * 5.0 {
                    self.jitter += (transit_diff - self.jitter) / 16.0;
                }
            }
            self.last_arrival = Some((now, packet.timestamp));
        }
        match self.highest {
            // Far ahead: the sender started again, so start with it and reset
            // reception report counters to avoid reporting phantom packet loss.
            Some(highest) if sequence > highest + HELD as u64 => {
                self.held.clear();
                self.missing.clear();
                self.next = Some(sequence);
                self.first = Some(sequence);
                self.received = 1;
                self.last_arrival = None;
                self.jitter = 0.0;
                self.resyncs += 1;
            }
            Some(highest) if sequence > highest + 1 => {
                let budget = MAX_MISSING.saturating_sub(self.missing.len());
                let gap_end = (highest + 1 + budget as u64).min(sequence);
                for gap in highest + 1..gap_end {
                    self.missing.insert(
                        gap,
                        Missing {
                            since: now,
                            first_asked: None,
                            asked: None,
                            asks: 0,
                        },
                    );
                }
            }
            _ => {}
        }
        if self.highest.is_none_or(|highest| sequence > highest) {
            self.highest = Some(sequence);
        }
        self.held.insert(sequence, (packet, now));
        if recovered {
            Arrival::Recovered
        } else {
            Arrival::New
        }
    }

    /// The packets ready in sequence, and how many were given up on.
    pub fn ready(&mut self, now: std::time::Instant) -> (Vec<Held>, u64) {
        self.ready_for_playback_with(now, GIVE_UP)
    }

    pub(crate) fn ready_for_playback_with(
        &mut self,
        now: std::time::Instant,
        repair_window: std::time::Duration,
    ) -> (Vec<Held>, u64) {
        self.ready_batch(now, repair_window, false, std::time::Duration::ZERO)
    }

    pub(crate) fn held_payload_bytes(&self) -> usize {
        self.held.values().map(|(p, _)| p.payload.len()).sum()
    }

    // During a layer probe, keep dependent packets in the reorder queue until
    // the decoder and the output queue have accepted the keyframe.
    pub(crate) fn ready_batch(
        &mut self,
        now: std::time::Instant,
        repair_window: std::time::Duration,
        one_frame: bool,
        min_age: std::time::Duration,
    ) -> (Vec<Held>, u64) {
        let mut ready = vec![];
        let mut skipped = 0;
        while let Some(next) = self.next {
            // Keep tracking gaps and requesting repairs while the gateway
            // catches up. Never let the extra hold exceed the reorder bound.
            if !min_age.is_zero()
                && self.held.len() < HELD
                && let Some((_, arrived)) = self.held.get(&next)
                && now.saturating_duration_since(*arrived) < min_age
            {
                break;
            }
            if let Some((packet, _)) = self.held.remove(&next) {
                let stop = one_frame && packet.marker;
                ready.push(packet);
                self.next = Some(next + 1);
                if stop {
                    break;
                }
                continue;
            }
            let Some(&after) = self.held.keys().next() else {
                break;
            };
            let waited = self
                .missing
                .get(&next)
                .is_none_or(|missing| now.duration_since(missing.since) >= repair_window);
            if !waited && self.held.len() < HELD {
                break;
            }
            skipped += after - next;
            self.missing.retain(|&sequence, _| sequence > after);
            self.next = Some(after);
        }
        (ready, skipped)
    }

    /// The missing packets to ask for now: newly missed ones, and those
    /// still missing a while after the last ask.
    pub fn to_ask(&mut self, now: std::time::Instant) -> Vec<u16> {
        self.to_ask_with(now, ASK_AGAIN, std::time::Duration::ZERO)
    }

    /// RTT-aware variant of [`Self::to_ask`]: delays the initial NACK of tiny
    /// 1-2 packet gaps by `reorder_grace` to avoid spamming RTX on normal UDP
    /// reordering, while asking immediately once [`FAST_NACK_GAP`] later packets
    /// have arrived. Subsequent retries use `retry_interval`.
    pub fn to_ask_with(
        &mut self,
        now: std::time::Instant,
        retry_interval: std::time::Duration,
        reorder_grace: std::time::Duration,
    ) -> Vec<u16> {
        self.take_due_nacks(now, retry_interval, reorder_grace, std::time::Duration::MAX)
    }

    /// Always allow the initial request. Only retry while a reply can still
    /// arrive before the gap expires, measured from when we noticed the gap.
    pub(crate) fn take_due_nacks(
        &mut self,
        now: std::time::Instant,
        retry_interval: std::time::Duration,
        reorder_grace: std::time::Duration,
        retry_before: std::time::Duration,
    ) -> Vec<u16> {
        let mut asking = vec![];
        let highest = self.highest;
        for (&sequence, missing) in &mut self.missing {
            let due = match missing.asked {
                None => {
                    reorder_grace.is_zero()
                        || highest.is_some_and(|h| h >= sequence + FAST_NACK_GAP)
                        || now.duration_since(missing.since) >= reorder_grace
                }
                Some(asked) => {
                    // Wait a full round trip first. When another no longer
                    // fits, budget the time left for attempts 3 and 4 plus
                    // one interval of slack for coarse Windows timers.
                    let remaining =
                        retry_before.saturating_sub(asked.duration_since(missing.since));
                    let interval = if matches!(missing.asks, 2 | 3) && retry_interval >= remaining {
                        let slots = 5 - missing.asks;
                        (remaining / slots)
                            .clamp(ASK_AGAIN / 2, ASK_AGAIN)
                            .min(retry_interval)
                    } else {
                        retry_interval
                    };
                    now.duration_since(asked) >= interval
                        && now.duration_since(missing.since) < retry_before
                }
            };
            if asking.len() >= MAX_ASKED {
                break;
            }
            if missing.asks < ASKS && due {
                missing.first_asked.get_or_insert(now);
                missing.asked = Some(now);
                missing.asks += 1;
                asking.push(sequence as u16);
            }
        }
        asking
    }

    /// Returns the most recent NACK-to-recovery latency sample when a NACKed
    /// packet arrived before timing out.
    pub fn take_recovery_rtt(&mut self) -> Option<std::time::Duration> {
        self.take_recovery_sample().map(|(elapsed, _)| elapsed)
    }

    /// Time since the first NACK and how many requests might have elicited the reply.
    pub(crate) fn take_recovery_sample(&mut self) -> Option<(std::time::Duration, u32)> {
        self.last_recovery_rtt.take()
    }

    /// Estimated RFC 3550 interarrival jitter in 90 kHz RTP clock ticks.
    pub fn jitter(&self) -> u32 {
        self.jitter.round().max(0.0) as u32
    }

    /// Number of times this reorder buffer had to resync after a large
    /// forward sequence jump.
    pub fn resyncs(&self) -> u64 {
        self.resyncs
    }

    /// Discards queued packets, gap trackers, and reception report baselines
    /// when resetting a stalled stream.
    pub fn clear(&mut self) {
        self.next = None;
        self.highest = None;
        self.first = None;
        self.received = 0;
        self.held.clear();
        self.missing.clear();
        self.consecutive_late = 0;
        self.last_recovery_rtt = None;
        self.last_arrival = None;
        self.jitter = 0.0;
    }

    /// The highest extended sequence number received, and the packets
    /// expected so far that never came, for a receiver report.
    pub fn counts(&self) -> Option<(u32, u32)> {
        let (first, highest) = (self.first?, self.highest?);
        let expected = highest + 1 - first;
        Some((
            highest as u32,
            expected.saturating_sub(self.received) as u32,
        ))
    }
}

/// An RTCP receiver report from `sender` about `media`: the highest
/// sequence number received, extended, packets lost, the fraction lost
/// since the last report (out of 256), and the last sender report heard
/// (the middle of its NTP time) with the delay since, in 1/65536 s.
pub fn receiver_report(
    sender: u32,
    media: u32,
    counts: (u32, u32, u8),
    timing: (u32, u32),
) -> Vec<u8> {
    receiver_report_with_jitter(sender, media, counts, 0, timing)
}

/// Like [`receiver_report`], including RFC 3550 interarrival `jitter` in the
/// stream's RTP clock units.
pub fn receiver_report_with_jitter(
    sender: u32,
    media: u32,
    (highest, lost, fraction): (u32, u32, u8),
    jitter: u32,
    (last_report, delay): (u32, u32),
) -> Vec<u8> {
    let mut packet = vec![0x81, 201, 0, 7];
    packet.extend_from_slice(&sender.to_be_bytes());
    packet.extend_from_slice(&media.to_be_bytes());
    packet.extend_from_slice(&((u32::from(fraction) << 24) | lost.min(0x7f_ffff)).to_be_bytes());
    for word in [highest, jitter, last_report, delay] {
        packet.extend_from_slice(&word.to_be_bytes());
    }
    packet
}

/// The report blocks of the sender and receiver reports in a decrypted
/// compound RTCP packet: each about one SSRC, with the packets lost from it
/// so far and the highest sequence number received, extended.
pub fn report_blocks(rtcp: &[u8]) -> Vec<(u32, u32, u32)> {
    blocks(rtcp)
        .into_iter()
        .map(|block| (block.ssrc, block.lost, block.highest))
        .collect()
}

/// What one report block of a sender or receiver report says about an SSRC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reception {
    pub ssrc: u32,
    /// Packets lost since the previous report, out of 256.
    pub fraction_lost: u8,
    /// Packets lost so far.
    pub lost: u32,
    /// The highest sequence number received, extended.
    pub highest: u32,
    /// Interarrival jitter, in the stream's RTP clock.
    pub jitter: u32,
    /// The middle 32 bits of the NTP time of the last sender report heard
    /// from the SSRC, or 0 before one, and the delay since it, in 1/65536 s.
    pub last_report: u32,
    pub delay: u32,
}

/// The last report block about `ssrc` in a decrypted compound RTCP packet.
pub fn reception(rtcp: &[u8], ssrc: u32) -> Option<Reception> {
    blocks(rtcp).into_iter().rfind(|block| block.ssrc == ssrc)
}

fn blocks(mut rtcp: &[u8]) -> Vec<Reception> {
    let mut blocks = vec![];
    while rtcp.len() >= 4 {
        let length = (usize::from(u16::from_be_bytes([rtcp[2], rtcp[3]])) + 1) * 4;
        let packet = &rtcp[..length.min(rtcp.len())];
        let word = |at: usize| {
            packet
                .get(at..at + 4)
                .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        };
        // A sender report's blocks follow its 20 bytes of sender information.
        let first = match packet[1] {
            200 => Some(28),
            201 => Some(8),
            _ => None,
        };
        for at in first.into_iter().flat_map(|first| {
            (0..usize::from(packet[0] & 0x1f)).map(move |block| first + block * 24)
        }) {
            let block = || {
                let lost = word(at + 4)?;
                Some(Reception {
                    ssrc: word(at)?,
                    fraction_lost: (lost >> 24) as u8,
                    lost: lost & 0x00ff_ffff,
                    highest: word(at + 8)?,
                    jitter: word(at + 12)?,
                    last_report: word(at + 16)?,
                    delay: word(at + 20)?,
                })
            };
            blocks.extend(block());
        }
        rtcp = rtcp.get(length..).unwrap_or_default();
    }
    blocks
}

/// The round trip a report block measured: from `sent`, when this end sent
/// the sender report it echoes, to `received`, less the `delay` the other
/// end held it, in 1/65536 s. None when the delay is longer than the time
/// between, as a report about another sender report would be.
pub fn round_trip(
    sent: std::time::Instant,
    received: std::time::Instant,
    delay: u32,
) -> Option<std::time::Duration> {
    let held = std::time::Duration::from_micros(u64::from(delay) * 1_000_000 / 65_536);
    received.checked_duration_since(sent)?.checked_sub(held)
}

/// The sender reports in a decrypted compound RTCP packet: each sender's
/// SSRC and the middle 32 bits of its NTP time, which a receiver report
/// echoes.
pub fn sender_reports(mut rtcp: &[u8]) -> Vec<(u32, u32)> {
    let mut reports = vec![];
    while rtcp.len() >= 4 {
        let length = (usize::from(u16::from_be_bytes([rtcp[2], rtcp[3]])) + 1) * 4;
        if rtcp[1] == 200
            && let Some(header) = rtcp.get(4..16)
        {
            let sender = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
            let middle = u32::from_be_bytes([header[6], header[7], header[8], header[9]]);
            reports.push((sender, middle));
        }
        rtcp = rtcp.get(length..).unwrap_or_default();
    }
    reports
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_report_blocks() {
        let report = receiver_report(1, 77, (1000, 12, 3), (0, 0));
        let both = [report.clone(), receiver_report(1, 78, (40, 0, 0), (0, 0))].concat();
        assert_eq!(report_blocks(&report), [(77, 12, 1000)]);
        assert_eq!(report_blocks(&both), [(77, 12, 1000), (78, 0, 40)]);
        assert!(report_blocks(&picture_loss(1, 77)).is_empty());
    }

    #[test]
    fn reads_what_a_report_says_about_one_ssrc() {
        let report = receiver_report(1, 77, (1000, 12, 30), (0x1234_5678, 6554));
        let both = [receiver_report(1, 78, (40, 0, 0), (0, 0)), report].concat();
        assert_eq!(
            reception(&both, 77),
            Some(Reception {
                ssrc: 77,
                fraction_lost: 30,
                lost: 12,
                highest: 1000,
                jitter: 0,
                last_report: 0x1234_5678,
                delay: 6554,
            })
        );
        assert_eq!(reception(&both, 79), None);
    }

    #[test]
    fn measures_the_round_trip_from_an_echoed_sender_report() {
        use std::time::{Duration, Instant};
        let sent = Instant::now();
        // Held 0.1 s (6554/65536) of the 0.35 s between.
        let received = sent + Duration::from_millis(350);
        let trip = round_trip(sent, received, 6554).unwrap();
        assert!(
            trip.abs_diff(Duration::from_millis(250)) < Duration::from_millis(1),
            "{trip:?}"
        );
        assert_eq!(
            round_trip(sent, received, 0),
            Some(Duration::from_millis(350))
        );
        assert_eq!(
            round_trip(sent, received, 65_536),
            None,
            "held longer than the trip"
        );
        assert_eq!(round_trip(received, sent, 0), None, "from the future");
    }

    #[test]
    fn packetizes_frames_with_vp8_descriptors() {
        let mut packetizer = Packetizer::new(77, Codec::Vp8);
        let frame: Vec<u8> = (0..2500u32).map(|index| index as u8).collect();
        let packets = packetizer.packets(&frame, 9000, false);
        assert_eq!(packets.len(), 3);
        let mut joined = vec![];
        for (index, packet) in packets.iter().enumerate() {
            assert_eq!(packet[0], 0x90, "version 2, with extensions");
            assert_eq!(packet[1] & 0x7f, VP8);
            assert_eq!(packet[1] & 0x80 != 0, index == 2, "marker on the last");
            assert_eq!(&packet[4..8], &9000u32.to_be_bytes());
            assert_eq!(&packet[8..12], &77u32.to_be_bytes());
            assert_eq!(rtp_clear_len(packet), Some(16));
            // Transport sequence, screen content, then the stream id,
            // padded to whole words.
            let transport = (index + 1) as u8;
            assert_eq!(
                &packet[12..28],
                &[
                    0xbe, 0xde, 0, 3, 0x51, 0, transport, 0x70, 1, 0xb2, b'1', b'0', b'0', 0, 0, 0
                ]
            );
            let descriptor = &packet[28..32];
            assert_eq!(descriptor[0], if index == 0 { 0x90 } else { 0x80 });
            joined.extend_from_slice(&packet[32..]);
        }
        assert_eq!(joined, frame);
        let sequence = |packet: &Vec<u8>| u16::from_be_bytes([packet[2], packet[3]]);
        assert_eq!(sequence(&packets[1]), sequence(&packets[0]).wrapping_add(1));
        let picture = |packet: &Vec<u8>| u16::from_be_bytes([packet[30], packet[31]]) & 0x7fff;
        let next = packetizer.packets(&[1], 12000, false);
        assert_eq!(picture(&next[0]), (picture(&packets[0]) + 1) & 0x7fff);
    }

    #[test]
    fn seals_and_opens_both_modes() {
        for mode in Transport::MODES {
            let mut transport = Transport::new(mode, &[7; 32]).unwrap();
            let mut packet = Packetizer::new(1, Codec::Vp8)
                .packets(b"frame", 0, false)
                .remove(0);
            let plain = packet.clone();
            let clear = rtp_clear_len(&packet).unwrap();
            transport.seal(&mut packet, clear).unwrap();
            assert_eq!(packet.len(), plain.len() + 20);
            assert_eq!(packet[..clear], plain[..clear], "the header stays readable");
            assert_ne!(packet[clear..plain.len()], plain[clear..]);
            assert_eq!(transport.open(&packet, clear), Some(plain));
            packet[clear] ^= 1;
            assert_eq!(transport.open(&packet, clear), None, "tampering fails");
        }
        assert!(Transport::new("xsalsa20_poly1305", &[0; 32]).is_err());
    }

    fn packet(sequence: u16, timestamp: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x80, if marker { 0x80 } else { 0 } | H264];
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&9u32.to_be_bytes());
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn reassembles_what_the_packetizer_cut() {
        let mut packetizer = Packetizer::new(5, Codec::Vp8);
        let mut assembler = Assembler::new(Codec::Vp8);
        let keyframe: Vec<u8> = [0x10]
            .into_iter()
            .chain((0..3000).map(|index| index as u8))
            .collect();
        let delta = vec![0x11; 1500];
        let mut frames = vec![];
        for (index, frame) in [&keyframe, &delta].into_iter().enumerate() {
            for sent in packetizer.packets(frame, index as u32 * 3000, false) {
                let packet = parse(&sent).unwrap();
                assert_eq!((packet.ssrc, packet.payload_type), (5, VP8));
                frames.extend(assembler.push(&packet).frame);
            }
        }
        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].keyframe, &frames[0].data), (true, &keyframe));
        assert_eq!((frames[1].keyframe, &frames[1].data), (false, &delta));
    }

    #[test]
    fn drops_frames_after_a_loss_until_a_keyframe() {
        let mut packetizer = Packetizer::new(5, Codec::Vp8);
        let mut assembler = Assembler::new(Codec::Vp8);
        let delta = vec![0x11; 2500];
        // A delta first: nothing to decode it against.
        let mut pushed: Vec<Pushed> = packetizer
            .packets(&delta, 0, false)
            .iter()
            .map(|sent| assembler.push(&parse(sent).unwrap()))
            .collect();
        assert!(pushed.iter().all(|pushed| pushed.frame.is_none()));
        let keyframe = vec![0x10; 2500];
        let mut sent = packetizer.packets(&keyframe, 3000, false);
        sent.remove(1);
        pushed = sent
            .iter()
            .map(|sent| assembler.push(&parse(sent).unwrap()))
            .collect();
        assert!(
            pushed.last().unwrap().lost,
            "a missing packet asks for a keyframe"
        );
        let whole = packetizer.packets(&keyframe, 6000, false);
        let last = whole
            .iter()
            .map(|sent| assembler.push(&parse(sent).unwrap()))
            .last()
            .unwrap();
        assert_eq!(last.frame.map(|frame| frame.keyframe), Some(true));
    }

    #[test]
    fn an_unfinished_frame_invalidates_the_reference_chain() {
        let mut assembler = Assembler::new(Codec::H264);
        let mut other = Assembler::new(Codec::H264);
        let key = [0x65, 1];
        let delta = [0x61, 1];
        let first = packet(1, 100, true, &key);
        assert!(assembler.push(&parse(&first).unwrap()).frame.is_some());
        assert!(other.push(&parse(&first).unwrap()).frame.is_some());

        let unfinished = packet(2, 200, false, &delta);
        assert!(assembler.push(&parse(&unfinished).unwrap()).frame.is_none());
        let next = packet(3, 300, true, &delta);
        let pushed = assembler.push(&parse(&next).unwrap());
        assert!(pushed.lost && pushed.frame.is_none());
        let other_delta = packet(2, 200, true, &delta);
        assert!(other.push(&parse(&other_delta).unwrap()).frame.is_some());

        let recovery = packet(4, 400, true, &key);
        assert!(
            assembler
                .push(&parse(&recovery).unwrap())
                .frame
                .unwrap()
                .keyframe
        );
        let after = packet(5, 500, true, &delta);
        let pushed = assembler.push(&parse(&after).unwrap());
        assert!(!pushed.lost && pushed.frame.is_some());

        let gap = packet(7, 600, false, &delta);
        let pushed = assembler.push(&parse(&gap).unwrap());
        assert!(
            pushed.lost && pushed.frame.is_none(),
            "a gap can be reported before the marker"
        );
    }

    #[test]
    fn asks_for_a_keyframe_until_one_comes() {
        let mut packetizer = Packetizer::new(5, Codec::Vp8);
        let mut assembler = Assembler::new(Codec::Vp8);
        let delta = vec![0x11; 500];
        let pushed = packetizer
            .packets(&delta, 0, false)
            .iter()
            .map(|sent| assembler.push(&parse(sent).unwrap()))
            .last()
            .unwrap();
        assert!(pushed.lost, "nothing to decode yet");
        // Padding between frames isn't a loss.
        let padding = Packet {
            payload_type: VP8,
            marker: false,
            sequence: packetizer.sequence,
            timestamp: 0,
            ssrc: 5,
            payload: &[],
        };
        packetizer.sequence = packetizer.sequence.wrapping_add(1);
        assert_eq!(assembler.push(&padding), Pushed::default());
        let keyframe = vec![0x10; 500];
        let pushed = packetizer
            .packets(&keyframe, 3000, false)
            .iter()
            .map(|sent| assembler.push(&parse(sent).unwrap()))
            .last()
            .unwrap();
        assert_eq!(pushed.frame.map(|frame| frame.data), Some(keyframe));
        assembler.wait_for_keyframe();
        let pushed = packetizer
            .packets(&delta, 6000, false)
            .iter()
            .map(|sent| assembler.push(&parse(sent).unwrap()))
            .last()
            .unwrap();
        assert!(
            pushed.frame.is_none() && pushed.lost,
            "the decoder missed a frame"
        );
    }

    #[test]
    fn puts_packets_back_in_order_and_asks_for_lost_ones() {
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        let held = |sequence: u16| Held {
            payload_type: VP8,
            marker: false,
            sequence,
            timestamp: 0,
            ssrc: 5,
            payload: vec![sequence as u8],
        };
        let sequences =
            |ready: Vec<Held>| -> Vec<u16> { ready.iter().map(|held| held.sequence).collect() };
        let mut reorder = Reorder::default();
        // Across the wrap: 65534, 65535, then 1 before 0.
        for sequence in [65534, 65535, 1] {
            assert_eq!(reorder.insert(held(sequence), at(0)), Arrival::New);
        }
        assert_eq!(sequences(reorder.ready(at(0)).0), [65534, 65535]);
        assert_eq!(reorder.to_ask(at(0)), [0], "asked for at once");
        assert!(reorder.to_ask(at(10)).is_empty(), "not again so soon");
        assert_eq!(reorder.insert(held(0), at(20)), Arrival::Recovered);
        assert_eq!(sequences(reorder.ready(at(20)).0), [0, 1]);
        assert_eq!(reorder.insert(held(0), at(30)), Arrival::Late);

        // 2 and 3 never come: asked for ASKS times at ASK_AGAIN cadence, then given up on.
        reorder.insert(held(4), at(100));
        for ask in 0..ASKS {
            let t = 100 + u64::from(ask) * ASK_AGAIN.as_millis() as u64;
            assert_eq!(reorder.to_ask(at(t)), [2, 3]);
        }
        let after_asks = 100 + u64::from(ASKS) * ASK_AGAIN.as_millis() as u64;
        assert!(reorder.to_ask(at(after_asks)).is_empty());
        let give_up_ms = GIVE_UP.as_millis() as u64;
        assert_eq!(reorder.ready(at(100 + give_up_ms - 1)), (vec![], 0));
        let (ready, skipped) = reorder.ready(at(100 + give_up_ms));
        assert_eq!((sequences(ready), skipped), (vec![4], 2));
        assert_eq!(
            reorder.insert(held(3), at(100 + give_up_ms + 10)),
            Arrival::Late
        );
        assert_eq!(reorder.counts(), Some((65536 + 4, 2)), "one wrap, two lost");
    }

    #[test]
    fn bounds_what_a_sender_skipping_ahead_runs_up() {
        let at = |ms: u64| std::time::Instant::now() + std::time::Duration::from_millis(ms);
        let held = |sequence: u16| Held {
            payload_type: VP8,
            marker: false,
            sequence,
            timestamp: 0,
            ssrc: 5,
            payload: vec![0],
        };
        let mut reorder = Reorder::default();
        let mut sequence = 0u16;
        for _ in 0..2000 {
            reorder.insert(held(sequence), at(0));
            sequence = sequence.wrapping_add(HELD as u16 - 1);
        }
        assert!(reorder.missing.len() <= MAX_MISSING);
        assert!(reorder.to_ask(at(0)).len() <= MAX_ASKED);
    }

    #[test]
    fn drops_a_frame_that_never_ends() {
        let mut packetizer = Packetizer::new(5, Codec::Vp8);
        let mut assembler = Assembler::new(Codec::Vp8);
        let huge = vec![0x10; MAX_FRAME + 4096];
        let last = packetizer
            .packets(&huge, 0, false)
            .iter()
            .map(|sent| assembler.push(&parse(sent).unwrap()))
            .last()
            .unwrap();
        assert_eq!(last.frame, None);
        assert!(assembler.frame.len() <= MAX_FRAME);
        let keyframe = vec![0x10; 2500];
        let last = packetizer
            .packets(&keyframe, 3000, false)
            .iter()
            .map(|sent| assembler.push(&parse(sent).unwrap()))
            .last()
            .unwrap();
        assert_eq!(last.frame.map(|frame| frame.data), Some(keyframe));
    }

    /// An AV1 element that carries on in every packet, never reaching the
    /// frame, is held to the same limit.
    #[test]
    fn drops_an_av1_element_that_never_ends() {
        let mut assembler = Assembler::new(Codec::Av1);
        let mut payload = vec![0x50, 0x32];
        payload.resize(CHUNK, 7);
        for sequence in 0..(2 * MAX_FRAME / CHUNK) as u16 {
            assembler.push(&Packet {
                payload_type: AV1,
                marker: false,
                sequence,
                timestamp: 3000,
                ssrc: 5,
                payload: &payload,
            });
            // W=1, Z and Y: the one element continues the last packet's
            // and carries on in the next.
            payload[..2].copy_from_slice(&[0xd0, 7]);
        }
        assert!(assembler.obu.len() <= MAX_FRAME);
    }

    #[test]
    fn unwraps_resent_packets() {
        let mut packetizer = Packetizer::new(5, Codec::H264);
        let frame = [&[0, 0, 0, 1, 0x41][..], &[7; 20]].concat();
        let original = packetizer.packets(&frame, 3000, false).remove(0);
        let again = packetizer.retransmit(&original, 6).unwrap();
        let resent = parse(&again).unwrap();
        assert_eq!(resent.ssrc, 6);
        let unwrapped = Held::unwrap_rtx(&resent, 5).unwrap();
        let original = parse(&original).unwrap();
        assert_eq!(unwrapped, Held::new(&original));
        let padding = Packet {
            payload: &[],
            ..resent
        };
        assert_eq!(Held::unwrap_rtx(&padding, 5), None);
    }

    #[test]
    fn writes_nacks_and_receiver_reports_that_read_back() {
        let lost = [65530, 65531, 65535, 4, 40];
        let packet = nack(1, 2, &lost);
        assert_eq!(
            packet.len(),
            12 + 2 * 4,
            "65531 to 4 ride on 65530's bitmask"
        );
        assert_eq!(nacked(&packet, 2), lost);
        assert!(nacked(&packet, 3).is_empty());
        let report = receiver_report(1, 2, (70000, 3, 25), (0x1234_5678, 655));
        assert_eq!(report.len(), 32);
        let described = &rtcp_kinds(&report)[0];
        assert_eq!(described.0, "201/1");
        assert_eq!(
            described.1,
            "from 1: ssrc 2 lost 25/256 total 3 highest 70000 jitter 0 lsr 305419896 dlsr 655"
        );
        let sent = sender_report(9, std::time::SystemTime::UNIX_EPOCH, 0, 0, 0);
        // 1970 in NTP time: 2208988800 seconds, no fraction.
        assert_eq!(sender_reports(&sent), [(9, (2_208_988_800u32 << 16))]);
    }

    #[test]
    fn packetizes_and_reassembles_h265() {
        let mut packetizer = Packetizer::new(5, Codec::H265);
        let mut assembler = Assembler::new(Codec::H265);
        // An IDR slice (type 19), its header's second byte the temporal id.
        let idr: Vec<u8> = [19 << 1, 0x01]
            .into_iter()
            .chain((0..3000u32).map(|index| (index % 251) as u8 + 1))
            .collect();
        let keyframe = [
            &[0, 0, 0, 1, 32 << 1, 0x01, 0x0c][..],
            &[0, 0, 0, 1, 33 << 1, 0x01, 0x01],
            &[0, 0, 0, 1, 34 << 1, 0x01, 0xc1],
            &[0, 0, 0, 1],
            &idr,
        ]
        .concat();
        let delta = [&[0, 0, 0, 1, 1 << 1, 0x01][..], &[7; 200]].concat();
        let mut frames = vec![];
        for (index, frame) in [&keyframe, &delta].into_iter().enumerate() {
            let sent = packetizer.packets(frame, index as u32 * 3000, false);
            if index == 0 {
                // The parameter sets alone, then the slice in three fragments.
                assert_eq!(sent.len(), 6);
                assert_eq!(
                    &sent[3][28..31],
                    &[49 << 1, 0x01, 0x80 | 19],
                    "starting the IDR slice"
                );
                assert_eq!(sent[5][30], 0x40 | 19, "ending it");
            }
            for packet in &sent {
                let packet = parse(packet).unwrap();
                assert_eq!(packet.payload_type, H265);
                frames.extend(assembler.push(&packet).frame);
            }
        }
        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].keyframe, &frames[0].data), (true, &keyframe));
        assert_eq!((frames[1].keyframe, &frames[1].data), (false, &delta));
    }

    /// An OBU of `kind` that gives its size.
    fn obu(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut obu = vec![kind << 3 | OBU_HAS_SIZE];
        write_leb128(payload.len(), &mut obu);
        obu.extend_from_slice(payload);
        obu
    }

    /// libaom's AV1 of the H264 recording, cut into temporal units at their
    /// delimiters.
    fn av1_recording() -> Vec<Vec<u8>> {
        let file = include_bytes!("../../../testing/fixtures/stream-av1.obu");
        let mut units: Vec<Vec<u8>> = vec![];
        let mut rest = &file[..];
        while let Some(&header) = rest.first() {
            let (size, used) = read_leb128(&rest[1..]).unwrap();
            let length = 1 + used + size;
            if (header >> 3) & 0x0f == OBU_TEMPORAL_DELIMITER {
                units.push(vec![]);
            }
            units.last_mut().unwrap().extend_from_slice(&rest[..length]);
            rest = &rest[length..];
        }
        units
    }

    #[test]
    fn a_complete_av1_keyframe_survives_loss_before_its_first_packet() {
        let units = av1_recording();
        let mut packetizer = Packetizer::new(5, Codec::Av1);
        let mut assembler = Assembler::new(Codec::Av1);
        for packet in packetizer.packets(&units[0], 0, true) {
            assembler.push_for_decryption(&parse(&packet).unwrap(), false);
        }
        let mut lost = packetizer.packets(&units[1], 3000, false);
        lost.pop();
        for packet in lost {
            assembler.push_for_decryption(&parse(&packet).unwrap(), false);
        }
        let sent = packetizer.packets(&units[15], 6000, true);
        assert_eq!(parse(&sent[0]).unwrap().payload[0] & 0x88, 0x08);
        let recovered = sent.iter().find_map(|packet| {
            assembler
                .push_for_decryption(&parse(packet).unwrap(), false)
                .frame
        });
        assert!(recovered.is_some_and(|frame| frame.keyframe));
    }

    #[test]
    fn recovers_av1_on_a_keyframe_without_a_new_sequence_flag() {
        let mut packetizer = Packetizer::new(5, Codec::Av1);
        let mut assembler = Assembler::new(Codec::Av1);
        let units = av1_recording();
        assembler.wait_for_keyframe();
        for (index, unit) in units.iter().enumerate() {
            let packets = packetizer.packets(unit, index as u32 * 3000, false);
            let frame = packets
                .iter()
                .find_map(|packet| {
                    assembler
                        .push_for_decryption(&parse(packet).unwrap(), false)
                        .frame
                })
                .expect("complete AV1 unit must reach decryption");
            assert!(!frame.keyframe, "the sender did not set the N bit");
            assert_eq!(
                av1_recovery_keyframe(&frame.data),
                index == 0 || index == 15
            );
        }
    }

    #[test]
    fn av1_recovery_keyframe_accepts_hidden_key_intra_only_and_reduced_still() {
        let obu = |kind: u8, payload: &[u8], sized: bool| {
            let mut out = vec![(kind << 3) | if sized { OBU_HAS_SIZE } else { 0 }];
            if sized {
                write_leb128(payload.len(), &mut out);
            }
            out.extend_from_slice(payload);
            out
        };
        // Shown KEY_FRAME (0x10).
        assert!(av1_recovery_keyframe(&obu(6, &[0x10, 0x00], false)));
        // Hidden / K-SVC base-layer KEY_FRAME (show_frame = 0 -> 0x00) followed by INTER_FRAME.
        let ksvc = [obu(6, &[0x00, 0x01], true), obu(6, &[0x30, 0x02], false)].concat();
        assert!(av1_recovery_keyframe(&ksvc));
        // Shown INTRA_ONLY_FRAME (0x50).
        assert!(av1_recovery_keyframe(&obu(6, &[0x50, 0x00], false)));
        // show_existing_frame (0x80) followed by a KEY_FRAME in the same temporal unit.
        let show_then_key = [obu(3, &[0x80], true), obu(6, &[0x10, 0x00], false)].concat();
        assert!(av1_recovery_keyframe(&show_then_key));
        // reduced_still_picture_header = 1 in OBU_SEQUENCE_HEADER (bit 3 = 0x08).
        let reduced = [obu(1, &[0x18, 0x00], true), obu(6, &[0xff], false)].concat();
        assert!(av1_recovery_keyframe(&reduced));
        // Non-recovery frames stay rejected.
        assert!(!av1_recovery_keyframe(&obu(6, &[0x30, 0x00], false))); // INTER_FRAME shown
        assert!(!av1_recovery_keyframe(&obu(6, &[0x20, 0x00], false))); // INTER_FRAME hidden
        assert!(!av1_recovery_keyframe(&obu(6, &[0x40, 0x00], false))); // INTRA_ONLY hidden
        assert!(!av1_recovery_keyframe(&obu(6, &[0x70, 0x00], false))); // SWITCH_FRAME
        assert!(!av1_recovery_keyframe(&obu(3, &[0x80], false))); // show_existing_frame only
    }

    #[test]
    fn av1_starts_clean_live_picture_checks_z_bit_and_first_obu_type() {
        // W=1, Z=0, OBU_FRAME (type 6 = 0x30).
        assert!(starts_clean_live_picture(Codec::Av1, &[0x10, 6 << 3, 0x30]));
        // W=1, Z=0, OBU_FRAME_HEADER (type 3).
        assert!(starts_clean_live_picture(Codec::Av1, &[0x10, 3 << 3, 0x30]));
        // W=2, Z=0, first element len=2, OBU_SEQUENCE_HEADER (type 1).
        assert!(starts_clean_live_picture(
            Codec::Av1,
            &[0x20, 2, 1 << 3, 0x00, 6 << 3, 0x30]
        ));
        // Z=1 continuation fragment must be rejected.
        assert!(!starts_clean_live_picture(
            Codec::Av1,
            &[0x90, 6 << 3, 0x30]
        ));
        // OBU_TILE_GROUP (type 4) is mid-picture, not a picture start.
        assert!(!starts_clean_live_picture(
            Codec::Av1,
            &[0x10, 4 << 3, 0x00]
        ));
        // Empty payload rejected.
        assert!(!starts_clean_live_picture(Codec::Av1, &[]));
    }

    #[test]
    fn h265_live_picture_accepts_encrypted_slice_byte_and_verifies_plaintext_after_decrypt() {
        // Under DAVE E2EE, H265 VCL byte 2 (first_slice_segment_in_pic_flag) is ciphertext
        // and may have its MSB cleared even for a valid single-slice P-frame.
        let encrypted_single_p = [1u8 << 1, 1, 0x00, 0xaa];
        let encrypted_fu_start_p = [49u8 << 1, 1, 0x80 | 1, 0x00, 0xbb];
        let fu_cont_p = [49u8 << 1, 1, 0x01, 0x80, 0xcc];
        assert!(starts_clean_live_picture(Codec::H265, &encrypted_single_p));
        assert!(starts_clean_live_picture(
            Codec::H265,
            &encrypted_fu_start_p
        ));
        assert!(!starts_clean_live_picture(Codec::H265, &fu_cont_p));

        // After decryption, plaintext first_slice_segment_in_pic_flag separates first vs trailing slice,
        // including for multi-slice IDR frames whose leading slice was dropped.
        let first_slice_annexb = [0, 0, 0, 1, 1 << 1, 1, 0x80, 0x11];
        let trailing_slice_annexb = [0, 0, 0, 1, 1 << 1, 1, 0x00, 0x22];
        let idr_first_slice_annexb = [0, 0, 0, 1, 19 << 1, 1, 0x80, 0x33];
        let idr_trailing_slice_annexb = [0, 0, 0, 1, 19 << 1, 1, 0x00, 0x33];
        assert!(starts_at_first_slice(Codec::H265, &first_slice_annexb));
        assert!(!starts_at_first_slice(Codec::H265, &trailing_slice_annexb));
        assert!(starts_at_first_slice(Codec::H265, &idr_first_slice_annexb));
        assert!(!starts_at_first_slice(
            Codec::H265,
            &idr_trailing_slice_annexb
        ));
    }

    #[test]
    fn h264_live_picture_accepts_encrypted_slice_byte_and_verifies_plaintext_after_decrypt() {
        // Under DAVE E2EE, H264 byte 1 (first_mb_in_slice) is ciphertext and
        // may have its MSB cleared even for a valid single-slice P-frame.
        let encrypted_single_p = [0x41u8, 0x00, 0xaa];
        let encrypted_fu_start_p = [0x5cu8, 0x80 | 1, 0x00, 0xbb];
        let fu_cont_p = [0x5cu8, 0x01, 0x80, 0xcc];
        let encrypted_stap_p = [24u8, 0, 2, 0x41, 0x00];
        assert!(starts_clean_live_picture(Codec::H264, &encrypted_single_p));
        assert!(starts_clean_live_picture(
            Codec::H264,
            &encrypted_fu_start_p
        ));
        assert!(starts_clean_live_picture(Codec::H264, &encrypted_stap_p));
        assert!(!starts_clean_live_picture(Codec::H264, &fu_cont_p));
        assert!(!starts_clean_live_picture(Codec::H264, &[0x41]));

        // After decryption, plaintext first_mb_in_slice separates first vs trailing slice,
        // including for multi-slice IDR frames whose leading slice was dropped.
        let first_slice_annexb = [0, 0, 0, 1, 0x41, 0x9a, 0x11];
        let trailing_slice_annexb = [0, 0, 0, 1, 0x41, 0x00, 0x22];
        let idr_first_slice_annexb = [0, 0, 0, 1, 0x65, 0x88, 0x33];
        let idr_trailing_slice_annexb = [0, 0, 0, 1, 0x65, 0x00, 0x33];
        assert!(starts_at_first_slice(Codec::H264, &first_slice_annexb));
        assert!(!starts_at_first_slice(Codec::H264, &trailing_slice_annexb));
        assert!(starts_at_first_slice(Codec::H264, &idr_first_slice_annexb));
        assert!(!starts_at_first_slice(
            Codec::H264,
            &idr_trailing_slice_annexb
        ));

        // AV1 zero-alloc sequence header check matches OBU_SEQUENCE_HEADER with/without TD.
        assert!(av1_has_sequence_header(&[
            0x12,
            0x00,
            (1 << 3) | OBU_HAS_SIZE,
            0x02,
            0xaa,
            0xbb
        ]));
        assert!(!av1_has_sequence_header(&[
            0x12,
            0x00,
            (6 << 3) | OBU_HAS_SIZE,
            0x01,
            0x00
        ]));
    }

    #[test]
    fn a_short_media_hold_keeps_nacks_running_and_releases_in_sequence() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let repair = Duration::from_millis(180);
        let hold = Duration::from_millis(40);
        let mut reorder = Reorder::default();
        for (seq, time) in [(10, 0), (12, 1)] {
            reorder.insert(
                Held {
                    payload_type: H265,
                    marker: true,
                    sequence: seq,
                    timestamp: 0,
                    ssrc: 7,
                    payload: vec![1],
                },
                at(time),
            );
        }
        assert_eq!(
            reorder.ready_batch(at(10), repair, false, hold),
            (vec![], 0)
        );
        assert_eq!(reorder.to_ask(at(10)), vec![11]);
        let (ready, lost) = reorder.ready_batch(at(40), repair, false, hold);
        assert_eq!(lost, 0);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].sequence, 10);
        let mut retry = ready[0].clone();
        retry.sequence = 11;
        assert_eq!(reorder.insert(retry, at(45)), Arrival::Recovered);
        assert!(
            reorder
                .ready_batch(at(45), repair, false, hold)
                .0
                .is_empty()
        );
        let (ready, lost) = reorder.ready_for_playback_with(at(45), repair);
        assert_eq!(lost, 0);
        assert_eq!(
            ready.iter().map(|p| p.sequence).collect::<Vec<_>>(),
            [11, 12]
        );
    }

    #[test]
    fn reorder_grace_fast_nack_recovery_rtt_and_jump_counts() {
        use std::time::{Duration, Instant};
        let base = Instant::now();
        let at = |ms: u64| base + Duration::from_millis(ms);
        let pkt = |seq: u16, ts: u32| Held {
            payload_type: H265,
            marker: false,
            sequence: seq,
            timestamp: ts,
            ssrc: 7,
            payload: vec![1, 2, 3],
        };
        let mut reorder = Reorder::default();
        assert!(!reorder.missing_packet(10));
        assert_eq!(reorder.insert(pkt(10, 900), at(0)), Arrival::New);
        // Single-packet gap waits for reorder_grace before NACKing.
        assert_eq!(reorder.insert(pkt(12, 900), at(1)), Arrival::New);
        assert!(reorder.missing_packet(11));
        assert!(!reorder.missing_packet(10));
        assert!(!reorder.missing_packet(13));
        assert!(
            reorder
                .to_ask_with(at(2), Duration::from_millis(50), Duration::from_millis(4))
                .is_empty()
        );
        // Once 3+ later packets arrive past seq 11 (seq 14 >= 11 + 3), fast NACK fires immediately.
        assert_eq!(reorder.insert(pkt(13, 900), at(2)), Arrival::New);
        assert_eq!(reorder.insert(pkt(14, 900), at(2)), Arrival::New);
        assert_eq!(
            reorder.to_ask_with(at(2), Duration::from_millis(50), Duration::from_millis(4)),
            vec![11]
        );
        // RTX arrives 48 ms after first NACK -> records recovery RTT sample.
        assert_eq!(reorder.insert(pkt(11, 900), at(50)), Arrival::Recovered);
        assert!(!reorder.missing_packet(11));
        assert_eq!(reorder.take_recovery_rtt(), Some(Duration::from_millis(48)));
        assert_eq!(reorder.take_recovery_rtt(), None);

        // Large forward jump resets counts and increments resyncs so caller requests an IDR.
        assert_eq!(reorder.resyncs(), 0);
        assert_eq!(reorder.insert(pkt(5000, 90_000), at(60)), Arrival::New);
        assert_eq!(reorder.counts(), Some((5000, 0)));
        assert_eq!(reorder.resyncs(), 1);

        // clear() resets counts too.
        reorder.clear();
        assert_eq!(reorder.counts(), None);
    }

    #[test]
    fn packetizes_and_reassembles_av1() {
        let mut packetizer = Packetizer::new(5, Codec::Av1);
        let mut assembler = Assembler::new(Codec::Av1);
        let units = av1_recording();
        assert_eq!(units.len(), 30);
        let mut frames = vec![];
        let mut keyframes = vec![];
        for (index, unit) in units.iter().enumerate() {
            let keyframe = obu_elements(unit)
                .unwrap()
                .iter()
                .any(|element| (element[0] >> 3) & 0x0f == OBU_SEQUENCE_HEADER);
            keyframes.push(keyframe);
            let sent = packetizer.packets(unit, index as u32 * 3000, keyframe);
            for (at, packet) in sent.iter().enumerate() {
                let packet = parse(packet).unwrap();
                assert_eq!(packet.payload_type, AV1);
                assert!(packet.payload.len() <= CHUNK);
                assert_eq!(packet.marker, at + 1 == sent.len());
                // N on a keyframe's first packet only, which starts with
                // its sequence header.
                assert_eq!(packet.payload[0] & 0x08 != 0, keyframe && at == 0);
                frames.extend(assembler.push(&packet).frame);
            }
        }
        assert_eq!(keyframes.iter().filter(|&&key| key).count(), 2);
        assert_eq!(frames.len(), 30);
        for ((frame, unit), keyframe) in frames.iter().zip(&units).zip(keyframes) {
            assert_eq!(frame.keyframe, keyframe);
            // The same OBUs, less the temporal delimiter.
            assert_eq!(obu_elements(&frame.data), obu_elements(unit));
            assert_ne!((frame.data[0] >> 3) & 0x0f, OBU_TEMPORAL_DELIMITER);
        }
    }

    /// A frame as DAVE leaves it: its last OBU without a size, running into
    /// DAVE's trailer, which goes out with it; and an element across three
    /// packets, then more than three in one packet.
    #[test]
    fn packetizes_av1_as_dave_leaves_it() {
        let mut packetizer = Packetizer::new(5, Codec::Av1);
        let mut assembler = Assembler::new(Codec::Av1);
        let tile: Vec<u8> = (0..2500u32).map(|index| (index % 251) as u8).collect();
        let last = [&[6 << 3][..], &[9; 40], b"trailer\xfa\xfa"].concat();
        let frame = [
            obu(OBU_TEMPORAL_DELIMITER, &[]),
            obu(OBU_SEQUENCE_HEADER, &[1; 11]),
            obu(6, &tile),
            obu(OBU_PADDING, &[0; 8]),
            last.clone(),
        ]
        .concat();
        let sent = packetizer.packets(&frame, 0, true);
        assert_eq!(sent.len(), 3);
        let payloads: Vec<&[u8]> = sent
            .iter()
            .map(|packet| parse(packet).unwrap().payload)
            .collect();
        // Z, Y, W and N: the sequence header and the tile's start, the
        // tile's middle alone, its end and the last OBU.
        let headers: Vec<u8> = payloads.iter().map(|payload| payload[0]).collect();
        assert_eq!(
            headers,
            [0x40 | 2 << 4 | 0x08, 0xc0 | 1 << 4, 0x80 | 2 << 4]
        );
        // Elements lose their size flag: the sequence header's is 1 << 3.
        assert_eq!(&payloads[0][1..3], &[12, OBU_SEQUENCE_HEADER << 3]);
        let mut frames = vec![];
        for packet in &sent {
            frames.extend(assembler.push(&parse(packet).unwrap()).frame);
        }
        // The last OBU stays without its size, as DAVE's decryptor needs.
        let expected = [obu(OBU_SEQUENCE_HEADER, &[1; 11]), obu(6, &tile), last].concat();
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].keyframe, &frames[0].data), (true, &expected));

        let small: Vec<u8> = (0..5).flat_map(|index| obu(6, &[index; 20])).collect();
        let sent = packetizer.packets(&small, 3000, false);
        assert_eq!(sent.len(), 1);
        assert_eq!(
            parse(&sent[0]).unwrap().payload[0],
            0,
            "five elements, each sized"
        );
        let frame = assembler.push(&parse(&sent[0]).unwrap()).frame.unwrap();
        assert!(!frame.keyframe);
        assert_eq!(obu_elements(&frame.data), obu_elements(&small));
        assert_eq!(
            frame.data.len(),
            small.len() - 1,
            "the last without its size"
        );

        // The tile's middle lost: the frame is dropped, and frames after it
        // until a keyframe.
        let sent = packetizer.packets(&obu(6, &tile), 6000, false);
        assert!(assembler.push(&parse(&sent[0]).unwrap()).frame.is_none());
        let pushed = assembler.push(&parse(&sent[2]).unwrap());
        assert_eq!((pushed.frame, pushed.lost), (None, true));
        let sent = packetizer.packets(&small, 9000, false);
        assert!(assembler.push(&parse(&sent[0]).unwrap()).frame.is_none());
    }

    #[test]
    fn sends_nothing_of_a_malformed_av1_frame() {
        let malformed: [&[u8]; 6] = [
            &[0x80, 0x00],       // the forbidden bit
            &[0x0a],             // a size flag without its size
            &[0x0a, 0x80],       // a size that never ends
            &[0x0a, 0x02, 0xaa], // a payload past the frame
            &[0x0c],             // an extension flag without the extension
            &[0x0c, 0x01],       // the extension's reserved bits
        ];
        let mut packetizer = Packetizer::new(77, Codec::Av1);
        for frame in malformed {
            assert!(
                packetizer.packets(frame, 9000, true).is_empty(),
                "{frame:?}"
            );
        }
        assert!(
            packetizer
                .packets(&vec![0; MAX_FRAME + 1], 9000, false)
                .is_empty()
        );
    }

    /// OBUs whose extensions name different temporal or spatial layers go
    /// in packets of their own; those without one go along with either.
    #[test]
    fn keeps_av1_layers_apart() {
        let mut packetizer = Packetizer::new(77, Codec::Av1);
        let layered = |id: u8| vec![6 << 3 | OBU_EXTENSION | OBU_HAS_SIZE, id << 5, 3, 1, 2, 3];
        let frame = [
            obu(OBU_SEQUENCE_HEADER, &[1; 4]),
            layered(0),
            layered(0),
            layered(1),
        ]
        .concat();
        let sent = packetizer.packets(&frame, 0, true);
        let counts: Vec<u8> = sent
            .iter()
            .map(|packet| (parse(packet).unwrap().payload[0] >> 4) & 0x03)
            .collect();
        assert_eq!(counts, [3, 1]);
    }

    #[test]
    fn retransmits_av1_with_its_rtx_payload_type() {
        let mut packetizer = Packetizer::new(5, Codec::Av1);
        let original = packetizer
            .packets(&obu(OBU_SEQUENCE_HEADER, &[0xaa]), 3000, true)
            .remove(0);
        let resent = packetizer.retransmit(&original, 6).unwrap();
        let resent = parse(&resent).unwrap();
        assert_eq!(resent.payload_type, AV1_RTX);
        let restored = Held::unwrap_rtx(&resent, 5).unwrap();
        assert_eq!((restored.payload_type, restored.timestamp), (AV1, 3000));
        assert_eq!(restored.payload, parse(&original).unwrap().payload);
    }

    #[test]
    fn reads_and_writes_leb128() {
        for value in [0, 1, 127, 128, 1100, 16383, 16384, 1 << 30] {
            let mut bytes = vec![];
            write_leb128(value, &mut bytes);
            assert_eq!(bytes.len(), leb128_size(value));
            assert_eq!(read_leb128(&bytes), Some((value, bytes.len())));
        }
        // An encoder may pad a size to more bytes than it needs.
        assert_eq!(read_leb128(&[0x85, 0x80, 0x00]), Some((5, 3)));
        assert_eq!(read_leb128(&[0x80]), None);
    }

    #[test]
    fn packetizes_and_reassembles_h264() {
        let mut packetizer = Packetizer::new(5, Codec::H264);
        let mut assembler = Assembler::new(Codec::H264);
        let idr: Vec<u8> = [0x65]
            .into_iter()
            .chain((0..3000u32).map(|index| (index % 251) as u8 + 1))
            .collect();
        let keyframe = [
            &[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f][..],
            &[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80],
            &[0, 0, 0, 1],
            &idr,
        ]
        .concat();
        let delta = [&[0, 0, 0, 1, 0x41][..], &[7; 200]].concat();
        let mut frames = vec![];
        for (index, frame) in [&keyframe, &delta].into_iter().enumerate() {
            let sent = packetizer.packets(frame, index as u32 * 3000, false);
            if index == 0 {
                // The parameter sets alone, then the slice in three fragments.
                assert_eq!(sent.len(), 5);
                assert_eq!(sent[2][28], (0x65 & 0xe0) | 28, "an FU-A indicator");
                assert_eq!(sent[2][29], 0x80 | 5, "starting an IDR slice");
                assert_eq!(sent[4][29], 0x40 | 5, "ending it");
            }
            for packet in &sent {
                let packet = parse(packet).unwrap();
                assert_eq!(packet.payload_type, H264);
                frames.extend(assembler.push(&packet).frame);
            }
        }
        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].keyframe, &frames[0].data), (true, &keyframe));
        assert_eq!((frames[1].keyframe, &frames[1].data), (false, &delta));
    }

    #[test]
    fn finds_nal_units_as_libwebrtc_does() {
        // A unit ending in a zero before a long start code keeps it; a
        // short start code works too.
        let frame = [
            0, 0, 0, 1, 0x41, 9, 0, 0, 0, 0, 1, 0x41, 8, 0, 0, 1, 0x68, 7,
        ];
        assert_eq!(
            nal_units(&frame),
            [&[0x41, 9, 0][..], &[0x41, 8], &[0x68, 7]]
        );
        assert!(nal_units(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn reassembles_h264_units() {
        let mut assembler = Assembler::new(Codec::H264);
        // An SPS and PPS together, then an IDR slice in two fragments.
        let stap = [24, 0, 2, 0x67, 1, 0, 2, 0x68, 2];
        let first = [0x7c, 0x85, 10, 11];
        let last = [0x7c, 0x45, 12];
        assert_eq!(
            assembler.push(&parse(&packet(1, 90, false, &stap)).unwrap()),
            Pushed::default()
        );
        assembler.push(&parse(&packet(2, 90, false, &first)).unwrap());
        let frame = assembler
            .push(&parse(&packet(3, 90, true, &last)).unwrap())
            .frame
            .unwrap();
        assert!(frame.keyframe);
        assert_eq!(
            frame.data,
            [
                0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 10, 11, 12
            ]
        );
        // A slice alone is a delta frame.
        let delta = assembler
            .push(&parse(&packet(4, 180, true, &[0x41, 7])).unwrap())
            .frame
            .unwrap();
        assert_eq!(
            (delta.keyframe, delta.data),
            (false, vec![0, 0, 0, 1, 0x41, 7])
        );
        assert_eq!(
            picture_loss(1, 2),
            [0x81, 206, 0, 2, 0, 0, 0, 1, 0, 0, 0, 2]
        );
    }

    #[test]
    fn sender_reports_say_when_a_timestamp_was() {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_500);
        let report = sender_report(7, at, 90_000, 12, 3400);
        assert_eq!(report.len(), 28, "a header and 20 bytes of sender info");
        assert_eq!(&report[..4], &[0x80, 200, 0, 6]);
        assert!(is_rtcp(&report));
        let word = |at: usize| u32::from_be_bytes(report[at..at + 4].try_into().unwrap());
        assert_eq!(word(4), 7);
        assert_eq!(word(8), 2_208_988_801);
        assert_eq!(word(12), 1 << 31, "half a second");
        assert_eq!((word(16), word(20), word(24)), (90_000, 12, 3400));
    }

    #[test]
    fn describes_receiver_reports_and_remb() {
        let mut report = vec![0x81, 201, 0, 7, 0, 0, 0, 1];
        for word in [55u32, (12 << 24) | 3, 70_000, 9, 0, 0] {
            report.extend_from_slice(&word.to_be_bytes());
        }
        let mut remb = vec![0x8f, 206, 0, 5, 0, 0, 0, 1, 0, 0, 0, 0];
        remb.extend_from_slice(b"REMB");
        // One SSRC, 2^2 * 250_000.
        remb.extend_from_slice(&[1, 2 << 2 | 3, 0xd0, 0x90]);
        remb.extend_from_slice(&55u32.to_be_bytes());
        let kinds = rtcp_kinds(&[report.clone(), remb.clone()].concat());
        assert_eq!(
            kinds,
            [
                (
                    "201/1".to_owned(),
                    "from 1: ssrc 55 lost 12/256 total 3 highest 70000 jitter 9 lsr 0 dlsr 0"
                        .to_owned()
                ),
                ("206/15".to_owned(), "1000000 bit/s for [55]".to_owned()),
            ]
        );
        let compound = [report, remb].concat();
        assert_eq!(bandwidth_estimate(&compound, 55), Some(1_000_000));
        assert_eq!(
            bandwidth_estimate(&compound, 56),
            None,
            "about another stream"
        );
        let built = remb_packet(1, &[55], 1_000_000);
        assert_eq!(bandwidth_estimate(&built, 55), Some(1_000_000));
        let built_15m = remb_packet(1, &[55], 15_000_000);
        assert_eq!(bandwidth_estimate(&built_15m, 55), Some(15_000_000));
    }

    #[test]
    fn retransmits_what_viewers_report_lost() {
        let mut packetizer = Packetizer::new(77, Codec::H264);
        let mut history = History::default();
        let frame = [&[0, 0, 0, 1, 0x65][..], &[9; 3000]].concat();
        let sent = packetizer.packets(&frame, 9000, false);
        for packet in &sent {
            history.remember(packet);
        }
        let first = parse(&sent[0]).unwrap().sequence;
        // A NACK for the first packet and, by its bitmask, the third.
        let mut nack = vec![0x81, 205, 0, 3, 0, 0, 0, 1];
        nack.extend_from_slice(&77u32.to_be_bytes());
        nack.extend_from_slice(&first.to_be_bytes());
        nack.extend_from_slice(&0b10u16.to_be_bytes());
        let lost = nacked(&nack, 77);
        assert_eq!(lost, [first, first.wrapping_add(2)]);
        assert!(nacked(&nack, 78).is_empty(), "about another stream");
        let again = packetizer
            .retransmit(history.get(lost[1]).unwrap(), 79)
            .unwrap();
        let original = parse(&sent[2]).unwrap();
        let resent = parse(&again).unwrap();
        assert_eq!(
            (
                resent.payload_type,
                resent.ssrc,
                resent.timestamp,
                resent.marker
            ),
            (H264_RTX, 79, 9000, original.marker)
        );
        assert_eq!(&resent.payload[..2], &lost[1].to_be_bytes());
        assert_eq!(&resent.payload[2..], original.payload);
        assert_eq!(again[21], 0xc2, "the repaired stream id, not the stream id");
        assert!(history.get(first.wrapping_sub(1)).is_none(), "never sent");
        assert!(packetizer.retransmit(&again, 79).is_none(), "not video");
    }

    #[test]
    fn finds_keyframe_requests() {
        // A receiver report, then a PLI.
        let report = [0x80, 201, 0, 1, 0, 0, 0, 1];
        let pli = [0x81, 206, 0, 2, 0, 0, 0, 1, 0, 0, 0, 2];
        assert!(!wants_keyframe(&report));
        assert!(wants_keyframe(&[&report[..], &pli[..]].concat()));
        assert!(is_rtcp(&pli) && !is_rtcp(&[0x90, VP8]));
    }

    #[test]
    fn h264_keyframe_recovers_after_pframe_tail_loss() {
        let mut assembler = Assembler::new(Codec::H264);
        assert!(
            assembler
                .push(&parse(&packet(1, 90, true, &[0x65, 1])).unwrap())
                .frame
                .is_some()
        );
        // Unfinished delta loses its tail packet (seq 3 missing).
        assert!(
            assembler
                .push(&parse(&packet(2, 180, false, &[0x41, 2])).unwrap())
                .frame
                .is_none()
        );
        // Complete H264 keyframe arrives as STAP-A (SPS + PPS) then FU-A IDR, with a gap at seq 3.
        let stap = [24, 0, 2, 0x67, 1, 0, 2, 0x68, 2];
        let first = [0x7c, 0x85, 10, 11];
        let last = [0x7c, 0x45, 12];
        assert!(
            assembler
                .push(&parse(&packet(4, 270, false, &stap)).unwrap())
                .frame
                .is_none()
        );
        assert!(
            assembler
                .push(&parse(&packet(5, 270, false, &first)).unwrap())
                .frame
                .is_none()
        );
        let recovered = assembler.push(&parse(&packet(6, 270, true, &last)).unwrap());
        let frame = recovered
            .frame
            .expect("complete H264 keyframe must recover after preceding P-frame loss");
        assert!(frame.keyframe);
        // Single-NAL IDR after loss also recovers directly.
        assert!(
            assembler
                .push(&parse(&packet(7, 360, false, &[0x41, 3])).unwrap())
                .frame
                .is_none()
        );
        let recovered2 = assembler.push(&parse(&packet(9, 450, true, &[0x65, 4])).unwrap());
        assert!(recovered2.frame.is_some_and(|f| f.keyframe));
    }

    #[test]
    fn h265_keyframe_recovers_after_pframe_tail_loss() {
        let mut packetizer = Packetizer::new(5, Codec::H265);
        let mut assembler = Assembler::new(Codec::H265);
        // Initial keyframe (VPS + IDR_W_RADL).
        let idr = [
            &[0, 0, 0, 1, 0x40, 1, 9][..],
            &[0, 0, 0, 1, 0x26, 1][..],
            &[7; 100],
        ]
        .concat();
        for pkt in packetizer.packets(&idr, 90, true) {
            assembler.push(&parse(&pkt).unwrap());
        }
        // Delta loses its last packet.
        let delta = [&[0, 0, 0, 1, 0x02, 1][..], &[5; 2500]].concat();
        let mut lost = packetizer.packets(&delta, 180, false);
        assert!(lost.len() >= 2);
        lost.pop();
        for pkt in lost {
            assembler.push(&parse(&pkt).unwrap());
        }
        // Intact H265 keyframe arrives immediately after the gap.
        let big_idr = [&[0, 0, 0, 1, 0x26, 1][..], &[8; 2500]].concat();
        let recovered = packetizer
            .packets(&big_idr, 270, true)
            .iter()
            .find_map(|pkt| assembler.push(&parse(pkt).unwrap()).frame);
        assert!(recovered.is_some_and(|f| f.keyframe));
    }

    #[test]
    fn vp8_keyframe_recovers_after_pframe_tail_loss() {
        let mut packetizer = Packetizer::new(5, Codec::Vp8);
        let mut assembler = Assembler::new(Codec::Vp8);
        let keyframe = vec![0x10; 500];
        for pkt in packetizer.packets(&keyframe, 0, true) {
            assembler.push(&parse(&pkt).unwrap());
        }
        // Delta loses its tail packet.
        let delta = vec![0x11; 2500];
        let mut lost = packetizer.packets(&delta, 3000, false);
        lost.pop();
        for pkt in lost {
            assembler.push(&parse(&pkt).unwrap());
        }
        // Complete VP8 keyframe arrives cleanly and must not be discarded by the prior gap.
        let recovered = packetizer
            .packets(&keyframe, 6000, true)
            .iter()
            .find_map(|pkt| assembler.push(&parse(pkt).unwrap()).frame);
        assert!(recovered.is_some_and(|f| f.keyframe));
    }

    #[test]
    fn reorder_resyncs_after_large_sequence_jump() {
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        let held = |sequence: u16| Held {
            payload_type: H264,
            marker: false,
            sequence,
            timestamp: 0,
            ssrc: 9,
            payload: vec![sequence as u8],
        };
        let mut reorder = Reorder::default();
        assert_eq!(reorder.insert(held(100), at(0)), Arrival::New);
        assert_eq!(reorder.ready(at(0)).0.len(), 1);

        // Jump forward by 40_000 in 16-bit space (> 32_768 looks negative to signed wrap math)
        // after >1s stall: must resync within RESYNC_PACKETS rather than dropping for 40k packets.
        let jumped_start = 100u16.wrapping_add(40_000);
        let mut accepted = false;
        for offset in 0..RESYNC_PACKETS as u16 {
            let arrival = reorder.insert(held(jumped_start.wrapping_add(offset)), at(1500));
            if offset + 1 == RESYNC_PACKETS as u16 {
                assert_eq!(arrival, Arrival::New);
                accepted = true;
            } else {
                assert_eq!(arrival, Arrival::Late);
            }
        }
        assert!(
            accepted,
            "reorder must resync after consecutive late packets post-stall"
        );
        assert_eq!(reorder.resyncs(), 1);
        assert_eq!(reorder.ready(at(1500)).0.len(), 1);
        assert_eq!(
            reorder.insert(
                held(jumped_start.wrapping_add(RESYNC_PACKETS as u16)),
                at(1510)
            ),
            Arrival::New
        );
    }

    #[test]
    fn fir_and_pipeline_reset_behave_correctly() {
        let fir = full_intra_request(11, 22, 7);
        assert_eq!(fir.len(), 20);
        assert_eq!(&fir[..4], &[0x84, 206, 0, 4]);
        assert_eq!(&fir[4..8], &11u32.to_be_bytes());
        assert_eq!(&fir[8..12], &0u32.to_be_bytes());
        assert_eq!(&fir[12..16], &22u32.to_be_bytes());
        assert_eq!(&fir[16..20], &[7, 0, 0, 0]);

        let mut assembler = Assembler::new(Codec::H264);
        let mut packetizer = Packetizer::new(22, Codec::H264);
        // Feed a partial fragment, then reset: subsequent delta frame must wait for a keyframe.
        let big = [&[0, 0, 0, 1, 0x65][..], &[9; 2500]].concat();
        let mut pkts = packetizer.packets(&big, 3000, true);
        let first = pkts.remove(0);
        assembler.push(&parse(&first).unwrap());
        assembler.reset();
        let delta = [0, 0, 0, 1, 0x41, 1, 2, 3];
        let delta_pkt = packetizer.packets(&delta, 6000, false).remove(0);
        let dropped = assembler.push(&parse(&delta_pkt).unwrap());
        assert!(dropped.frame.is_none());
        assert!(dropped.lost);

        let keyframe = [0, 0, 0, 1, 0x65, 4, 5, 6];
        let key_pkt = packetizer.packets(&keyframe, 9000, true).remove(0);
        assert!(assembler.push(&parse(&key_pkt).unwrap()).frame.is_some());
    }

    #[test]
    fn extracts_transport_sequence_extension_without_breaking_plain_parse() {
        // Packetizer includes extension ID 5 (2 bytes), ID 7, ID 11, and zero padding.
        let mut packetizer = Packetizer::new(77, Codec::H264);
        let pkts = packetizer.packets(&[0, 0, 0, 1, 0x65, 1, 2], 3000, true);
        assert_eq!(transport_sequence(&pkts[0]), Some(1));
        assert!(parse(&pkts[0]).is_some());

        // Plain Opus packet with no extensions returns None for transport_sequence and still parses.
        let opus = opus_packet(5, 10, 960, false, &[1, 2, 3]);
        assert_eq!(transport_sequence(&opus), None);
        assert_eq!(parse(&opus).unwrap().payload, &[1, 2, 3]);

        // Extension ID 5 appearing after other extensions and 0-padding bytes.
        let mut custom = vec![
            0x90,
            VP8,
            0,
            9,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            42, // RTP header with X=1
            0xbe,
            0xde,
            0,
            3, // one-byte ext, 3 words (12 bytes)
            (1 << 4) | 2,
            0xaa,
            0xbb,
            0xcc, // ID 1, len 3
            0x00,
            0x00, // zero padding
            (3 << 4),
            0x11, // ID 3, len 1
            (TRANSPORT_SEQUENCE << 4) | 1,
            0xfe,
            0xed, // ID 5, len 2 -> 0xfeed
            0x00, // trailing padding
            0xde,
            0xad, // payload
        ];
        assert_eq!(transport_sequence(&custom), Some(0xfeed));
        assert_eq!(parse(&custom).unwrap().payload, &[0xde, 0xad]);

        // Malformed ID 5 length (1 byte instead of 2) is ignored cleanly.
        custom[24] = TRANSPORT_SEQUENCE << 4;
        assert_eq!(transport_sequence(&custom), None);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct DecodedTwcc {
        sender_ssrc: u32,
        media_ssrc: u32,
        base_seq: u16,
        ref_time_64ms: i32,
        fb_pkt_count: u8,
        /// `(seq, Option<arrival_us_relative_to_epoch>)`
        statuses: Vec<(u16, Option<i64>)>,
    }

    fn decode_twcc(packet: &[u8]) -> DecodedTwcc {
        assert_eq!(packet.len() % 4, 0, "TWCC must be 32-bit aligned");
        assert!(packet.len() >= 20);
        assert_eq!(packet[0] >> 6, 2, "RTCP version 2");
        assert_eq!(packet[0] & 0x1f, 15, "TWCC FMT=15");
        assert_eq!(packet[1], 205, "RTCP PT=205");
        let length = u16::from_be_bytes([packet[2], packet[3]]);
        assert_eq!((usize::from(length) + 1) * 4, packet.len());
        let padded = packet[0] & 0x20 != 0;
        let pad_len = if padded {
            let p = usize::from(*packet.last().unwrap());
            assert!((1..=3).contains(&p), "invalid padding length {p}");
            p
        } else {
            0
        };
        let end = packet.len() - pad_len;

        let sender_ssrc = u32::from_be_bytes(packet[4..8].try_into().unwrap());
        let media_ssrc = u32::from_be_bytes(packet[8..12].try_into().unwrap());
        let base_seq = u16::from_be_bytes([packet[12], packet[13]]);
        let count = usize::from(u16::from_be_bytes([packet[14], packet[15]]));
        let raw_ref =
            (u32::from(packet[16]) << 16) | (u32::from(packet[17]) << 8) | u32::from(packet[18]);
        let ref_time_64ms = ((raw_ref << 8) as i32) >> 8;
        let fb_pkt_count = packet[19];

        let mut cursor = 20;
        let mut symbols = Vec::with_capacity(count);
        while symbols.len() < count {
            let chunk = u16::from_be_bytes([packet[cursor], packet[cursor + 1]]);
            cursor += 2;
            if chunk & 0x8000 == 0 {
                let sym = ((chunk >> 13) & 0x03) as u8;
                let run = usize::from(chunk & 0x1fff);
                for _ in 0..run {
                    if symbols.len() < count {
                        symbols.push(sym);
                    }
                }
            } else if chunk & 0x4000 == 0 {
                for bit in 0..14 {
                    if symbols.len() < count {
                        symbols.push(((chunk >> (13 - bit)) & 1) as u8);
                    }
                }
            } else {
                for slot in 0..7 {
                    if symbols.len() < count {
                        symbols.push(((chunk >> (12 - slot * 2)) & 0x03) as u8);
                    }
                }
            }
        }

        let mut cur_tick = i64::from(ref_time_64ms) * 256;
        let mut statuses = Vec::with_capacity(count);
        for (idx, sym) in symbols.into_iter().enumerate() {
            let seq = base_seq.wrapping_add(idx as u16);
            match sym {
                0 => statuses.push((seq, None)),
                1 => {
                    let delta = i64::from(packet[cursor]);
                    cursor += 1;
                    cur_tick += delta;
                    statuses.push((seq, Some(cur_tick * 250)));
                }
                2 => {
                    let delta = i64::from(i16::from_be_bytes([packet[cursor], packet[cursor + 1]]));
                    cursor += 2;
                    cur_tick += delta;
                    statuses.push((seq, Some(cur_tick * 250)));
                }
                other => panic!("unexpected TWCC status symbol {other}"),
            }
        }
        assert_eq!(
            cursor, end,
            "all delta bytes consumed exactly before padding"
        );
        DecodedTwcc {
            sender_ssrc,
            media_ssrc,
            base_seq,
            ref_time_64ms,
            fb_pkt_count,
            statuses,
        }
    }

    #[test]
    fn twcc_feedback_roundtrip_handles_order_gaps_wrap_negative_and_large_deltas() {
        let epoch = std::time::Instant::now();
        let at_us = |us: u64| epoch + std::time::Duration::from_micros(us);
        let mut twcc = TwccFeedback::new(epoch);

        // No packets recorded -> no feedback emitted.
        assert!(twcc.build_feedback(10, 20, at_us(100_000)).is_none());

        // 1) In-order run of 12 packets -> RLE chunk, exact 250us deltas, 32-bit alignment.
        for i in 0..12u16 {
            twcc.record(100 + i, at_us(10_000 + u64::from(i) * 2_000));
        }
        let fb0 = twcc
            .build_feedback(10, 20, at_us(40_000))
            .expect("first feedback");
        let d0 = decode_twcc(&fb0);
        assert_eq!(
            (d0.sender_ssrc, d0.media_ssrc, d0.base_seq, d0.fb_pkt_count),
            (10, 20, 100, 0)
        );
        assert_eq!(d0.statuses.len(), 12);
        for i in 0..12u16 {
            assert_eq!(
                d0.statuses[usize::from(i)],
                (100 + i, Some(10_000 + i64::from(i) * 2_000))
            );
        }
        // Calling again with no new ID 5 packets emits nothing.
        assert!(twcc.build_feedback(10, 20, at_us(140_000)).is_none());

        // 2) u16 wrap-around (65534 -> 2), missing packet (0), negative delta (reordering),
        //    and large positive delta (>= 64 ms = 256 * 250us).
        let mut wrap_twcc = TwccFeedback::new(epoch);
        wrap_twcc.record(65534, at_us(100_000));
        wrap_twcc.record(65535, at_us(105_000)); // +5 ms (small)
        // seq 0 missing!
        wrap_twcc.record(1, at_us(102_000)); // -3 ms relative to 65535 (negative 2-byte delta!)
        wrap_twcc.record(2, at_us(222_000)); // +120 ms relative to 1 (large 2-byte delta!)
        let fb_wrap = wrap_twcc
            .build_feedback(7, 88, at_us(230_000))
            .expect("wrap feedback");
        let dw = decode_twcc(&fb_wrap);
        assert_eq!(dw.base_seq, 65534);
        assert_eq!(dw.fb_pkt_count, 0);
        assert_eq!(
            dw.statuses,
            vec![
                (65534, Some(100_000)),
                (65535, Some(105_000)),
                (0, None),
                (1, Some(102_000)),
                (2, Some(222_000)),
            ]
        );

        // 3) History older than 1 s is pruned cleanly.
        let mut stale_twcc = TwccFeedback::new(epoch);
        stale_twcc.record(50, at_us(1_000));
        assert!(stale_twcc.build_feedback(7, 88, at_us(1_500_000)).is_none());
    }

    #[test]
    fn h264_and_h265_aud_before_pframe_never_clears_damage_or_waiting() {
        // --- H264 ---
        let mut h264 = Assembler::new(Codec::H264);
        assert!(
            h264.push(&parse(&packet(1, 90, true, &[0x65, 1])).unwrap())
                .frame
                .is_some()
        );
        // Unfinished delta loses seq 3 -> assembler enters damaged/waiting.
        assert!(
            h264.push(&parse(&packet(2, 180, false, &[0x41, 2])).unwrap())
                .frame
                .is_none()
        );
        // Single-NAL AUD (NAL 9) + P-slice (NAL 1) after gap must NOT pass.
        let aud_h264 = [0x09, 0x10];
        let p_h264 = [0x41, 0x9a, 0x01];
        assert!(!starts_clean_keyframe(Codec::H264, &aud_h264));
        assert!(
            h264.push(&parse(&packet(4, 270, false, &aud_h264)).unwrap())
                .frame
                .is_none()
        );
        let p_after_aud = h264.push(&parse(&packet(5, 270, true, &p_h264)).unwrap());
        assert!(p_after_aud.frame.is_none() && p_after_aud.lost);
        assert!(h264.is_waiting());

        // STAP-A aggregating [AUD (9), P-slice (1)] must NOT count as a clean keyframe.
        let stap_aud_p = [24, 0, 2, 0x09, 0x10, 0, 3, 0x41, 0x9a, 0x02];
        assert!(!starts_clean_keyframe(Codec::H264, &stap_aud_p));
        let pushed_stap_p = h264.push(&parse(&packet(7, 360, true, &stap_aud_p)).unwrap());
        assert!(pushed_stap_p.frame.is_none() && pushed_stap_p.lost);
        assert!(h264.is_waiting());

        // Standalone AUD (9) followed by SPS+PPS and IDR recovers cleanly after a gap.
        let stap_sps_pps = [24, 0, 2, 0x67, 1, 0, 2, 0x68, 2];
        assert!(
            h264.push(&parse(&packet(9, 450, false, &aud_h264)).unwrap())
                .frame
                .is_none()
        );
        assert!(
            h264.push(&parse(&packet(10, 450, false, &stap_sps_pps)).unwrap())
                .frame
                .is_none()
        );
        let recovered = h264.push(&parse(&packet(11, 450, true, &[0x65, 9])).unwrap());
        assert!(recovered.frame.is_some_and(|f| f.keyframe));
        assert!(!h264.is_waiting());

        // STAP-A aggregating [AUD (9), SPS (7), PPS (8), IDR (5)] also recovers cleanly.
        let stap_aud_idr = [
            24, 0, 2, 0x09, 0x10, 0, 2, 0x67, 1, 0, 2, 0x68, 2, 0, 2, 0x65, 7,
        ];
        assert!(starts_clean_keyframe(Codec::H264, &stap_aud_idr));
        let recovered2 = h264.push(&parse(&packet(13, 540, true, &stap_aud_idr)).unwrap());
        assert!(recovered2.frame.is_some_and(|f| f.keyframe));

        // --- H265 ---
        let mut h265 = Assembler::new(Codec::H265);
        let h265_idr = [38u8, 1, 0xaa]; // NAL type 19 (IDR_W_RADL): (19 << 1) = 38
        let h265_aud = [35u8 << 1, 1, 0x50]; // NAL type 35 (AUD)
        let h265_p = [1u8 << 1, 1, 0xbb]; // NAL type 1 (TRAIL_R)
        assert!(
            h265.push(&parse(&packet(1, 90, true, &h265_idr)).unwrap())
                .frame
                .is_some()
        );
        assert!(
            h265.push(&parse(&packet(2, 180, false, &h265_p)).unwrap())
                .frame
                .is_none()
        );
        assert!(!starts_clean_keyframe(Codec::H265, &h265_aud));
        assert!(
            h265.push(&parse(&packet(4, 270, false, &h265_aud)).unwrap())
                .frame
                .is_none()
        );
        let h265_p_after_aud = h265.push(&parse(&packet(5, 270, true, &h265_p)).unwrap());
        assert!(h265_p_after_aud.frame.is_none() && h265_p_after_aud.lost);
        assert!(h265.is_waiting());

        // H265 AP aggregating [AUD (35), TRAIL_R (1)] must NOT count as clean keyframe.
        let ap_aud_p = [
            48u8 << 1,
            1,
            0,
            3,
            35u8 << 1,
            1,
            0x50,
            0,
            3,
            1u8 << 1,
            1,
            0xcc,
        ];
        assert!(!starts_clean_keyframe(Codec::H265, &ap_aud_p));
        let pushed_ap_p = h265.push(&parse(&packet(7, 360, true, &ap_aud_p)).unwrap());
        assert!(pushed_ap_p.frame.is_none() && pushed_ap_p.lost);

        // H265 AP aggregating [AUD (35), VPS (32), IDR (19)] recovers cleanly after gap.
        let ap_aud_idr = [
            48u8 << 1,
            1,
            0,
            3,
            35u8 << 1,
            1,
            0x50,
            0,
            3,
            32u8 << 1,
            1,
            0x11,
            0,
            3,
            19u8 << 1,
            1,
            0xdd,
        ];
        assert!(starts_clean_keyframe(Codec::H265, &ap_aud_idr));
        let recovered_h265 = h265.push(&parse(&packet(9, 450, true, &ap_aud_idr)).unwrap());
        assert!(recovered_h265.frame.is_some_and(|f| f.keyframe));
        assert!(!h265.is_waiting());
    }

    #[test]
    fn reorder_resyncs_quickly_after_sequence_jump_without_1s_freeze() {
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        let held = |sequence: u16| Held {
            payload_type: H264,
            marker: false,
            sequence,
            timestamp: 0,
            ssrc: 9,
            payload: vec![sequence as u8],
        };
        let mut reorder = Reorder::default();
        assert_eq!(reorder.insert(held(500), at(0)), Arrival::New);
        assert_eq!(reorder.ready(at(0)).0.len(), 1);

        // Short late burst before RESYNC_AFTER must NOT falsely resync.
        let jumped = 500u16.wrapping_add(40_000);
        for offset in 0..RESYNC_PACKETS as u16 {
            assert_eq!(
                reorder.insert(held(jumped.wrapping_add(offset)), at(50)),
                Arrival::Late
            );
        }
        assert_eq!(reorder.resyncs(), 0);

        // Once RESYNC_AFTER (150ms, well below 1s) passes, the jump resyncs cleanly.
        assert!(RESYNC_AFTER < std::time::Duration::from_millis(500));
        assert_eq!(
            reorder.insert(
                held(jumped.wrapping_add(RESYNC_PACKETS as u16)),
                at(RESYNC_AFTER.as_millis() as u64)
            ),
            Arrival::New
        );
        assert_eq!(reorder.resyncs(), 1);
    }

    #[test]
    fn h265_fu_tracks_start_and_end_across_prefix_nals_and_classifies_rasl() {
        let packet = |sequence: u16, timestamp: u32, marker: bool, payload: &[u8]| {
            let mut raw = vec![
                0x80,
                H265 | if marker { 0x80 } else { 0 },
                (sequence >> 8) as u8,
                sequence as u8,
                (timestamp >> 24) as u8,
                (timestamp >> 16) as u8,
                (timestamp >> 8) as u8,
                timestamp as u8,
                0,
                0,
                0,
                9,
            ];
            raw.extend_from_slice(payload);
            raw
        };

        let mut asm = Assembler::new(Codec::H265);
        // Prime assembler out of waiting state with a clean IDR.
        let idr = [19u8 << 1, 1, 0xaa];
        let first = asm.push(&parse(&packet(1, 100, true, &idr)).unwrap());
        assert!(first.frame.is_some_and(|f| f.keyframe));

        // 1. Prefix VPS (32) followed by an FU continuation (S=0, E=1) without S=1:
        //    `self.frame` is already non-empty, yet this MUST be marked damaged.
        let vps = [32u8 << 1, 1, 0x11];
        let fu_cont_only = [49u8 << 1, 1, 0x40 | 1, 0xde, 0xad];
        assert!(
            asm.push(&parse(&packet(2, 200, false, &vps)).unwrap())
                .frame
                .is_none()
        );
        let damaged = asm.push(&parse(&packet(3, 200, true, &fu_cont_only)).unwrap());
        assert!(damaged.frame.is_none() && damaged.lost);

        // 2. Clean recovery: VPS + valid 3-part FU (S=1, mid, E=1) for CRA (21).
        let fu_s = [49u8 << 1, 1, 0x80 | 21, 0x01, 0x02];
        let fu_m = [49u8 << 1, 1, 21, 0x03, 0x04];
        let fu_e = [49u8 << 1, 1, 0x40 | 21, 0x05, 0x06];
        assert!(
            asm.push(&parse(&packet(4, 300, false, &vps)).unwrap())
                .frame
                .is_none()
        );
        assert!(
            asm.push(&parse(&packet(5, 300, false, &fu_s)).unwrap())
                .frame
                .is_none()
        );
        assert!(
            asm.push(&parse(&packet(6, 300, false, &fu_m)).unwrap())
                .frame
                .is_none()
        );
        let ok = asm.push(&parse(&packet(7, 300, true, &fu_e)).unwrap());
        let assembled = ok.frame.expect("complete prefix + FU CRA should assemble");
        assert!(assembled.keyframe);
        assert!(!ok.lost);

        // 3. FU started with S=1 whose RTP marker arrives without E=1 must be rejected.
        let fu_unclosed = [49u8 << 1, 1, 0x80 | 1, 0xaa, 0xbb];
        let unclosed = asm.push(&parse(&packet(8, 400, true, &fu_unclosed)).unwrap());
        assert!(unclosed.frame.is_none() && unclosed.lost);

        // 4. Open-GOP RASL / non-reference classification.
        let rasl_r = [0, 0, 0, 1, 9 << 1, 1, 0x10];
        let rasl_n = [0, 0, 0, 1, 35 << 1, 1, 0x50, 0, 0, 0, 1, 8 << 1, 1, 0x20];
        let trail_n = [0, 0, 0, 1, 0 << 1, 1, 0x30];
        let trail_r = [0, 0, 0, 1, 1 << 1, 1, 0x40];
        let cra = [0, 0, 0, 1, 21 << 1, 1, 0x50];
        assert!(h265_non_ref_or_rasl(&rasl_r));
        assert!(h265_non_ref_or_rasl(&rasl_n));
        assert!(h265_non_ref_or_rasl(&trail_n));
        assert!(!h265_non_ref_or_rasl(&trail_r));
        assert!(!h265_non_ref_or_rasl(&cra));
    }

    #[test]
    fn h264_fu_a_tracks_start_and_end_across_prefix_nals_and_classifies_non_ref() {
        let mut asm = Assembler::new(Codec::H264);
        let packet = |seq: u16, ts: u32, marker: bool, payload: &[u8]| {
            let mut raw = vec![0x80, H264 | if marker { 0x80 } else { 0 }];
            raw.extend_from_slice(&seq.to_be_bytes());
            raw.extend_from_slice(&ts.to_be_bytes());
            raw.extend_from_slice(&7u32.to_be_bytes());
            raw.extend_from_slice(payload);
            raw
        };
        // Seed with a clean IDR keyframe.
        assert!(
            asm.push(&parse(&packet(1, 100, true, &[0x65, 1])).unwrap())
                .frame
                .is_some()
        );
        // 1. STAP-A (SPS+PPS) followed by FU-A continuation WITHOUT S=1 must be rejected as damaged.
        let stap_sps_pps = [24, 0, 2, 0x67, 1, 0, 2, 0x68, 2];
        let fu_cont_only = [0x7c, 0x45, 0xaa, 0xbb]; // indicator=28, E=1, S=0
        assert!(
            asm.push(&parse(&packet(2, 200, false, &stap_sps_pps)).unwrap())
                .frame
                .is_none()
        );
        let damaged = asm.push(&parse(&packet(3, 200, true, &fu_cont_only)).unwrap());
        assert!(damaged.frame.is_none() && damaged.lost);

        // 2. Clean recovery: STAP-A + valid 3-part FU-A (S=1, mid, E=1) for IDR (5).
        let fu_s = [0x7c, 0x85, 0x01, 0x02];
        let fu_m = [0x7c, 0x05, 0x03, 0x04];
        let fu_e = [0x7c, 0x45, 0x05, 0x06];
        assert!(
            asm.push(&parse(&packet(4, 300, false, &stap_sps_pps)).unwrap())
                .frame
                .is_none()
        );
        assert!(
            asm.push(&parse(&packet(5, 300, false, &fu_s)).unwrap())
                .frame
                .is_none()
        );
        assert!(
            asm.push(&parse(&packet(6, 300, false, &fu_m)).unwrap())
                .frame
                .is_none()
        );
        let ok = asm.push(&parse(&packet(7, 300, true, &fu_e)).unwrap());
        let assembled = ok
            .frame
            .expect("complete prefix + FU-A IDR should assemble");
        assert!(assembled.keyframe);
        assert!(!ok.lost);

        // 3. FU-A started with S=1 whose RTP marker arrives without E=1 must be rejected.
        let fu_unclosed = [0x5c, 0x81, 0xaa, 0xbb];
        let unclosed = asm.push(&parse(&packet(8, 400, true, &fu_unclosed)).unwrap());
        assert!(unclosed.frame.is_none() && unclosed.lost);

        // 4. Non-reference temporal-layer H264 slice classification (nal_ref_idc == 0).
        let non_ref = [0, 0, 0, 1, 0x01, 0x9a, 0x10];
        let aud_plus_non_ref = [0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x01, 0x9a, 0x20];
        let ref_p = [0, 0, 0, 1, 0x41, 0x9a, 0x30];
        let idr = [0, 0, 0, 1, 0x65, 0x88, 0x40];
        let aud_only = [0, 0, 0, 1, 0x09, 0x10];
        assert!(h264_non_ref_slice(&non_ref));
        assert!(h264_non_ref_slice(&aud_plus_non_ref));
        assert!(!h264_non_ref_slice(&ref_p));
        assert!(!h264_non_ref_slice(&idr));
        assert!(!h264_non_ref_slice(&aud_only));
    }

    #[test]
    fn twcc_feedback_covers_large_60fps_keyframe_burst_without_truncating() {
        let epoch = std::time::Instant::now();
        let mut twcc = TwccFeedback::new(epoch);
        for seq in 0u16..380 {
            twcc.record(
                seq,
                epoch + std::time::Duration::from_micros(u64::from(seq) * 100),
            );
        }
        let fb = twcc
            .build_feedback(11, 22, epoch + std::time::Duration::from_millis(50))
            .expect("twcc feedback");
        let decoded = decode_twcc(&fb);
        assert_eq!(decoded.base_seq, 0);
        assert_eq!(decoded.statuses.len(), 380);
        assert!(decoded.statuses.iter().all(|s| s.1.is_some()));
    }

    #[test]
    fn av1_starts_clean_live_picture_rejects_huge_leb128_without_overflow() {
        // Aggregation header: Z=0, W=0 (OBU size preceded by LEB128).
        // 5-byte LEB128 encoding u32::MAX (0xffff_ffff) would overflow `used + size` on 32-bit.
        let max_u32_leb = [0x00, 0xff, 0xff, 0xff, 0xff, 0x0f, 0x08];
        assert!(!starts_clean_live_picture(Codec::Av1, &max_u32_leb));
        // 8-byte LEB128 max value (2^56 - 1).
        let max_u56_leb = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f, 0x08];
        assert!(!starts_clean_live_picture(Codec::Av1, &max_u56_leb));
    }

    #[test]
    fn av1_post_gap_recovery_frame_without_n_flag_reaches_decryption() {
        let make = |seq: u16, ts: u32, marker: bool, payload: &[u8]| {
            let mut pkt = vec![0x80, if marker { AV1 | 0x80 } else { AV1 }];
            pkt.extend_from_slice(&seq.to_be_bytes());
            pkt.extend_from_slice(&ts.to_be_bytes());
            pkt.extend_from_slice(&42u32.to_be_bytes());
            pkt.extend_from_slice(payload);
            pkt
        };
        let mut asm = Assembler::new(Codec::Av1);
        // Prime assembler with packet seq=10, then skip seq=11 (gap).
        let first = make(10, 100, true, &[0x18, 0x08, 0x01, 0x02]);
        let _ = asm.push_for_decryption(&parse(&first).unwrap(), false);
        // Intact post-gap AV1 recovery frame with Z=0, W=1, N=0 (agg=0x10) carrying OBU_FRAME (type 6 = 0x30).
        let recovery = make(12, 200, true, &[0x10, 0x30, 0x00, 0x00]);
        let pushed = asm.push_for_decryption(&parse(&recovery).unwrap(), false);
        assert!(
            pushed.frame.is_some(),
            "post-gap AV1 recovery frame with N=0 must not be discarded before decryption"
        );
    }
}

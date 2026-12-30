//! RTP parsing, shared MPEG-TS 188-byte packet helper, camera AES-128-CBC PES decryption, and Annex-B priming.
use super::{ByteQueueWriter, QueuePush, WfdControl};
use aes::{
    Aes128,
    cipher::{BlockCipherDecrypt, KeyInit},
};
use anyhow::{Context, Result, ensure};
use hyperclix_core::{CameraCodec, CameraFeed};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(super) const CAMERA_WFD_PROTECTION: &str = "4 1 0 1 1 1 0 0";
pub(crate) const TS_SYNC: u8 = 0x47;
pub(crate) const TS_PACKET_LEN: usize = 188;
const MAX_PES_BYTES: usize = 4 * 1024 * 1024;

/// Parsed payload-bearing 188-byte MPEG-TS packet.
pub(crate) struct TsPacket<'a> {
    pub(crate) pid: u16,
    pub(crate) pusi: bool,
    pub(crate) continuity: u8,
    pub(crate) payload: &'a [u8],
}

pub(crate) enum TsPacketError {
    BadSync,
    DamagedPid(u16),
}

/// Parse one 188-byte MPEG-TS packet. Returns `Ok(None)` for valid packets carrying no payload.
pub(crate) fn parse_ts_packet(
    packet: &[u8; TS_PACKET_LEN],
) -> std::result::Result<Option<TsPacket<'_>>, TsPacketError> {
    if packet[0] != TS_SYNC {
        return Err(TsPacketError::BadSync);
    }
    let pid = (((packet[1] & 0x1F) as u16) << 8) | packet[2] as u16;
    if packet[1] & 0x80 != 0 {
        return Err(TsPacketError::DamagedPid(pid));
    }
    if packet[3] & 0x10 == 0 {
        return Ok(None);
    }
    let offset = if packet[3] & 0x20 != 0 {
        5 + packet[4] as usize
    } else {
        4
    };
    if offset > TS_PACKET_LEN {
        return Err(TsPacketError::DamagedPid(pid));
    }
    Ok(Some(TsPacket {
        pid,
        pusi: packet[1] & 0x40 != 0,
        continuity: packet[3] & 0x0F,
        payload: &packet[offset..],
    }))
}

/// Feed arbitrary byte chunks through an alignment buffer, invoking `on_packet` per 188-byte TS packet.
pub(crate) fn feed_ts_packets(
    pending: &mut Vec<u8>,
    data: &[u8],
    mut on_packet: impl FnMut(&[u8; TS_PACKET_LEN]),
) {
    if pending.is_empty() && data.len().is_multiple_of(TS_PACKET_LEN) {
        for packet in data.as_chunks::<TS_PACKET_LEN>().0 {
            on_packet(packet);
        }
        return;
    }
    pending.extend_from_slice(data);
    let aligned = (pending.len() / TS_PACKET_LEN) * TS_PACKET_LEN;
    for packet in pending[..aligned].as_chunks::<TS_PACKET_LEN>().0 {
        on_packet(packet);
    }
    pending.drain(..aligned);
}

/// Extract the RFC 3550 RTP payload slice, handling CSRC, extension headers, and padding.
pub(crate) fn rtp_payload(packet: &[u8]) -> Result<&[u8]> {
    ensure!(
        packet.len() >= 12 && packet[0] >> 6 == 2,
        "invalid RTP header"
    );
    let mut offset = 12 + (packet[0] & 0x0f) as usize * 4;
    if packet[0] & 0x10 != 0 {
        ensure!(packet.len() >= offset + 4, "truncated RTP extension");
        offset += 4 + u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize * 4;
    }
    let padding = if packet[0] & 0x20 != 0 {
        *packet.last().unwrap() as usize
    } else {
        0
    };
    ensure!(
        offset + padding <= packet.len(),
        "invalid RTP payload length"
    );
    Ok(&packet[offset..packet.len() - padding])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RtpOrder {
    InOrder,
    Gap(u64),
    Late,
}

#[derive(Default)]
struct RtpSequence {
    source: Option<(u32, u16)>,
}

impl RtpSequence {
    fn observe(&mut self, packet: &[u8]) -> RtpOrder {
        let ssrc = u32::from_be_bytes(packet[8..12].try_into().unwrap());
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        if let Some((previous_source, next)) = self.source
            && previous_source == ssrc
        {
            let gap = sequence.wrapping_sub(next);
            if gap >= 0x8000 {
                return RtpOrder::Late;
            }
            self.source = Some((ssrc, sequence.wrapping_add(1)));
            return if gap == 0 {
                RtpOrder::InOrder
            } else {
                RtpOrder::Gap(u64::from(gap))
            };
        }
        self.source = Some((ssrc, sequence.wrapping_add(1)));
        RtpOrder::InOrder
    }
}

/// Pure-Rust AES-128-CBC decryption without padding; preserves any short unencrypted tail.
fn aes_128_cbc_decrypt_nopad(
    key: &[u8; 16],
    iv: &[u8; 16],
    payload: &[u8],
    encrypted_bytes: usize,
) -> Vec<u8> {
    let mut length = payload.len() & !15;
    if encrypted_bytes > 0 {
        length = length.min(encrypted_bytes);
    }
    let cipher = Aes128::new(key.into());
    let mut prev = *iv;
    let mut plain = Vec::with_capacity(payload.len());
    for chunk in payload[..length].as_chunks::<16>().0 {
        let mut block = aes::Block::from(*chunk);
        cipher.decrypt_block(&mut block);
        for (b, p) in block.iter_mut().zip(prev.iter()) {
            *b ^= *p;
        }
        plain.extend_from_slice(&block);
        prev = *chunk;
    }
    plain.extend_from_slice(&payload[length..]);
    plain
}

/// Camera PES protection: 16-byte private IV in PES header, AES-128-CBC full blocks, clear tail.
fn decrypt_camera_pes(pes: &[u8], key: &[u8; 16], encrypted_bytes: usize) -> Result<Vec<u8>> {
    ensure!(
        pes.len() >= 9 && pes[..3] == [0, 0, 1] && (0xe0..=0xef).contains(&pes[3]),
        "expected camera video PES"
    );
    let end = 9 + pes[8] as usize;
    ensure!(pes.len() >= end, "truncated camera PES header");
    let flags = pes[7];
    let mut offset = 9 + match flags >> 6 {
        3 => 10,
        2 => 5,
        _ => 0,
    };
    for (bit, size) in [(5, 6), (4, 3), (3, 1), (2, 1), (1, 2)] {
        if flags & (1 << bit) != 0 {
            offset += size;
        }
    }
    ensure!(
        flags & 1 != 0 && offset + 17 <= end && pes[offset] & 0x80 != 0,
        "camera PES missing private AES IV"
    );
    ensure!(
        encrypted_bytes.is_multiple_of(16),
        "camera encrypted data length is not block aligned"
    );
    let iv: [u8; 16] = pes[offset + 1..offset + 17].try_into()?;
    Ok(aes_128_cbc_decrypt_nopad(
        key,
        &iv,
        &pes[end..],
        encrypted_bytes,
    ))
}

/// Reassembles encrypted video PES packets from MPEG-TS, discarding damaged packets gracefully.
struct PreviewTsDecoder {
    key: Zeroizing<[u8; 16]>,
    encrypted_bytes: usize,
    pending: Vec<u8>,
    pes: HashMap<u16, Vec<u8>>,
    continuity: HashMap<u16, u8>,
    discarded_pes: u64,
}

impl PreviewTsDecoder {
    fn new(key: Zeroizing<[u8; 16]>, encrypted_bytes: usize) -> Self {
        Self {
            key,
            encrypted_bytes,
            pending: Vec::new(),
            pes: HashMap::new(),
            continuity: HashMap::new(),
            discarded_pes: 0,
        }
    }

    fn finish_pid(
        pes_map: &mut HashMap<u16, Vec<u8>>,
        key: &[u8; 16],
        encrypted_bytes: usize,
        pid: u16,
    ) -> Result<Vec<u8>> {
        let mut data = pes_map.remove(&pid).context("missing camera PES")?;
        ensure!(data.len() >= 6, "truncated camera PES header");
        let size = u16::from_be_bytes(data[4..6].try_into()?) as usize;
        if size != 0 {
            ensure!(data.len() >= size + 6, "truncated camera PES");
            data.truncate(size + 6);
        }
        decrypt_camera_pes(&data, key, encrypted_bytes)
    }

    fn feed(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        let mut result = Vec::new();
        let key = &*self.key;
        let encrypted_bytes = self.encrypted_bytes;
        let pes_map = &mut self.pes;
        let continuity = &mut self.continuity;
        let discarded = &mut self.discarded_pes;

        feed_ts_packets(&mut self.pending, data, |packet| {
            let ts = match parse_ts_packet(packet) {
                Ok(Some(ts)) => ts,
                Ok(None) => return,
                Err(TsPacketError::DamagedPid(pid)) => {
                    if pes_map.remove(&pid).is_some() {
                        *discarded += 1;
                    }
                    continuity.remove(&pid);
                    return;
                }
                Err(TsPacketError::BadSync) => {
                    *discarded += pes_map.len() as u64;
                    pes_map.clear();
                    continuity.clear();
                    return;
                }
            };
            if let Some(previous) = continuity.get_mut(&ts.pid) {
                if ts.continuity != (*previous + 1) & 0x0F && pes_map.remove(&ts.pid).is_some() {
                    *discarded += 1;
                }
                *previous = ts.continuity;
            }
            if ts.pusi {
                if pes_map.contains_key(&ts.pid) {
                    match Self::finish_pid(pes_map, key, encrypted_bytes, ts.pid) {
                        Ok(plain) => result.push(plain),
                        Err(err) => {
                            *discarded += 1;
                            tracing::warn!(pid = ts.pid, "discarding damaged camera PES: {err:#}");
                        }
                    }
                }
                if ts.payload.len() >= 6
                    && ts.payload[..3] == [0, 0, 1]
                    && (0xe0..=0xef).contains(&ts.payload[3])
                {
                    pes_map.insert(ts.pid, Vec::new());
                } else {
                    continuity.remove(&ts.pid);
                    return;
                }
            }
            if let Some(pes) = pes_map.get_mut(&ts.pid) {
                continuity.insert(ts.pid, ts.continuity);
                pes.extend_from_slice(ts.payload);
                if pes.len() > MAX_PES_BYTES {
                    pes_map.remove(&ts.pid);
                    continuity.remove(&ts.pid);
                    *discarded += 1;
                    return;
                }
                if pes.len() >= 6 {
                    let size = u16::from_be_bytes([pes[4], pes[5]]) as usize;
                    if size != 0 && pes.len() >= size + 6 {
                        match Self::finish_pid(pes_map, key, encrypted_bytes, ts.pid) {
                            Ok(plain) => result.push(plain),
                            Err(err) => {
                                *discarded += 1;
                                tracing::warn!(
                                    pid = ts.pid,
                                    "discarding damaged camera PES: {err:#}"
                                );
                            }
                        }
                    }
                }
            }
        });
        result
    }
}

fn has_video_parameter_set(es: &[u8], codec: CameraCodec) -> bool {
    let mut i = 0usize;
    while i + 3 < es.len() {
        let code_len = if es[i] == 0 && es[i + 1] == 0 {
            if es[i + 2] == 1 {
                3
            } else if i + 4 < es.len() && es[i + 2] == 0 && es[i + 3] == 1 {
                4
            } else {
                0
            }
        } else {
            0
        };
        if code_len != 0 {
            if let Some(&h) = es.get(i + code_len) {
                let matched = match codec {
                    CameraCodec::H264 => (h & 0x1f) == 7,
                    CameraCodec::H265 => matches!((h >> 1) & 0x3f, 32 | 33),
                };
                if matched {
                    return true;
                }
            }
            i += code_len + 1;
        } else {
            i += 1;
        }
    }
    false
}

pub(super) struct RtpStreamProcessor {
    camera: Option<PreviewTsDecoder>,
    camera_codec: CameraCodec,
    camera_primed: bool,
    camera_started_at: Instant,
    camera_skipped_chunks: u32,
    first_rtp_logged: bool,
    dropped_non_ts_logged: bool,
    control: Arc<WfdControl>,
    writer: ByteQueueWriter,
    sequence: RtpSequence,
}

impl RtpStreamProcessor {
    pub(super) fn new(
        camera: Option<&CameraFeed>,
        control: Arc<WfdControl>,
        writer: ByteQueueWriter,
    ) -> Self {
        Self {
            camera: camera.map(|feed| PreviewTsDecoder::new(feed.key.clone(), 0)),
            camera_codec: camera.map_or(CameraCodec::H264, |feed| feed.codec),
            camera_primed: camera.is_none(),
            camera_started_at: Instant::now(),
            camera_skipped_chunks: 0,
            first_rtp_logged: false,
            dropped_non_ts_logged: false,
            control,
            writer,
            sequence: RtpSequence::default(),
        }
    }

    pub(super) fn received_any(&self) -> bool {
        self.first_rtp_logged
    }

    fn push_chunk(&self, chunk: Vec<u8>) -> bool {
        match self.writer.push(chunk) {
            QueuePush::Pushed => true,
            QueuePush::DroppedStale(dropped_bytes) => {
                self.control.note_discontinuity(&format!(
                    "WFD queue overflow ({dropped_bytes} stale bytes dropped)"
                ));
                true
            }
            QueuePush::Closed => false,
        }
    }

    /// Returns `Ok(false)` when the downstream decoder queue has closed.
    pub(super) fn handle_packet(&mut self, packet: &[u8], payload: &[u8]) -> Result<bool> {
        match self.sequence.observe(packet) {
            RtpOrder::InOrder => {}
            RtpOrder::Gap(gap) => {
                self.control
                    .note_discontinuity(&format!("RTP sequence gap ({gap} packets lost)"));
            }
            RtpOrder::Late => {
                // Drop late/duplicate out-of-order packets instead of injecting them backwards
                // into the MPEG-TS stream and breaking PES framing.
                return Ok(true);
            }
        }
        if !self.first_rtp_logged {
            self.first_rtp_logged = true;
            tracing::info!(
                len = packet.len(),
                payload_len = payload.len(),
                pt = packet.get(1).map_or(0, |b| b & 0x7f),
                "first WFD RTP packet received"
            );
        }
        if payload.first() != Some(&TS_SYNC) || !payload.len().is_multiple_of(TS_PACKET_LEN) {
            if !self.dropped_non_ts_logged {
                self.dropped_non_ts_logged = true;
                tracing::warn!(len = payload.len(), "ignoring non-MPEG-TS RTP payload");
            }
            return Ok(true);
        }
        if let Some(decoder) = self.camera.as_mut() {
            for es in decoder.feed(payload) {
                if !self.camera_primed {
                    if has_video_parameter_set(&es, self.camera_codec) {
                        self.camera_primed = true;
                        tracing::info!(
                            bytes = es.len(),
                            skipped = self.camera_skipped_chunks,
                            "camera elementary stream primed"
                        );
                    } else if self.camera_started_at.elapsed() >= Duration::from_millis(2500) {
                        self.camera_primed = true;
                        tracing::warn!(
                            skipped = self.camera_skipped_chunks,
                            "camera elementary stream primed via timeout fallback"
                        );
                    } else {
                        self.camera_skipped_chunks += 1;
                        if self.camera_skipped_chunks == 1 {
                            self.control
                                .request_recovery_keyframe("camera stream waiting for SPS/VPS IDR");
                        }
                        continue;
                    }
                }
                if !self.push_chunk(es) {
                    return Ok(false);
                }
            }
            Ok(true)
        } else {
            Ok(self.push_chunk(payload.to_vec()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockCipherEncrypt;

    #[test]
    fn aes_128_cbc_matches_nist_vector_and_preserves_tail() {
        let key: [u8; 16] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let iv: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let cipher_with_tail = [
            0x76, 0x49, 0xab, 0xac, 0x81, 0x19, 0xb2, 0x46, 0xce, 0xe9, 0x8e, 0x9b, 0x12, 0xe9,
            0x19, 0x7d, 0x50, 0x86, 0xcb, 0x9b, 0x50, 0x72, 0x19, 0xee, 0x95, 0xdb, 0x11, 0x3a,
            0x91, 0x76, 0x78, 0xb2, 0xaa, 0xbb, 0xcc,
        ];
        let expected = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a, 0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac,
            0x45, 0xaf, 0x8e, 0x51, 0xaa, 0xbb, 0xcc,
        ];
        assert_eq!(
            aes_128_cbc_decrypt_nopad(&key, &iv, &cipher_with_tail, 0),
            expected
        );
    }

    #[test]
    fn decrypts_valid_camera_pes_and_discards_damaged_ts() {
        let key = [0x33u8; 16];
        let iv = [0x44u8; 16];
        let plain = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee,
            0x00, 0x01, 0x99, 0x88,
        ];
        let cipher = Aes128::new((&key).into());
        let mut block = aes::Block::default();
        for i in 0..16 {
            block[i] = plain[i] ^ iv[i];
        }
        cipher.encrypt_block(&mut block);

        let mut pes = vec![0x00, 0x00, 0x01, 0xe0, 0x00, 0x00, 0x80, 0x01, 17, 0x80];
        pes.extend_from_slice(&iv);
        pes.extend_from_slice(&block);
        pes.extend_from_slice(&plain[16..]);
        let size = (pes.len() - 6) as u16;
        pes[4..6].copy_from_slice(&size.to_be_bytes());

        let mut ts = [0xffu8; TS_PACKET_LEN];
        ts[0] = TS_SYNC;
        ts[1] = 0x41;
        ts[2] = 0x00;
        ts[3] = 0x10;
        ts[4..4 + pes.len()].copy_from_slice(&pes);

        let mut dec = PreviewTsDecoder::new(Zeroizing::new(key), 0);
        let out = dec.feed(&ts);
        assert_eq!(out, vec![plain.to_vec()]);

        assert!(dec.feed(&[0u8; TS_PACKET_LEN]).is_empty());
        let mut bad_pes = [0u8; TS_PACKET_LEN];
        bad_pes[0] = TS_SYNC;
        bad_pes[1] = 0x41;
        bad_pes[3] = 0x10;
        bad_pes[4..14]
            .copy_from_slice(&[0x00, 0x00, 0x01, 0xe0, 0x00, 0x04, 0x80, 0x00, 0x00, 0xaa]);
        assert!(dec.feed(&bad_pes).is_empty());
        assert_eq!(dec.discarded_pes, 1);
    }

    #[test]
    fn detects_annex_b_h264_sps_and_hevc_vps_sps() {
        let h264_idr = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee,
            0x00, 0x00, 0x01, 0x65, 0x88,
        ];
        assert!(has_video_parameter_set(&h264_idr, CameraCodec::H264));
        assert!(!has_video_parameter_set(
            &[0x00, 0x00, 0x00, 0x01, 0x41, 0x9a],
            CameraCodec::H264
        ));
        assert!(has_video_parameter_set(
            &[0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c],
            CameraCodec::H265
        ));
        assert!(has_video_parameter_set(
            &[0x00, 0x00, 0x01, 0x42, 0x01, 0x01],
            CameraCodec::H265
        ));
    }

    #[test]
    fn rtp_payload_handles_extensions_and_padding() {
        let mut pkt = vec![0u8; 30];
        pkt[0] = (2 << 6) | 0x20 | 0x10 | 1;
        pkt[18] = 0;
        pkt[19] = 1;
        pkt[24..28].copy_from_slice(&[0x47, 1, 2, 3]);
        pkt[29] = 2;
        assert_eq!(rtp_payload(&pkt).unwrap(), &[0x47, 1, 2, 3]);
        assert!(rtp_payload(&[0u8; 4]).is_err());
    }

    #[test]
    fn rtp_discontinuity_and_queue_overflow_increment_epoch_with_idr_cooldown() {
        use std::sync::atomic::Ordering;

        let control = WfdControl::new();
        let (writer, _reader) = super::super::byte_queue(TS_PACKET_LEN);
        let mut proc = RtpStreamProcessor::new(None, Arc::clone(&control), writer);

        let make_rtp = |seq: u16| {
            let mut pkt = vec![0u8; 12 + TS_PACKET_LEN];
            pkt[0] = 0x80;
            pkt[1] = 33;
            pkt[2..4].copy_from_slice(&seq.to_be_bytes());
            pkt[8..12].copy_from_slice(&0x1234_5678u32.to_be_bytes());
            pkt[12] = TS_SYNC;
            pkt
        };

        // First packet fits cleanly without discontinuity.
        let p1 = make_rtp(1);
        assert!(proc.handle_packet(&p1, &p1[12..]).unwrap());
        assert_eq!(control.discontinuity_epoch(), 0);

        // Second packet with sequence gap AND queue overflow increments epoch and sets IDR once.
        let p5 = make_rtp(5);
        assert!(proc.handle_packet(&p5, &p5[12..]).unwrap());
        assert_eq!(control.discontinuity_epoch(), 2);
        assert!(control.keyframe_requested.swap(false, Ordering::AcqRel));

        // Immediate follow-up gap increments epoch again but respects the 1500 ms IDR cooldown.
        let p10 = make_rtp(10);
        assert!(proc.handle_packet(&p10, &p10[12..]).unwrap());
        assert_eq!(control.discontinuity_epoch(), 4);
        assert!(!control.keyframe_requested.load(Ordering::Acquire));

        // Late out-of-order packet is dropped without advancing discontinuity or overflowing queue.
        let p8 = make_rtp(8);
        assert!(proc.handle_packet(&p8, &p8[12..]).unwrap());
        assert_eq!(control.discontinuity_epoch(), 4);
    }
}

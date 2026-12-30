//! universalClipboard control envelopes backed directly by `prost` types from `features.proto`,
//! plus MessageCenter topic framing.
use crate::Result;
pub use crate::wire::features::{
    ClipboardEnvelope, ClipboardFileContentRequest, ClipboardFileFailure, ClipboardFileInfoMeta,
    ClipboardFileInfoRequest, ClipboardFileInfoResponse, ClipboardFileInfoRow,
    ClipboardHistoryItem, ClipboardHistoryRequest, ClipboardHistoryResponse, ClipboardTextRequest,
    ClipboardTextResponse, ClipboardThumbnail,
};
use crate::{message_center::networking_frame, wire::lyra as lyra_pb};
use anyhow::{Context, ensure};
use prost::Message as _;

pub const TOPIC_NAME: &str = "topic.name:universalClipboard";

pub const KIND_TEXT_REQUEST: u64 = 0;
pub const KIND_FILE_INFO_REQUEST: u64 = 1;
pub const KIND_TEXT_RESPONSE: u64 = 2;
pub const KIND_FILE_INFO_RESPONSE: u64 = 3;
pub const KIND_FILE_CONTENT_REQUEST: u64 = 4;
pub const KIND_FILE_FAILURE: u64 = 5;
pub const KIND_HISTORY_REQUEST: u64 = 6;
pub const KIND_HISTORY_RESPONSE: u64 = 7;

#[derive(Clone, Debug)]
pub struct TopicAdvertisement {
    pub sequence: u8,
    pub advanced: bool,
    pub mimes: Vec<u8>,
    pub extended: Vec<u8>,
}

impl TopicAdvertisement {
    pub fn encode(&self) -> Result<Vec<u8>> {
        ensure!(
            self.mimes.len() <= 7,
            "UniversalClipboard supports up to seven items per publication"
        );
        let mut base = vec![(self.sequence << 1) | u8::from(self.advanced)];
        base.extend_from_slice(&self.mimes);
        let mut raw = vec![0, 2, ((base.len() as u8) << 4) | (self.sequence & 15)];
        raw.extend_from_slice(&base);
        raw.extend(length(self.extended.len())?);
        raw.extend_from_slice(&self.extended);
        Ok(networking_frame(&raw))
    }

    pub fn decode(networking: &[u8]) -> Result<Vec<Self>> {
        let frame = lyra_pb::MessageCenterNetworkingFrame::decode(networking)?;
        if frame.kind() != 4 {
            return Ok(Vec::new());
        }
        let raw = frame.body.and_then(|b| b.raw).unwrap_or_default();
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        ensure!(
            raw[0] == 0,
            "Unsupported compressed MessageCenter clipboard transport: {}",
            raw[0]
        );
        let mut cursor = 1;
        let mut active = false;
        let mut out = Vec::new();
        while cursor < raw.len() {
            let id = *raw
                .get(cursor)
                .context("Truncated MessageCenter topic id")?;
            let flags = *raw
                .get(cursor + 1)
                .context("Truncated MessageCenter topic flags")?;
            cursor += 2;
            let base_end = cursor + (flags >> 4) as usize;
            let base = raw
                .get(cursor..base_end)
                .context("Truncated MessageCenter base data")?;
            cursor = base_end;
            let first = *raw
                .get(cursor)
                .context("Truncated MessageCenter extended length")?;
            cursor += 1;
            let size = if first & 128 == 0 {
                first as usize
            } else {
                let second = *raw
                    .get(cursor)
                    .context("Truncated MessageCenter extended length")?;
                cursor += 1;
                (first as usize & 127) | ((second as usize) << 7)
            };
            let end = cursor + size;
            let extended = raw
                .get(cursor..end)
                .context("Truncated MessageCenter extended data")?;
            cursor = end;
            if id == 255 {
                active = extended.get(..2) == Some(&[0, 2]);
                if active {
                    let n = *extended
                        .get(2)
                        .context("Truncated dynamic clipboard topic")?
                        as usize;
                    active = extended.get(3..3 + n) == Some(TOPIC_NAME.as_bytes());
                }
                continue;
            }
            if id == 2 || (id == 254 && active) {
                let Some(header) = base.first() else {
                    continue;
                };
                if base.len() == 1 {
                    continue;
                }
                out.push(Self {
                    sequence: header >> 1,
                    advanced: header & 1 != 0,
                    mimes: base[1..].to_vec(),
                    extended: extended.to_vec(),
                });
            }
        }
        Ok(out)
    }
}

fn length(size: usize) -> Result<Vec<u8>> {
    ensure!(
        size < 16384,
        "Clipboard MessageCenter extended data exceeds wire length"
    );
    Ok(if size < 127 {
        vec![size as u8]
    } else {
        vec![0x80 | (size as u8 & 127), (size >> 7) as u8]
    })
}

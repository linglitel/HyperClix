//! SDK FILE stream packets.
use super::media::MediaPacket;
use super::tlv;
use crate::Result;
use anyhow::{Context, ensure};

pub const SEND: i32 = 1;
pub const ACCEPTED: i32 = 2;
pub const SUCCEEDED: i32 = 3;
pub const FAILED: i32 = 4;
pub const CANCEL: i32 = 5;

#[derive(Clone, Debug)]
pub struct FileOffer {
    pub task_id: i32,
    /// -1 denotes a stream whose content length comes from its EOF packet.
    pub content_length: i64,
    pub content_type: String,
    pub filename: String,
    pub tag: String,
}

#[derive(Clone, Debug)]
pub enum FilePacket {
    Offer(FileOffer),
    Event {
        task_id: i32,
        event: i32,
    },
    Data {
        task_id: i32,
        offset: i64,
        data: Vec<u8>,
    },
}

impl FilePacket {
    pub fn task_id(&self) -> i32 {
        match self {
            Self::Offer(offer) => offer.task_id,
            Self::Event { task_id, .. } | Self::Data { task_id, .. } => *task_id,
        }
    }

    /// Returns None for application BYTES or non-FILE SDK frames.
    pub fn decode(bytes: &[u8]) -> Result<Option<Self>> {
        if !bytes.starts_with(&crate::messages::media::MAGIC) {
            return Ok(None);
        }
        let packet = MediaPacket::decode(bytes)?;
        if packet.kind != 2 && packet.kind != 3 {
            return Ok(None);
        }
        let task_id = i32::from_be_bytes(
            packet
                .value(0)
                .context("SDK FILE missing task id")?
                .try_into()?,
        );
        if packet.kind == 3 {
            let offset = i64::from_be_bytes(
                packet
                    .value(1)
                    .context("SDK FILE missing offset")?
                    .try_into()?,
            );
            let size = i32::from_be_bytes(
                packet
                    .value(2)
                    .context("SDK FILE missing size")?
                    .try_into()?,
            );
            let data = packet.value(3).context("SDK FILE missing data")?.to_vec();
            ensure!(
                size as usize == data.len(),
                "SDK FILE data size differs from payload"
            );
            return Ok(Some(Self::Data {
                task_id,
                offset,
                data,
            }));
        }
        let event = i32::from_be_bytes(
            packet
                .value(1)
                .context("SDK FILE missing event")?
                .try_into()?,
        );
        if event != SEND {
            return Ok(Some(Self::Event { task_id, event }));
        }
        let detail = packet.value(2).context("SDK FILE offer has no detail")?;
        ensure!(
            detail.starts_with(&[0, 0]),
            "Unknown SDK FILE metadata alternative"
        );
        let groups = tlv::decode_items(&detail[2..])?;
        let metadata =
            tlv::decode_items(groups.get(&0).context("SDK FILE offer has no metadata")?.1)?;
        let number = metadata.get(&0).context("SDK FILE offer has no length")?.1;
        let text = |tag| -> Result<String> {
            Ok(String::from_utf8(
                metadata
                    .get(&tag)
                    .context("SDK FILE metadata text missing")?
                    .1
                    .to_vec(),
            )?)
        };
        Ok(Some(Self::Offer(FileOffer {
            task_id,
            content_length: i64::from_be_bytes(number.try_into()?),
            content_type: text(1)?,
            filename: text(2)?,
            tag: text(3)?,
        })))
    }
}

#[derive(Clone, Debug)]
pub struct ResourceEntry {
    pub url: String,
    pub name: String,
    pub size: u64,
}

pub fn resource_list(entries: &[ResourceEntry]) -> Vec<u8> {
    use crate::wire::mirror as pb;
    use prost::Message as _;

    pb::ResourceList {
        items: entries
            .iter()
            .map(|entry| pb::ResourceItem {
                url: Some(entry.url.clone()),
                name: Some(entry.name.clone()),
                size: Some(entry.size),
            })
            .collect(),
    }
    .encode_to_vec()
}

pub fn event(task: i32, event: i32) -> Vec<u8> {
    let mut fields = Vec::with_capacity(34);
    tlv::put_i32(&mut fields, 0, task);
    tlv::put_i32(&mut fields, 1, event);
    tlv::put(&mut fields, tlv::ONE_OF, 2, &[0xff, 0xff]);
    tlv::frame(2, &fields)
}

pub fn offer(task: i32, filename: &str, content_type: &str, tag: &str) -> Vec<u8> {
    let mut metadata =
        Vec::with_capacity(16 + 24 + content_type.len() + filename.len() + tag.len());
    tlv::put_i64(&mut metadata, 0, -1);
    tlv::put(&mut metadata, 5, 1, content_type.as_bytes());
    tlv::put(&mut metadata, 5, 2, filename.as_bytes());
    tlv::put(&mut metadata, 5, 3, tag.as_bytes());

    let mut detail = Vec::with_capacity(10 + metadata.len());
    detail.extend_from_slice(&[0, 0]);
    tlv::put(&mut detail, tlv::STRUCT, 0, &metadata);

    let mut fields = Vec::with_capacity(32 + detail.len());
    tlv::put_i32(&mut fields, 0, task);
    tlv::put_i32(&mut fields, 1, SEND);
    tlv::put(&mut fields, tlv::ONE_OF, 2, &detail);
    tlv::frame(2, &fields)
}

pub fn data(task: i32, offset: i64, bytes: &[u8]) -> Vec<u8> {
    let mut fields = Vec::with_capacity(48 + bytes.len());
    tlv::put_i32(&mut fields, 0, task);
    tlv::put_i64(&mut fields, 1, offset);
    tlv::put_i32(&mut fields, 2, bytes.len() as i32);
    tlv::put(&mut fields, 5, 3, bytes);
    tlv::frame(3, &fields)
}

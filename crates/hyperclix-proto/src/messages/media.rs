//! SDK media channel framing and association packets.
use super::tlv;
use crate::Result;
use anyhow::ensure;
use bytes::BufMut;
use std::collections::BTreeMap;

pub const MAGIC: [u8; 4] = [1, 1, 255, 255];
pub const ASSOCIATION: u16 = 0;
pub const SERVER_INFO: u16 = 4;
const APPLICATION_DATA: u16 = 1;
const PAYLOAD_TAG: u16 = 0;
const BYTES_TYPE: u16 = 5;
/// Maximum bytes accepted by [`application_data`] before SDK encryption framing.
/// The limit includes the application-data TLV and AES-GCM framing overhead.
pub const MAX_APPLICATION_DATA_BYTES: usize = u16::MAX as usize - 8 - 28 - (8 + 10 + 8);

/// Decoded `sdk_values` payload: a kind and its TLV values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaPacket {
    pub kind: u16,
    pub values: BTreeMap<u16, Vec<u8>>,
}

impl MediaPacket {
    pub fn decode(data: &[u8]) -> Result<Self> {
        ensure!(data.len() >= 18 && data[..4] == MAGIC, "Invalid SDK TLV");
        let kind = u16::from_be_bytes([data[8], data[9]]);
        let values = tlv::decode_items(&data[18..])?
            .into_iter()
            .map(|(tag, (_, value))| (tag, value.to_vec()))
            .collect();
        Ok(Self { kind, values })
    }

    pub fn value(&self, tag: u16) -> Option<&[u8]> {
        self.values.get(&tag).map(Vec::as_slice)
    }

    /// Application bytes use TLV type 5, field tag 0.
    pub fn into_application_data(mut self) -> Option<Vec<u8>> {
        if self.kind != APPLICATION_DATA {
            return None;
        }
        self.values.remove(&PAYLOAD_TAG)
    }

    pub fn id(&self) -> u32 {
        self.value(0)
            .and_then(|value| value.try_into().ok())
            .map(u32::from_be_bytes)
            .unwrap_or(0)
    }
}

/// Native application-data wrapper for the SDK media channel.
pub fn application_data(data: &[u8]) -> Vec<u8> {
    let item_len = 8 + data.len();
    let body_len = 10 + item_len;
    let mut out = Vec::with_capacity(8 + body_len);
    out.put_slice(&MAGIC);
    out.put_u32(body_len as u32);
    out.put_u16(APPLICATION_DATA);
    out.put_u16(tlv::STRUCT);
    out.put_u16(APPLICATION_DATA);
    out.put_u32(item_len as u32);
    tlv::put(&mut out, BYTES_TYPE, PAYLOAD_TAG, data);
    out
}

/// Initial client association frame; the SDK id occupies bytes 26..30.
pub fn association(sdk_id: u32) -> Result<Vec<u8>> {
    let mut frame = hex::decode(
        "0101ffff0000002e0000010000000000002400030000000000040000000200030001000000040000000100030002000000040000ff00",
    )?;
    ensure!(frame.len() >= 30, "invalid SDK association template");
    frame[26..30].copy_from_slice(&sdk_id.to_be_bytes());
    Ok(frame)
}

/// Server response carrying the negotiated SDK id.
pub fn server_info(sdk_id: u32) -> Vec<u8> {
    let mut values = Vec::with_capacity(24);
    tlv::put_u32(&mut values, 0, sdk_id);
    tlv::put_u32(&mut values, 1, 0x0000_ff00);
    tlv::frame(SERVER_INFO, &values)
}

/// Encrypt one SDK media payload.
pub fn encrypt(key: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
    let encrypted = crate::aes_encrypt(key, plain)?;
    ensure!(
        encrypted.len() + 8 <= u16::MAX as usize,
        "SDK frame exceeds maximum size"
    );
    let mut out = Vec::with_capacity(8 + encrypted.len());
    out.put_slice(&[0x82, 0x58]);
    out.put_u16((encrypted.len() + 8) as u16);
    out.put_slice(&[0, 0, 0, 1]);
    out.put_slice(&encrypted);
    Ok(out)
}

/// One encrypted fragment from the SDK media channel.
pub struct Fragment<'a> {
    pub index: u16,
    pub count: u16,
    pub ciphertext: &'a [u8],
}

pub fn fragment(packet: &[u8]) -> Result<Option<Fragment<'_>>> {
    if packet.starts_with(&MAGIC) {
        return Ok(None);
    }
    ensure!(packet.len() >= 4, "truncated SDK encrypted fragment");
    let header = (packet[1] & 15) as usize;
    ensure!(packet.len() >= header, "truncated SDK fragment header");
    let (index, count) = if header == 8 {
        (
            u16::from_be_bytes(packet[4..6].try_into()?),
            u16::from_be_bytes(packet[6..8].try_into()?),
        )
    } else {
        (0, 1)
    };
    Ok(Some(Fragment {
        index,
        count,
        ciphertext: &packet[header..],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_bytes_use_tag_zero_inside_kind_one() -> Result<()> {
        let raw = hex::decode("0101ffff000000150001010000010000000b0005000000000003616263")?;
        assert_eq!(application_data(b"abc"), raw);
        assert_eq!(
            MediaPacket::decode(&raw)?
                .into_application_data()
                .as_deref(),
            Some(&b"abc"[..])
        );
        let info = MediaPacket::decode(&server_info(7))?;
        assert_eq!(info.id(), 7);
        assert!(info.into_application_data().is_none());
        Ok(())
    }
}

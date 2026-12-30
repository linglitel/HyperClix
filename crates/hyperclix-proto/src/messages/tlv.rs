//! Shared big-endian binary TLV codec (`[type: u16][tag: u16][len: u32][value]`).
use crate::Result;
use anyhow::bail;
use std::collections::BTreeMap;

pub const STRUCT: u16 = 0x0100;
pub const ONE_OF: u16 = 0x0101;
pub const ROOT: u16 = u16::MAX;

pub fn put(out: &mut Vec<u8>, kind: u16, tag: u16, value: &[u8]) {
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&tag.to_be_bytes());
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

pub fn put_i32(out: &mut Vec<u8>, tag: u16, value: i32) {
    put(out, 3, tag, &value.to_be_bytes());
}

pub fn put_u32(out: &mut Vec<u8>, tag: u16, value: u32) {
    put(out, 3, tag, &value.to_be_bytes());
}

pub fn put_i64(out: &mut Vec<u8>, tag: u16, value: i64) {
    put(out, 4, tag, &value.to_be_bytes());
}

/// Encodes `ONE_OF(ROOT) -> [kind: u16][STRUCT(kind) -> fields]` in a single allocation.
pub fn frame(kind: u16, fields: &[u8]) -> Vec<u8> {
    let body_len = 2 + 8 + fields.len();
    let mut out = Vec::with_capacity(8 + body_len);
    out.extend_from_slice(&ONE_OF.to_be_bytes());
    out.extend_from_slice(&ROOT.to_be_bytes());
    out.extend_from_slice(&(body_len as u32).to_be_bytes());
    out.extend_from_slice(&kind.to_be_bytes());
    put(&mut out, STRUCT, kind, fields);
    out
}

/// Decodes a sequence of `[type: u16][tag: u16][len: u32][value]` entries using bounds-checked slicing.
pub fn decode_items(mut data: &[u8]) -> Result<BTreeMap<u16, (u16, &[u8])>> {
    let mut result = BTreeMap::new();
    while !data.is_empty() {
        let Some((header, tail)) = data.split_at_checked(8) else {
            bail!("incomplete TLV header");
        };
        let kind = u16::from_be_bytes(header[..2].try_into()?);
        let tag = u16::from_be_bytes(header[2..4].try_into()?);
        let size = u32::from_be_bytes(header[4..8].try_into()?) as usize;
        let Some((value, next)) = tail.split_at_checked(size) else {
            bail!("incomplete TLV body");
        };
        result.insert(tag, (kind, value));
        data = next;
    }
    Ok(result)
}

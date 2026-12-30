//! MiExpress control messages and encrypted TCP streamlets.

use aes_gcm::{Aes128Gcm, KeyInit, aead::AeadInOut};
use anyhow::{Context, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::{BufMut, BytesMut};

use super::tlv::{ONE_OF, ROOT, STRUCT, decode_items as fields, frame, put, put_i32 as put_int};
use crate::Result;

const HANDSHAKE: u16 = 1;
const BYTES: u16 = 2;
const STREAM_SEND: u16 = 3;
const STREAM_RECEIVE_BEGIN: u16 = 4;
const STREAM_RECEIVE_END: u16 = 5;
const STREAMLET: u16 = 0x100;

pub fn initial_link() -> String {
    let mut fields = Vec::new();
    put(&mut fields, 5, 0, &[]);
    put(&mut fields, 1, 1, &[0]);
    let mut link = STANDARD.encode(frame(1, &fields));
    // Include trailing NUL terminator in the Base64-encoded link descriptor.
    link.push('\0');
    link
}

pub fn handshake(port: u16, lanes: u8, key: &[u8; 16]) -> Vec<u8> {
    let mut fields = Vec::new();
    put_int(&mut fields, 0, 0);
    put_int(&mut fields, 1, 1);
    // Single-link mode: avoids spawning a secondary multi-link channel.
    put_int(&mut fields, 2, 0);
    put_int(&mut fields, 3, port.into());
    put(&mut fields, 5, 4, key);
    put(&mut fields, 1, 5, &[lanes]);
    put(&mut fields, 1, 6, &[0]);
    frame(HANDSHAKE, &fields)
}

pub fn bytes(serial: i32, data: &[u8]) -> Vec<u8> {
    let mut fields = Vec::new();
    put_int(&mut fields, 0, serial);
    put(&mut fields, 5, 1, data);
    put(&mut fields, 1, 2, &[0]);
    frame(BYTES, &fields)
}

pub fn stream_send(serial: i32, id: i32, length: i64, filename: &str, tag: &str) -> Vec<u8> {
    let mut fields = Vec::new();
    put_int(&mut fields, 0, serial);
    put_int(&mut fields, 1, id);
    put(&mut fields, 4, 2, &length.to_be_bytes());
    put(&mut fields, 5, 3, &[]);
    put(&mut fields, 5, 4, filename.as_bytes());
    put(&mut fields, 5, 5, tag.as_bytes());
    frame(STREAM_SEND, &fields)
}

pub fn stream_begin(serial: i32, id: i32, mode: i32) -> Vec<u8> {
    stream_reply(STREAM_RECEIVE_BEGIN, serial, id, mode)
}

pub fn stream_end(serial: i32, id: i32) -> Vec<u8> {
    stream_reply(STREAM_RECEIVE_END, serial, id, 1)
}

fn stream_reply(kind: u16, serial: i32, id: i32, status: i32) -> Vec<u8> {
    let mut fields = Vec::new();
    put_int(&mut fields, 0, serial);
    put_int(&mut fields, 1, id);
    put_int(&mut fields, 2, status);
    frame(kind, &fields)
}

fn streamlet(id: i32, offset: i64, length: i32) -> Vec<u8> {
    let mut fields = Vec::new();
    put(&mut fields, 5, 0, &[]);
    put_int(&mut fields, 1, id);
    put(&mut fields, 4, 2, &offset.to_be_bytes());
    put_int(&mut fields, 3, length);
    frame(STREAMLET, &fields)
}

pub enum Event<'a> {
    Handshake {
        port: u16,
        lanes: u8,
        key: [u8; 16],
    },
    Bytes {
        serial: i32,
        data: &'a [u8],
        finished: bool,
    },
    StreamSend {
        id: i32,
        length: i64,
        tag: &'a str,
    },
    StreamBegin {
        id: i32,
        mode: i32,
    },
    StreamEnd {
        id: i32,
        result: i32,
    },
    Streamlet {
        id: i32,
        offset: u64,
        size: usize,
    },
    Other(u16),
}

impl<'a> Event<'a> {
    pub fn decode(data: &'a [u8]) -> Result<Self> {
        let root = fields(data)?;
        let (root_type, payload) = *root.get(&ROOT).context("MiExpress missing root TLV")?;
        ensure!(
            root_type == ONE_OF && payload.len() >= 2,
            "invalid MiExpress root TLV"
        );
        let kind = u16::from_be_bytes(payload[..2].try_into()?);
        let groups = fields(&payload[2..])?;
        let (group_type, group) = *groups
            .get(&kind)
            .context("MiExpress missing message group")?;
        ensure!(group_type == STRUCT, "invalid MiExpress message group");
        let values = fields(group)?;
        let get = |tag| {
            values
                .get(&tag)
                .map(|(_, data)| *data)
                .with_context(|| format!("MiExpress message {kind} missing field {tag}"))
        };
        let int = |tag| -> Result<i32> {
            let data = get(tag)?;
            if let [byte] = data {
                return Ok(i8::from_be_bytes([*byte]).into());
            }
            Ok(i32::from_be_bytes(
                data.try_into()
                    .context("invalid MiExpress int field length")?,
            ))
        };
        let long = |tag| -> Result<i64> {
            Ok(i64::from_be_bytes(
                get(tag)?
                    .try_into()
                    .context("invalid MiExpress long field length")?,
            ))
        };
        Ok(match kind {
            HANDSHAKE => {
                let port = u16::try_from(int(3)?).context("invalid MiExpress TCP port")?;
                let lanes = u8::try_from(int(5)?).context("invalid MiExpress TCP lane count")?;
                ensure!(
                    port != 0 && (1..=32).contains(&lanes),
                    "invalid MiExpress TCP handshake parameters"
                );
                let key = get(4)?
                    .try_into()
                    .context("invalid MiExpress TCP key length")?;
                Self::Handshake { port, lanes, key }
            }
            BYTES => Self::Bytes {
                serial: int(0)?,
                data: get(1)?,
                finished: int(2)? == 0,
            },
            STREAM_SEND => Self::StreamSend {
                id: int(1)?,
                length: long(2)?,
                tag: std::str::from_utf8(get(5)?)?,
            },
            STREAM_RECEIVE_BEGIN => Self::StreamBegin {
                id: int(1)?,
                mode: int(2)?,
            },
            STREAM_RECEIVE_END => Self::StreamEnd {
                id: int(1)?,
                result: int(2)?,
            },
            STREAMLET => Self::Streamlet {
                id: int(1)?,
                offset: u64::try_from(long(2)?).context("invalid MiExpress file offset")?,
                size: usize::try_from(int(3)?).context("MiExpress file stream ended early")?,
            },
            _ => Self::Other(kind),
        })
    }
}

pub struct FileChunk {
    pub id: i32,
    pub offset: u64,
    pub data: Vec<u8>,
}

pub fn decode_tcp(key: &[u8; 16], body: &[u8]) -> Result<FileChunk> {
    ensure!(
        body.len() >= 30,
        "incomplete MiExpress encrypted TCP packet"
    );
    let nonce: [u8; 12] = body[..12].try_into()?;
    let tag: [u8; 16] = body[12..28].try_into()?;
    let mut plaintext = body[28..].to_vec();
    Aes128Gcm::new(key.into())
        .decrypt_inout_detached(&nonce.into(), &[], (&mut plaintext[..]).into(), &tag.into())
        .map_err(|_| anyhow::anyhow!("MiExpress TCP packet authentication failed"))?;
    let tail = plaintext.len() - 2;
    let metadata_size = u16::from_be_bytes(plaintext[tail..].try_into()?) as usize;
    let data_size = tail
        .checked_sub(metadata_size)
        .context("MiExpress chunk metadata exceeds packet length")?;
    let Event::Streamlet { id, offset, size } = Event::decode(&plaintext[data_size..tail])? else {
        bail!("MiExpress TCP packet missing chunk metadata");
    };
    ensure!(size == data_size, "MiExpress chunk size mismatch");
    plaintext.truncate(data_size);
    Ok(FileChunk {
        id,
        offset,
        data: plaintext,
    })
}

/// An empty payload marks EOF at the given stream offset.
pub fn tcp_packet(key: &[u8; 16], id: i32, offset: i64, data: &[u8]) -> Result<Vec<u8>> {
    let metadata = streamlet(id, offset, i32::try_from(data.len())?);
    let metadata_len = u16::try_from(metadata.len())?;
    let mut buf = Vec::with_capacity(data.len() + metadata.len() + 2);
    buf.extend_from_slice(data);
    buf.extend_from_slice(&metadata);
    buf.extend_from_slice(&metadata_len.to_be_bytes());
    let nonce = rand::random::<[u8; 12]>();
    let tag = Aes128Gcm::new(key.into())
        .encrypt_inout_detached(&nonce.into(), &[], (&mut buf[..]).into())
        .map_err(|_| anyhow::anyhow!("MiExpress TCP packet encryption failed"))?;
    let length = u32::try_from(nonce.len() + tag.len() + buf.len())?;
    let mut packet = BytesMut::with_capacity(10 + length as usize);
    packet.put_bytes(0, 6);
    packet.put_u32(length);
    packet.put_slice(&nonce);
    packet.put_slice(&tag);
    packet.put_slice(&buf);
    Ok(packet.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_packet_and_decode_round_trip() {
        let key = [0x33u8; 16];
        let payload = b"miexpress chunk data over aes-128-gcm";
        let packet = tcp_packet(&key, 7, 4096, payload).unwrap();
        assert_eq!(&packet[..6], &[0u8; 6]);
        let body_len = u32::from_be_bytes(packet[6..10].try_into().unwrap()) as usize;
        let body = &packet[10..];
        assert_eq!(body.len(), body_len);

        let chunk = decode_tcp(&key, body).unwrap();
        assert_eq!(chunk.id, 7);
        assert_eq!(chunk.offset, 4096);
        assert_eq!(chunk.data, payload);

        // Tampering with tag (bytes 12..28) must fail authentication.
        let mut bad = body.to_vec();
        bad[15] ^= 0x80;
        assert!(decode_tcp(&key, &bad).is_err());
    }
}

//! SDK control packets exchanged inside a logical channel.
use crate::Result;
use crate::wire::lyra as pb;
use anyhow::{Context, ensure};
use prost::Message as _;

pub const HEADER_LEN: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelBody {
    PeerPortRequest {
        id: u64,
        version: u64,
        full: u64,
        key: Vec<u8>,
    },
    PeerPortResponse {
        request_id: u64,
        sdk_id: u32,
        port: u16,
        version: u64,
    },
    Unknown(Vec<u8>),
}

/// Decode a raw `PeerPortRequest` protobuf embedded in the initial `UserInfo`.
pub fn decode_quick_peer_port(data: &[u8]) -> Result<(u64, Vec<u8>)> {
    let req = pb::PeerPortRequest::decode(data)?;
    Ok((req.id(), req.key.unwrap_or_default()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelControl {
    pub kind: u8,
    pub body: ChannelBody,
}

impl ChannelControl {
    pub fn peer_port_request(id: u64, full: u32, key: Vec<u8>) -> Self {
        Self {
            kind: 2,
            body: ChannelBody::PeerPortRequest {
                id,
                version: 1,
                full: full as u64,
                key,
            },
        }
    }

    pub fn peer_port_response(request_id: u64, sdk_id: u32, port: u16) -> Self {
        Self {
            kind: 3,
            body: ChannelBody::PeerPortResponse {
                request_id,
                sdk_id,
                port,
                version: 1,
            },
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let body = match &self.body {
            ChannelBody::PeerPortRequest {
                id,
                version,
                full,
                key,
            } => pb::PeerPortRequest {
                id: Some(*id),
                version: Some(*version),
                full: Some(*full),
                key: Some(key.clone()),
            }
            .encode_to_vec(),
            ChannelBody::PeerPortResponse {
                request_id,
                sdk_id,
                port,
                version,
            } => pb::PeerPortResponse {
                request_id: Some(*request_id),
                sdk_id: Some(*sdk_id),
                port: Some(u32::from(*port)),
                version: Some(*version),
            }
            .encode_to_vec(),
            ChannelBody::Unknown(body) => body.clone(),
        };
        let mut out = vec![0u8; HEADER_LEN];
        out[0] = HEADER_LEN as u8;
        out[2] = self.kind;
        out[3] = HEADER_LEN as u8;
        out[4..6].copy_from_slice(&((body.len() + HEADER_LEN) as u16).to_be_bytes());
        out.extend(body);
        out
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        ensure!(data.len() >= HEADER_LEN, "truncated SDK control header");
        let kind = data[2];
        let raw = &data[HEADER_LEN..];
        let body = match kind {
            2 => {
                let req = pb::PeerPortRequest::decode(raw)?;
                ChannelBody::PeerPortRequest {
                    id: req.id(),
                    version: req.version(),
                    full: req.full(),
                    key: req.key.unwrap_or_default(),
                }
            }
            3 => {
                let resp = pb::PeerPortResponse::decode(raw)?;
                ChannelBody::PeerPortResponse {
                    request_id: resp.request_id(),
                    sdk_id: resp.sdk_id(),
                    port: u16::try_from(resp.port()).context("SDK peer port out of range")?,
                    version: resp.version(),
                }
            }
            _ => ChannelBody::Unknown(raw.to_vec()),
        };
        Ok(Self { kind, body })
    }
}

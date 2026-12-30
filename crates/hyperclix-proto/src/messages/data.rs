//! Mesh-level data frames used by Networking and SDK channels.
use crate::Result;
use crate::wire;
use anyhow::ensure;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataKind {
    Networking,
    Sdk,
}

impl DataKind {
    fn mesh_kind(self) -> u8 {
        match self {
            Self::Networking => 4,
            Self::Sdk => 5,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataFrame {
    pub kind: DataKind,
    /// The receiving logical slot expected by the peer.
    pub slot: u8,
    pub encrypted: bool,
    pub payload: Vec<u8>,
}

impl DataFrame {
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(2 + self.payload.len());
        body.push(self.slot);
        if self.kind == DataKind::Sdk {
            body.push(u8::from(self.encrypted));
        }
        body.extend_from_slice(&self.payload);
        wire::mesh(self.kind.mesh_kind(), &body)
    }

    /// Encode one SDK mesh frame without cloning `payload`.
    pub fn encode_sdk(slot: u8, encrypted: bool, payload: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(2 + payload.len());
        body.push(slot);
        body.push(u8::from(encrypted));
        body.extend_from_slice(payload);
        wire::mesh(DataKind::Sdk.mesh_kind(), &body)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let (mesh_kind, body) = wire::unmesh(data)?;
        let kind = match mesh_kind {
            4 => DataKind::Networking,
            5 => DataKind::Sdk,
            other => anyhow::bail!("not a data mesh frame: {other}"),
        };
        ensure!(!body.is_empty(), "truncated data frame");
        let slot = body[0];
        let (encrypted, payload) = match kind {
            DataKind::Networking => (true, body[1..].to_vec()),
            DataKind::Sdk => {
                ensure!(body.len() >= 2, "truncated SDK data frame");
                (body[1] & 1 != 0, body[2..].to_vec())
            }
        };
        Ok(Self {
            kind,
            slot,
            encrypted,
            payload,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkingPayload {
    pub module: u8,
    pub body: Vec<u8>,
}

impl NetworkingPayload {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![self.module];
        out.extend_from_slice(&self.body);
        out
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        ensure!(!data.is_empty(), "empty Networking payload");
        Ok(Self {
            module: data[0],
            body: data[1..].to_vec(),
        })
    }
}

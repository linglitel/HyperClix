//! Typed Lyra physical envelopes backed directly by `lyra.proto`.
use super::{MEDIUM_LAN, MEDIUM_LAN1};
use crate::Result;
pub use crate::wire::lyra::{
    PhysicalClose, PhysicalCloseAck, PhysicalDevice, PhysicalHeartbeat, PhysicalHeartbeatAck,
    PhysicalSync, PhysicalSyncReply,
};
use crate::wire::{self, lyra as pb};
use anyhow::ensure;
use prost::Message as _;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhysicalBody {
    SyncRequest(PhysicalSync),
    SyncReply(PhysicalSyncReply),
    Heartbeat(PhysicalHeartbeat),
    HeartbeatAck(PhysicalHeartbeatAck),
    Close(PhysicalClose),
    CloseAck(PhysicalCloseAck),
    Unknown { kind: u64 },
}

impl PhysicalBody {
    pub fn kind(&self) -> u64 {
        match self {
            Self::SyncRequest(_) => 1,
            Self::SyncReply(_) => 2,
            Self::Heartbeat(_) => 4,
            Self::HeartbeatAck(_) => 5,
            Self::Close(_) => 6,
            Self::CloseAck(_) => 7,
            Self::Unknown { kind } => *kind,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalFrame {
    pub id: u64,
    pub body: PhysicalBody,
}

impl PhysicalFrame {
    pub fn sync_request(timestamp: u64, device: PhysicalDevice, medium: u64) -> Self {
        let medium_group = match medium {
            MEDIUM_LAN1 => MEDIUM_LAN,
            other => other,
        };
        Self {
            id: 1,
            body: PhysicalBody::SyncRequest(PhysicalSync {
                timestamp: Some(timestamp),
                device: Some(device),
                medium: Some(medium),
                quick_connect: None,
                medium_group: Some(medium_group),
            }),
        }
    }

    pub fn sync_reply(timestamp: u64, device: PhysicalDevice, medium: u64) -> Self {
        Self {
            id: 1,
            body: PhysicalBody::SyncReply(PhysicalSyncReply {
                timestamp: Some(timestamp),
                device: Some(device),
                medium: Some(medium),
            }),
        }
    }

    pub fn heartbeat(uptime_ms: u64, status: u64) -> Self {
        Self {
            id: 0,
            body: PhysicalBody::Heartbeat(PhysicalHeartbeat {
                uptime_ms: Some(uptime_ms),
                status: Some(status),
            }),
        }
    }

    pub fn heartbeat_ack(message: PhysicalHeartbeatAck) -> Self {
        Self {
            id: 0,
            body: PhysicalBody::HeartbeatAck(message),
        }
    }

    pub fn close(timestamp: u64) -> Self {
        Self {
            id: 0,
            body: PhysicalBody::Close(PhysicalClose {
                timestamp: Some(timestamp),
            }),
        }
    }

    pub fn close_ack(timestamp: u64) -> Self {
        Self {
            id: 0,
            body: PhysicalBody::CloseAck(PhysicalCloseAck {
                timestamp: Some(timestamp),
            }),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut inner = pb::PhysicalFrameInner {
            id: (self.id != 0).then_some(self.id),
            kind: Some(self.body.kind()),
            ..Default::default()
        };
        match &self.body {
            PhysicalBody::SyncRequest(msg) => inner.sync_request = Some(msg.clone()),
            PhysicalBody::SyncReply(msg) => inner.sync_reply = Some(msg.clone()),
            PhysicalBody::Heartbeat(msg) => inner.heartbeat = Some(*msg),
            PhysicalBody::HeartbeatAck(msg) => inner.heartbeat_ack = Some(*msg),
            PhysicalBody::Close(msg) => inner.close = Some(*msg),
            PhysicalBody::CloseAck(msg) => inner.close_ack = Some(*msg),
            PhysicalBody::Unknown { .. } => {}
        }
        let outer = pb::PhysicalOuter {
            envelope: Some(pb::PhysicalEnvelope { frame: Some(inner) }),
        };
        wire::mesh(1, &outer.encode_to_vec())
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let (mesh_kind, payload) = wire::unmesh(data)?;
        ensure!(mesh_kind == 1, "expected Physical mesh kind 1");
        let outer = pb::PhysicalOuter::decode(payload)?;
        let inner = outer.envelope.and_then(|e| e.frame).unwrap_or_default();
        let id = inner.id();
        let body = match inner.kind() {
            1 => PhysicalBody::SyncRequest(inner.sync_request.unwrap_or_default()),
            2 => PhysicalBody::SyncReply(inner.sync_reply.unwrap_or_default()),
            4 => PhysicalBody::Heartbeat(inner.heartbeat.unwrap_or_default()),
            5 => PhysicalBody::HeartbeatAck(inner.heartbeat_ack.unwrap_or_default()),
            6 => PhysicalBody::Close(inner.close.unwrap_or_default()),
            7 => PhysicalBody::CloseAck(inner.close_ack.unwrap_or_default()),
            kind => PhysicalBody::Unknown { kind },
        };
        Ok(Self { id, body })
    }
}

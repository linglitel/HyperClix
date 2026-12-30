//! Typed Lyra logical envelopes backed directly by `lyra.proto`.
use crate::Result;
pub use crate::wire::lyra::{
    AuthExchange, LogicalClose, LogicalSync, ServiceRequest, ServiceResponse, UserInfo,
};
use crate::wire::{self, lyra as pb};
use anyhow::{Context, ensure};
use prost::Message as _;

pub fn encode_user_info(platform: u32, user_data: &str) -> Vec<u8> {
    UserInfo {
        platform: Some(platform),
        package_name: Some(b"org.xconnect.lab".to_vec()),
        user_data: (!user_data.is_empty()).then(|| user_data.as_bytes().to_vec()),
        version: Some(1),
        quick_peer_port: None,
    }
    .encode_to_vec()
}

pub fn decode_quick_peer_port(data: &[u8]) -> Result<Option<Vec<u8>>> {
    Ok(UserInfo::decode(data)?.quick_peer_port)
}

pub fn make_service_request(
    service: String,
    user_data: Vec<u8>,
    trust: u32,
    timeout_ms: u64,
    medium: Option<u64>,
) -> ServiceRequest {
    ServiceRequest {
        version: Some(1),
        service: Some(service),
        user_data: (!user_data.is_empty()).then_some(user_data),
        trust: Some(trust),
        timeout_ms: Some(timeout_ms),
        medium,
        flag: Some(1),
    }
}

pub fn make_service_response(
    status: u64,
    user_data: Vec<u8>,
    version: Option<u64>,
) -> ServiceResponse {
    ServiceResponse {
        status: (status != 0).then_some(status),
        user_data: (!user_data.is_empty()).then_some(user_data),
        version,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogicalBody {
    ServiceRequest {
        request: ServiceRequest,
        upgrade_query: Option<Vec<u8>>,
    },
    ServiceResponse {
        response: ServiceResponse,
        upgrade: Option<Vec<u8>>,
    },
    Ack {
        status_code: Option<u32>,
        user_data: Vec<u8>,
        tunnel_port: Option<u16>,
        upgrade: Option<Vec<u8>>,
    },
    Close(LogicalClose),
    Sync(LogicalSync),
    Auth(AuthExchange),
    /// Link-upgrade frame carrying an encoded `LinkUpgradeFrame`.
    Upgrade(Vec<u8>),
    Unknown {
        kind: u64,
    },
}

impl LogicalBody {
    pub fn ack_ok() -> Self {
        Self::Ack {
            status_code: None,
            user_data: Vec::new(),
            tunnel_port: None,
            upgrade: None,
        }
    }

    pub fn kind(&self) -> u64 {
        match self {
            Self::ServiceRequest { .. } => 1,
            Self::ServiceResponse { .. } => 2,
            Self::Ack { .. } => 3,
            Self::Close(_) => 4,
            Self::Sync(_) => 5,
            Self::Auth(_) => 6,
            Self::Upgrade(_) => 7,
            Self::Unknown { kind } => *kind,
        }
    }

    pub fn decode_kind(data: &[u8]) -> Result<u64> {
        Ok(pb::LogicalInner::decode(data)?.kind())
    }

    pub fn upgrade_frame(&self) -> Option<&[u8]> {
        match self {
            Self::ServiceRequest {
                upgrade_query: Some(frame),
                ..
            }
            | Self::ServiceResponse {
                upgrade: Some(frame),
                ..
            }
            | Self::Ack {
                upgrade: Some(frame),
                ..
            }
            | Self::Upgrade(frame) => Some(frame),
            _ => None,
        }
    }

    pub fn encode_inner(&self) -> Vec<u8> {
        let mut inner = pb::LogicalInner {
            kind: Some(self.kind()),
            ..Default::default()
        };
        match self {
            Self::ServiceRequest {
                request,
                upgrade_query,
            } => {
                inner.service_request = Some(request.clone());
                inner.upgrade = upgrade_query.clone();
            }
            Self::ServiceResponse { response, upgrade } => {
                inner.service_response = Some(response.clone());
                inner.upgrade = upgrade.clone();
            }
            Self::Ack {
                status_code,
                user_data,
                tunnel_port,
                upgrade,
            } => {
                inner.ack = Some(pb::LogicalAck {
                    status_code: *status_code,
                    user_data: (!user_data.is_empty()).then(|| user_data.clone()),
                    options: tunnel_port.map(|port| pb::LogicalAckOptions {
                        tunnel_proxy_port: Some(u32::from(port)),
                    }),
                });
                inner.upgrade = upgrade.clone();
            }
            Self::Close(message) => inner.close = Some(*message),
            Self::Sync(message) => inner.sync = Some(message.clone()),
            Self::Auth(message) => inner.auth = Some(message.clone()),
            Self::Upgrade(frame) => inner.upgrade = Some(frame.clone()),
            Self::Unknown { .. } => {}
        }
        inner.encode_to_vec()
    }

    pub fn decode_inner(data: &[u8]) -> Result<Self> {
        let inner = pb::LogicalInner::decode(data)?;
        let kind = inner.kind();
        let upgrade = inner.upgrade;
        Ok(match kind {
            1 => Self::ServiceRequest {
                request: inner.service_request.unwrap_or_default(),
                upgrade_query: upgrade,
            },
            2 => Self::ServiceResponse {
                response: inner.service_response.unwrap_or_default(),
                upgrade,
            },
            3 => {
                let ack = inner.ack.unwrap_or_default();
                Self::Ack {
                    status_code: ack.status_code,
                    user_data: ack.user_data.unwrap_or_default(),
                    tunnel_port: ack
                        .options
                        .and_then(|o| o.tunnel_proxy_port)
                        .map(u16::try_from)
                        .transpose()
                        .context("tunnel proxy port out of range")?,
                    upgrade,
                }
            }
            4 => Self::Close(inner.close.unwrap_or_default()),
            5 => Self::Sync(inner.sync.unwrap_or_default()),
            6 => Self::Auth(inner.auth.unwrap_or_default()),
            7 => Self::Upgrade(upgrade.unwrap_or_default()),
            kind => Self::Unknown { kind },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalFrame {
    pub local: u8,
    pub remote: u8,
    pub full: u32,
    pub encrypted: bool,
    pub body: LogicalBody,
}

impl LogicalFrame {
    pub fn encode(&self) -> Vec<u8> {
        LogicalEnvelope {
            local: self.local,
            remote: self.remote,
            full: self.full,
            encrypted: self.encrypted,
            body: self.body.encode_inner(),
        }
        .encode()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalEnvelope {
    pub local: u8,
    pub remote: u8,
    pub full: u32,
    pub encrypted: bool,
    pub body: Vec<u8>,
}

impl LogicalEnvelope {
    pub fn encode(&self) -> Vec<u8> {
        let outer = pb::LogicalOuter {
            envelope: Some(pb::LogicalEnvelopeMsg {
                frame: Some(pb::LogicalFrameMsg {
                    local: Some(u32::from(self.local)),
                    remote: (self.remote != 0).then_some(u32::from(self.remote)),
                    full: Some(self.full),
                    encrypted: self.encrypted.then_some(true),
                    body: Some(self.body.clone()),
                }),
            }),
        };
        wire::mesh(2, &outer.encode_to_vec())
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let (mesh_kind, payload) = wire::unmesh(data)?;
        ensure!(mesh_kind == 2, "expected Logical mesh kind 2");
        let outer = pb::LogicalOuter::decode(payload)?;
        let frame = outer.envelope.and_then(|e| e.frame).unwrap_or_default();
        Ok(Self {
            local: u8::try_from(frame.local()).context("logical local slot out of range")?,
            remote: u8::try_from(frame.remote()).context("logical remote slot out of range")?,
            full: frame.full(),
            encrypted: frame.encrypted(),
            body: frame.body.unwrap_or_default(),
        })
    }
}

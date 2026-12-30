//! Device, service and Networking payloads backed directly by `lyra.proto`.
use crate::Result;
pub use crate::wire::lyra::{
    DeviceCredential, DeviceGroupInner, DeviceGroupOuter, DeviceService, NetworkDevice,
    NetworkingEnvelope, NetworkingReplyBody, NetworkingSyncBody, PhysicalDevice,
};
use prost::Message as _;
use std::net::Ipv4Addr;

pub fn device_service(app: &str, name: &str, data: Vec<u8>) -> DeviceService {
    DeviceService {
        name: Some(name.to_owned()),
        app: Some(app.to_owned()),
        data: (!data.is_empty()).then_some(data),
        status: Some(1),
    }
}

pub fn device_group(credential: DeviceCredential) -> DeviceGroupOuter {
    DeviceGroupOuter {
        version: Some(1),
        group: Some(DeviceGroupInner {
            kind: Some(3),
            credential: Some(credential),
        }),
    }
}

pub fn encode_networking_sync(version: u64, device: &NetworkDevice) -> Vec<u8> {
    NetworkingEnvelope {
        kind: Some(1),
        sync: Some(NetworkingSyncBody {
            version: Some(version),
            device: Some(device.clone()),
        }),
        reply: None,
    }
    .encode_to_vec()
}

pub fn encode_networking_reply(status: u64, version: u64, device: &NetworkDevice) -> Vec<u8> {
    NetworkingEnvelope {
        kind: Some(2),
        sync: None,
        reply: Some(NetworkingReplyBody {
            status: (status != 0).then_some(status),
            version: Some(version),
            device: Some(device.clone()),
        }),
    }
    .encode_to_vec()
}

pub trait NetworkDeviceExt {
    fn services_map(&self) -> Vec<(String, Vec<u8>)>;
    fn lan_port_u16(&self) -> Option<u16>;
    fn lan_ip_addr(&self) -> Option<Ipv4Addr>;
    fn wifi_ssid_str(&self) -> Option<String>;
}

impl NetworkDeviceExt for NetworkDevice {
    fn services_map(&self) -> Vec<(String, Vec<u8>)> {
        self.services
            .iter()
            .map(|service| {
                (
                    format!("{}:{}", service.app(), service.name()),
                    service.data.clone().unwrap_or_default(),
                )
            })
            .collect()
    }

    fn lan_port_u16(&self) -> Option<u16> {
        self.lan_port
            .and_then(|v| u16::try_from(v).ok())
            .filter(|&port| port != 0)
    }

    fn lan_ip_addr(&self) -> Option<Ipv4Addr> {
        self.lan_ip
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .map(str::trim)
            .and_then(|text| text.parse::<Ipv4Addr>().ok())
            .filter(|ip| !ip.is_unspecified())
    }

    fn wifi_ssid_str(&self) -> Option<String> {
        self.wifi_ssid
            .as_deref()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .filter(|ssid| !ssid.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum NetworkingMessage {
    Sync {
        version: u64,
        device: NetworkDevice,
    },
    Reply {
        status: u64,
        version: u64,
        device: NetworkDevice,
    },
    Unknown(u64),
}

impl NetworkingMessage {
    pub fn decode(data: &[u8]) -> Result<Self> {
        let env = NetworkingEnvelope::decode(data)?;
        match env.kind() {
            1 => {
                let sync = env.sync.unwrap_or_default();
                let version = sync.version();
                Ok(Self::Sync {
                    version,
                    device: sync.device.unwrap_or_default(),
                })
            }
            2 => {
                let reply = env.reply.unwrap_or_default();
                let status = reply.status();
                let version = reply.version();
                Ok(Self::Reply {
                    status,
                    version,
                    device: reply.device.unwrap_or_default(),
                })
            }
            kind => Ok(Self::Unknown(kind)),
        }
    }
}

//! P2P Wi-Fi Direct medium negotiation messages backed by `crates/hyperclix-proto/proto/lyra.proto`.
use super::lyra::{MEDIUM_LAN, MEDIUM_LAN1, MEDIUM_P2P};
use crate::Result;
use crate::wire::lyra as pb;
use anyhow::{Context, ensure};
use prost::Message as _;
use std::net::Ipv4Addr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeMedium {
    P2p,
    Lan,
}

impl UpgradeMedium {
    pub fn value(self) -> u64 {
        match self {
            Self::P2p => MEDIUM_P2P,
            Self::Lan => MEDIUM_LAN,
        }
    }

    pub fn is_p2p(self) -> bool {
        self == Self::P2p
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WifiInfo {
    pub ssid: String,
    pub password: String,
    pub channel: u32,
    pub kcp_ip: Ipv4Addr,
    pub kcp_port: u16,
    pub client_ip: Option<Ipv4Addr>,
    pub server_mac: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradeOffer {
    pub server_id: Vec<u8>,
    pub medium: UpgradeMedium,
    /// Value selected by the peer from the offered `p2p_role_pair` list.
    pub role_pair: Option<u32>,
    pub wifi: WifiInfo,
}

impl UpgradeOffer {
    pub fn decode(data: &[u8]) -> Result<Option<Self>> {
        let frame = pb::LinkUpgradeFrame::decode(data)?;
        if frame.upgrade_type() != UpgradeFrameKind::ServerAvailable as u64 {
            return Ok(None);
        }
        let available = frame.server_available.unwrap_or_default();
        let config = available.config.unwrap_or_default();
        let medium = match config.medium() {
            MEDIUM_P2P => UpgradeMedium::P2p,
            MEDIUM_LAN | MEDIUM_LAN1 => UpgradeMedium::Lan,
            other => anyhow::bail!("peer returned unsupported upgrade medium={other}"),
        };
        let (wifi, kcp) = if medium.is_p2p() {
            let wifi = config.wifi.unwrap_or_default();
            let kcp = wifi.kcp.clone().unwrap_or_default();
            (Some(wifi), kcp)
        } else {
            (None, config.lan_kcp.unwrap_or_default())
        };
        let kcp_ip: Ipv4Addr = kcp.ip().parse().context("peer returned invalid KCP IPv4")?;
        let kcp_port: u16 = kcp.port().try_into().context("invalid KCP port")?;
        ensure!(
            !kcp_ip.is_unspecified() && kcp_port != 0,
            "peer did not return KCP endpoint"
        );
        let role_pair = if medium.is_p2p()
            && let Some(roles) = &available.roles
        {
            let value = roles
                .entries
                .first()
                .map(|entry| entry.role_pair_type())
                .unwrap_or(0);
            ensure!(value != 0, "peer did not return P2P role pair type");
            Some(value as u32)
        } else {
            None
        };
        let (ssid, password, channel, client_ip, server_mac) = if let Some(wifi) = wifi {
            let ssid = wifi.ssid.unwrap_or_default();
            let password = wifi.password.unwrap_or_default();
            ensure!(
                !ssid.is_empty() && !password.is_empty(),
                "peer did not return P2P join credentials"
            );
            let client_ip = match wifi.client_ip.unwrap_or_default() {
                value if value.is_empty() => None,
                value => Some(
                    value
                        .parse()
                        .context("peer returned invalid static client IPv4")?,
                ),
            };
            let server_mac = wifi.server_mac.unwrap_or_default();
            ensure!(
                !server_mac.is_empty(),
                "peer auth config missing P2P server MAC"
            );
            (
                ssid,
                password,
                wifi.channel.unwrap_or(0),
                client_ip,
                server_mac,
            )
        } else {
            (String::new(), String::new(), 0, None, String::new())
        };
        Ok(Some(Self {
            server_id: available.server_id.unwrap_or_default(),
            medium,
            role_pair,
            wifi: WifiInfo {
                ssid,
                password,
                channel,
                kcp_ip,
                kcp_port,
                client_ip,
                server_mac,
            },
        }))
    }
}

/// Decoded `P2pRolePairInfo` entry from `ServerQuery` / `ServerAvailable`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolePairInfo {
    pub role_pair_type: u64,
    pub can_be_server: Option<u64>,
    pub can_be_client: Option<u64>,
    pub c_link_client_type: Option<u64>,
    pub c_link_server_type: Option<u64>,
    pub s_link_client_type: Option<u64>,
    pub s_link_server_type: Option<u64>,
}

/// Decoded `ServerQuery` frame sent by a peer negotiating P2P role assignment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerQueryInfo {
    pub medium: u64,
    pub address: String,
    pub can_be_server: bool,
    pub can_be_client: bool,
    pub role_pair_types: Option<u64>,
    pub roles: Vec<RolePairInfo>,
}

/// Parameters for encoding a PC-as-GO `ServerAvailable` offer frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerOffer {
    pub server_id: Vec<u8>,
    pub ssid: String,
    pub password: String,
    pub channel: u32,
    pub kcp_ip: Ipv4Addr,
    pub kcp_port: u16,
    pub server_mac: String,
    pub role_pair_types: Option<u64>,
    pub role_pair: Option<RolePairInfo>,
}

/// Decoded `ClientIntroduction` frame sent by a peer after joining a local GO group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientIntroInfo {
    pub device_id: Vec<u8>,
    /// A peer may omit the offer ID on an authenticated P2P channel.
    pub server_id: Option<Vec<u8>>,
    pub version: u64,
    pub address: String,
    pub medium: Option<u64>,
}

/// Link upgrade frame discriminator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeFrameKind {
    ServerAvailable = 1,
    ServerQuery = 2,
    ClientIntroduction = 3,
    ClientIntroductionAck = 4,
}

impl UpgradeFrameKind {
    pub fn from_u64(value: u64) -> Option<Self> {
        match value {
            1 => Some(Self::ServerAvailable),
            2 => Some(Self::ServerQuery),
            3 => Some(Self::ClientIntroduction),
            4 => Some(Self::ClientIntroductionAck),
            _ => None,
        }
    }
}

/// Decode a `ServerQuery` frame if `data` carries `upgrade_type == ServerQuery`.
pub fn decode_server_query(data: &[u8]) -> Result<Option<ServerQueryInfo>> {
    let frame = pb::LinkUpgradeFrame::decode(data)?;
    if frame.upgrade_type() != UpgradeFrameKind::ServerQuery as u64 {
        return Ok(None);
    }
    let query = frame.server_query.unwrap_or_default();
    let config = query.config.unwrap_or_default();
    let (role_pair_types, roles) = match query.roles {
        Some(rp) => (
            rp.role_pair_types,
            rp.entries
                .into_iter()
                .map(|entry| RolePairInfo {
                    role_pair_type: entry.role_pair_type(),
                    can_be_server: entry.can_be_server,
                    can_be_client: entry.can_be_client,
                    c_link_client_type: entry.c_link_client_type,
                    c_link_server_type: entry.c_link_server_type,
                    s_link_client_type: entry.s_link_client_type,
                    s_link_server_type: entry.s_link_server_type,
                })
                .collect(),
        ),
        None => (None, Vec::new()),
    };
    Ok(Some(ServerQueryInfo {
        medium: config.medium(),
        address: config.address.unwrap_or_default(),
        can_be_server: query.can_be_server.unwrap_or(0) != 0,
        can_be_client: query.can_be_client.unwrap_or(0) != 0,
        role_pair_types,
        roles,
    }))
}

/// Select the best client-capable role-pair entry from a peer's `ServerQuery` for PC = GO.
pub fn select_go_role_pair(query: &ServerQueryInfo) -> Option<RolePairInfo> {
    query
        .roles
        .iter()
        .find(|entry| entry.role_pair_type == 2 && entry.can_be_client.unwrap_or(0) != 0)
        .or_else(|| {
            query
                .roles
                .iter()
                .find(|entry| entry.role_pair_type != 0 && entry.can_be_client.unwrap_or(0) != 0)
        })
        .cloned()
}

/// Build a `LinkUpgradeFrame(ServerAvailable)` advertising a local PC-as-GO Wi-Fi Direct group.
pub fn server_available(offer: &ServerOffer) -> Vec<u8> {
    let rp_type = offer
        .role_pair
        .as_ref()
        .map(|rp| rp.role_pair_type)
        .filter(|&v| v != 0)
        .unwrap_or(2);
    let role_pair_types = offer
        .role_pair_types
        .filter(|&v| v != 0)
        .unwrap_or(if rp_type == 2 { 32 } else { rp_type });
    let entry = pb::P2pRolePairInfo {
        role_pair_type: Some(rp_type),
        can_be_server: Some(1),
        can_be_client: None,
        c_link_client_type: offer
            .role_pair
            .as_ref()
            .and_then(|rp| rp.c_link_client_type),
        c_link_server_type: offer
            .role_pair
            .as_ref()
            .and_then(|rp| rp.c_link_server_type)
            .or(Some(1)),
        s_link_client_type: offer
            .role_pair
            .as_ref()
            .and_then(|rp| rp.s_link_client_type),
        s_link_server_type: offer
            .role_pair
            .as_ref()
            .and_then(|rp| rp.s_link_server_type)
            .or(Some(1)),
    };
    pb::LinkUpgradeFrame {
        upgrade_type: Some(UpgradeFrameKind::ServerAvailable as u64),
        server_available: Some(pb::ServerAvailable {
            config: Some(pb::MediumConfig {
                medium: Some(MEDIUM_P2P),
                lan_kcp: None,
                wifi: Some(pb::WifiGroupConfig {
                    ssid: Some(offer.ssid.clone()),
                    password: Some(offer.password.clone()),
                    channel: (offer.channel != 0).then_some(offer.channel),
                    kcp: Some(pb::KcpEndpoint {
                        ip: Some(offer.kcp_ip.to_string()),
                        port: Some(u32::from(offer.kcp_port)),
                    }),
                    client_ip: None,
                    server_mac: (!offer.server_mac.is_empty()).then(|| offer.server_mac.clone()),
                }),
            }),
            server_id: Some(offer.server_id.clone()),
            roles: Some(pb::P2pRolePairs {
                medium: Some(MEDIUM_P2P),
                role_pair_types: Some(role_pair_types),
                entries: vec![entry],
            }),
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

/// Decode a `ClientIntroduction` frame if `data` carries `upgrade_type == ClientIntroduction`.
pub fn decode_client_introduction(data: &[u8]) -> Result<Option<ClientIntroInfo>> {
    let frame = pb::LinkUpgradeFrame::decode(data)?;
    if frame.upgrade_type() != UpgradeFrameKind::ClientIntroduction as u64 {
        return Ok(None);
    }
    let intro = frame
        .client_introduction
        .context("missing ClientIntroduction")?;
    let config = intro.config;
    let medium = config.as_ref().and_then(|c| c.medium);
    let address = intro
        .address
        .or_else(|| config.and_then(|c| c.address))
        .unwrap_or_default();
    Ok(Some(ClientIntroInfo {
        device_id: intro.device_id.unwrap_or_default(),
        server_id: intro.server_id,
        version: intro.version.unwrap_or(0),
        address,
        medium,
    }))
}

/// Build a `LinkUpgradeFrame(ClientIntroductionAck)` frame.
pub fn client_introduction_ack() -> Vec<u8> {
    pb::LinkUpgradeFrame {
        upgrade_type: Some(UpgradeFrameKind::ClientIntroductionAck as u64),
        client_introduction_ack: Some(pb::ClientIntroductionAck {}),
        ..Default::default()
    }
    .encode_to_vec()
}

/// True when `data` is a client-introduction acknowledgement frame.
pub fn is_client_introduction_ack(data: &[u8]) -> Result<bool> {
    let frame = pb::LinkUpgradeFrame::decode(data)?;
    Ok(frame.upgrade_type() == UpgradeFrameKind::ClientIntroductionAck as u64)
}

/// Extract requested medium from an incoming `ServerQuery` or `ServerAvailable` frame, if present.
pub fn query_medium(data: &[u8]) -> Option<u64> {
    let frame = pb::LinkUpgradeFrame::decode(data).ok()?;
    let medium = frame
        .server_query
        .and_then(|q| q.config)
        .map(|c| c.medium())
        .or_else(|| {
            frame
                .server_available
                .and_then(|a| a.config)
                .map(|c| c.medium())
        })?;
    (medium != 0).then_some(medium)
}

fn client_config(address: &str, medium: UpgradeMedium) -> pb::ClientConfig {
    pb::ClientConfig {
        medium: Some(medium.value()),
        address: Some(address.to_owned()),
    }
}

/// One GC-only P2P role-pair entry (`can_be_client = 1`, `can_be_server = 0`)
/// so role negotiation selects `Phone = GO, PC = GC` in both directions.
fn gc_only_role_frame() -> pb::P2pRolePairs {
    pb::P2pRolePairs {
        medium: Some(MEDIUM_P2P),
        role_pair_types: Some(1),
        entries: vec![pb::P2pRolePairInfo {
            role_pair_type: Some(1),
            can_be_server: None,
            can_be_client: Some(1),
            c_link_client_type: Some(0x20),
            c_link_server_type: Some(1),
            s_link_client_type: Some(0x20),
            s_link_server_type: Some(1),
        }],
    }
}

/// Build a GC-only `ServerQuery` (`can_be_server = false`, `can_be_client = true`).
pub fn query(address: &str, medium: UpgradeMedium) -> Vec<u8> {
    pb::LinkUpgradeFrame {
        upgrade_type: Some(UpgradeFrameKind::ServerQuery as u64),
        server_query: Some(pb::ServerQuery {
            config: Some(client_config(address, medium)),
            can_be_server: None,
            can_be_client: Some(1),
            flag4: medium.is_p2p().then_some(1),
            roles: medium.is_p2p().then(gc_only_role_frame),
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

pub fn introduction(
    device_id: &[u8],
    server_id: &[u8],
    address: &str,
    medium: UpgradeMedium,
) -> Vec<u8> {
    pb::LinkUpgradeFrame {
        upgrade_type: Some(UpgradeFrameKind::ClientIntroduction as u64),
        client_introduction: Some(pb::ClientIntroduction {
            device_id: Some(device_id.to_vec()),
            server_id: Some(server_id.to_vec()),
            version: Some(1),
            address: Some(address.to_owned()),
            config: Some(client_config(address, medium)),
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradeFrame {
    pub kind: u64,
}

impl UpgradeFrame {
    pub fn decode(data: &[u8]) -> Result<Self> {
        Ok(Self {
            kind: pb::LinkUpgradeFrame::decode(data)?.upgrade_type(),
        })
    }

    pub fn kind_enum(&self) -> Option<UpgradeFrameKind> {
        UpgradeFrameKind::from_u64(self.kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gc_server_query_roundtrips() {
        let gc_raw = query("aa:bb:cc:dd:ee:ff", UpgradeMedium::P2p);
        let gc = decode_server_query(&gc_raw).unwrap().unwrap();
        assert_eq!(gc.medium, MEDIUM_P2P);
        assert_eq!(gc.address, "aa:bb:cc:dd:ee:ff");
        assert!(!gc.can_be_server);
        assert!(gc.can_be_client);
        assert_eq!(gc.roles.len(), 1);
        assert_eq!(select_go_role_pair(&gc).unwrap().role_pair_type, 1);
    }

    #[test]
    fn server_available_roundtrips_through_upgrade_offer_decode() {
        let offer = ServerOffer {
            server_id: b"srv-0123456789ab".to_vec(),
            ssid: "DIRECT-ab-DESKTOP".into(),
            password: "PassWord123".into(),
            channel: 36,
            kcp_ip: Ipv4Addr::new(192, 168, 137, 1),
            kcp_port: 49152,
            server_mac: "aa:bb:cc:dd:ee:01".into(),
            role_pair_types: Some(32),
            role_pair: None,
        };
        let encoded = server_available(&offer);
        assert_eq!(query_medium(&encoded), Some(MEDIUM_P2P));
        assert_eq!(decode_server_query(&encoded).unwrap(), None);
        let decoded = UpgradeOffer::decode(&encoded).unwrap().unwrap();
        assert_eq!(decoded.server_id, offer.server_id);
        assert_eq!(decoded.medium, UpgradeMedium::P2p);
        assert_eq!(decoded.role_pair, Some(2));
        assert_eq!(decoded.wifi.ssid, offer.ssid);
        assert_eq!(decoded.wifi.password, offer.password);
        assert_eq!(decoded.wifi.channel, 36);
        assert_eq!(decoded.wifi.kcp_ip, offer.kcp_ip);
        assert_eq!(decoded.wifi.kcp_port, offer.kcp_port);
        assert_eq!(decoded.wifi.client_ip, None);
        assert_eq!(decoded.wifi.server_mac, offer.server_mac);
    }

    #[test]
    fn server_available_omits_zero_channel_and_empty_server_mac() {
        let offer = ServerOffer {
            server_id: b"srv-0123456789ab".to_vec(),
            ssid: "DIRECT-01234567".into(),
            password: "PassWord1234".into(),
            channel: 0,
            kcp_ip: Ipv4Addr::new(192, 168, 137, 1),
            kcp_port: 49152,
            server_mac: String::new(),
            role_pair_types: Some(32),
            role_pair: None,
        };
        let encoded = server_available(&offer);
        let frame = pb::LinkUpgradeFrame::decode(encoded.as_slice()).unwrap();
        let wifi = frame
            .server_available
            .unwrap()
            .config
            .unwrap()
            .wifi
            .unwrap();
        assert_eq!(wifi.channel, None);
        assert_eq!(wifi.server_mac, None);
    }

    #[test]
    fn client_introduction_preserves_absent_and_empty_server_ids() {
        // P2P v1: device ID, version and client config, with no field 2.
        let raw = b"\x08\x03\x22\x10\x0a\x08phone001\x18\x01\x2a\x02\x08\x20";
        let intro = decode_client_introduction(raw).unwrap().unwrap();
        assert_eq!(intro.server_id, None);
        assert_eq!(intro.device_id, b"phone001");
        assert_eq!(intro.medium, Some(MEDIUM_P2P));

        let raw = introduction(b"phone001", b"", "", UpgradeMedium::P2p);
        let intro = decode_client_introduction(&raw).unwrap().unwrap();
        assert_eq!(intro.server_id, Some(Vec::new()));
    }

    #[test]
    fn client_introduction_and_ack_roundtrip() {
        let raw = introduction(
            b"phone001",
            b"srv-0123456789ab",
            "de:ad:be:ef:00:01",
            UpgradeMedium::P2p,
        );
        assert!(!is_client_introduction_ack(&raw).unwrap());
        let intro = decode_client_introduction(&raw).unwrap().unwrap();
        assert_eq!(intro.device_id, b"phone001");
        assert_eq!(
            intro.server_id.as_deref(),
            Some(b"srv-0123456789ab".as_slice())
        );
        assert_eq!(intro.version, 1);
        assert_eq!(intro.address, "de:ad:be:ef:00:01");
        assert_eq!(intro.medium, Some(MEDIUM_P2P));

        let ack = client_introduction_ack();
        assert!(is_client_introduction_ack(&ack).unwrap());
        assert_eq!(decode_client_introduction(&ack).unwrap(), None);
    }
}

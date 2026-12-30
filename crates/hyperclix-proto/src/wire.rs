//! Frozen `prost`-generated protobuf wire types and Lyra mesh framing.
use crate::Result;
use anyhow::ensure;

pub mod lyra {
    include!(concat!(env!("OUT_DIR"), "/hyperclix.proto.lyra.rs"));
}

pub mod auth {
    include!(concat!(env!("OUT_DIR"), "/hyperclix.proto.auth.rs"));
}

pub mod mirror {
    include!(concat!(env!("OUT_DIR"), "/hyperclix.proto.mirror.rs"));
}

pub mod features {
    include!(concat!(env!("OUT_DIR"), "/hyperclix.proto.features.rs"));
}

/// Largest payload that fits the 16-bit mesh length field.
pub const MAX_MESH_PAYLOAD: usize = u16::MAX as usize - 4;

pub fn mesh(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 4);
    out.push((kind << 3) | 1);
    out.push(4);
    out.extend_from_slice(&((data.len() + 4) as u16).to_be_bytes());
    out.extend_from_slice(data);
    out
}

pub fn unmesh(data: &[u8]) -> Result<(u8, &[u8])> {
    ensure!(data.len() >= 4, "Truncated mesh header");
    let length = u16::from_be_bytes([data[2], data[3]]) as usize;
    let header = (data[1] & 15) as usize;
    ensure!(
        data.len() == length && header >= 4 && header <= length,
        "Incomplete mesh packet"
    );
    Ok((data[0] >> 3, &data[header..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{
        auth::{AuthFrame, make_suite},
        camera::{self, CameraEnvelope, HardwareInfo},
        clipboard::{ClipboardEnvelope, ClipboardTextRequest, KIND_TEXT_REQUEST},
        device::{
            NetworkDevice, NetworkDeviceExt, NetworkingMessage, PhysicalDevice,
            encode_networking_sync,
        },
        lyra::{LogicalBody, LogicalEnvelope, LogicalFrame, PhysicalBody, PhysicalFrame},
        mirror::{self as mirror_msg, FrameDecoder, ScreenCommand, ScreenUpdate},
        mishare::{self, FileSendEnvelope, FileSendRequestResponseBody},
        upgrade::{self, UpgradeFrame, UpgradeFrameKind, UpgradeMedium},
    };
    use prost::Message as _;
    use std::net::Ipv4Addr;

    #[test]
    fn wifi_capabilities_is_fixed32_little_endian() {
        let flags = 0x2080_0055u32;
        let raw = super::lyra::WifiCapabilities { flags: Some(flags) }.encode_to_vec();
        assert_eq!(raw.len(), 5);
        assert_eq!(raw[0], 0x0d); // field 1, wire type 5 (fixed32)
        assert_eq!(u32::from_le_bytes(raw[1..5].try_into().unwrap()), flags);
    }

    #[test]
    fn physical_sync_distinguishes_station_from_lan_group() {
        let wifi_raw = super::lyra::WifiCapabilities {
            flags: Some(0x2080_0055),
        }
        .encode_to_vec();
        let dev = PhysicalDevice {
            short_id: Some(b"abcd".to_vec()),
            version: Some(1),
            account_id: Some(b"12345".to_vec()),
            device_type: Some(4),
            name: Some("HyperClix".into()),
            supported_medium: Some(0x1a0),
            wifi_proto: Some(wifi_raw),
        };
        for (medium, group) in [(0x100, 0x80), (0x80, 0x80), (0x20, 0x20), (2, 2)] {
            let frame = PhysicalFrame::sync_request(1700000000, dev.clone(), medium);
            let decoded = PhysicalFrame::decode(&frame.encode()).unwrap();
            assert_eq!(decoded.id, 1);
            let PhysicalBody::SyncRequest(sync) = decoded.body else {
                panic!("expected physical sync request");
            };
            assert_eq!(sync.timestamp(), 1700000000);
            assert_eq!(sync.medium, Some(medium));
            assert_eq!(sync.medium_group, Some(group));
            assert_eq!(sync.device.as_ref(), Some(&dev));
        }
    }

    #[test]
    fn logical_ack_ok_emits_empty_ack_submessage() {
        let frame = LogicalFrame {
            local: 1,
            remote: 2,
            full: 0x0102,
            encrypted: true,
            body: LogicalBody::ack_ok(),
        };
        let bytes = frame.encode();
        let env = LogicalEnvelope::decode(&bytes).unwrap();
        assert_eq!(env.local, 1);
        assert_eq!(env.remote, 2);
        assert_eq!(env.full, 0x0102);
        assert!(env.encrypted);
        let pb_inner = lyra::LogicalInner::decode(env.body.as_slice()).unwrap();
        assert_eq!(pb_inner.kind(), 3);
        assert!(pb_inner.ack.is_some());
        let decoded = LogicalBody::decode_inner(&env.body).unwrap();
        assert_eq!(decoded, LogicalBody::ack_ok());
    }

    #[test]
    fn auth_pair_client_notify_encodes_flags_and_roundtrips() {
        let suite = make_suite(vec![0xaa; 16], 2, 3, vec![0xbb; 65]);
        let frame = AuthFrame::PairClientNotify {
            suite: suite.clone(),
        };
        let raw = frame.encode();
        assert!(!AuthFrame::is_certificate_envelope(&raw).unwrap());
        let decoded = AuthFrame::decode(&raw).unwrap();
        assert_eq!(decoded, AuthFrame::PairClientNotify { suite });
        let pb_env = auth::AuthEnvelope::decode(raw.as_slice()).unwrap();
        let notify = pb_env.pair.unwrap().notify.unwrap();
        assert_eq!(notify.flag2.unwrap().encode_to_vec(), &[8, 1]);
        assert_eq!(notify.flag3.unwrap().encode_to_vec(), &[8, 1]);
    }

    #[test]
    fn upgrade_gc_only_query_omits_can_be_server() {
        let raw = upgrade::query("da:80:83:a7:60:d9", UpgradeMedium::P2p);
        let parsed = UpgradeFrame::decode(&raw).unwrap();
        assert_eq!(parsed.kind_enum(), Some(UpgradeFrameKind::ServerQuery));
        assert_eq!(upgrade::query_medium(&raw), Some(32));
        let pb_frame = lyra::LinkUpgradeFrame::decode(raw.as_slice()).unwrap();
        let q = pb_frame.server_query.unwrap();
        assert_eq!(q.can_be_server, None);
        assert_eq!(q.can_be_client, Some(1));
        assert_eq!(q.roles.unwrap().entries[0].can_be_server, None);
    }

    #[test]
    fn mirror_app_command() {
        let mut dec = FrameDecoder::default();
        let app_cmd = ScreenCommand::App {
            package: "com.example.app".into(),
            width: 1200,
            height: 2668,
            density: 480,
            screen_id: 0,
            resize: false,
            prefer_phone_ime: false,
        }
        .encode();
        let frames = dec.feed(&app_cmd).unwrap();
        let pb_app = super::mirror::AppCommandMsg::decode(frames[0].payload.as_slice()).unwrap();
        assert_eq!(pb_app.command, Some(2));
        assert_eq!(pb_app.width, Some(1200));
        assert_eq!(pb_app.height, Some(2668));
        assert_eq!(pb_app.density, Some(480));
        assert_eq!(pb_app.is_portrait, Some(true));

        let full_app = ScreenCommand::App {
            package: "com.example.app".into(),
            width: 0,
            height: 0,
            density: 0,
            screen_id: 0,
            resize: false,
            prefer_phone_ime: false,
        }
        .encode();
        let frames = dec.feed(&full_app).unwrap();
        let pb_full = super::mirror::AppCommandMsg::decode(frames[0].payload.as_slice()).unwrap();
        assert_eq!(pb_full.command, Some(0));
        assert_eq!(pb_full.width, None);
        assert_eq!(pb_full.height, None);
        assert_eq!(pb_full.density, None);
        assert_eq!(pb_full.is_portrait, None);

        let resize_app = ScreenCommand::App {
            package: "com.example.app".into(),
            width: 900,
            height: 1600,
            density: 0,
            screen_id: 1,
            resize: true,
            prefer_phone_ime: false,
        }
        .encode();
        let frames = dec.feed(&resize_app).unwrap();
        let pb_resize = super::mirror::AppCommandMsg::decode(frames[0].payload.as_slice()).unwrap();
        assert_eq!(pb_resize.command, Some(2));
        assert_eq!(pb_resize.resize, Some(true));
        assert_eq!(pb_resize.density, None);

        let destroy_cmd = ScreenCommand::Destroy {
            session_id: 9,
            screen_id: 1,
        }
        .encode();
        let frames = dec.feed(&destroy_cmd).unwrap();
        assert_eq!(frames[0].message_type, mirror_msg::TYPE_SCREEN_COMMAND);
        let pb_destroy =
            super::mirror::ScreenCommandMsg::decode(frames[0].payload.as_slice()).unwrap();
        assert_eq!(pb_destroy.command, Some(5));
        assert_eq!(pb_destroy.session_id, Some(9));
        assert_eq!(pb_destroy.screen_id, Some(1));

        let update_raw = super::mirror::ScreenUpdate {
            session_id: Some(7),
            volume: Some(0),
            supports_volume: Some(true),
            ..Default::default()
        }
        .encode_to_vec();
        let update = ScreenUpdate::decode(update_raw.as_slice()).unwrap();
        assert!(update.volume.is_some());
        assert_eq!(update.volume(), 0);
        assert!(update.supports_volume.is_some());
        assert!(update.supports_volume());
    }

    #[test]
    fn explicit_zero_discriminators_in_features() {
        // Clipboard TextRequest has kind = 0 and must emit field 1 explicitly.
        let clip_raw = ClipboardEnvelope {
            kind: Some(KIND_TEXT_REQUEST),
            text_request: Some(ClipboardTextRequest {
                sequence: Some(0),
                item: Some(0),
                code: Some(0),
            }),
            ..Default::default()
        }
        .encode_to_vec();
        let pb_clip = features::ClipboardEnvelope::decode(clip_raw.as_slice()).unwrap();
        assert_eq!(pb_clip.kind, Some(0));
        assert_eq!(pb_clip.text_request.unwrap().sequence(), 0);

        // MiShare request_response must explicitly emit reject_reason = 0.
        let resp_raw = mishare::request_response(42);
        let env = FileSendEnvelope::decode(resp_raw.as_slice()).unwrap();
        let pb_resp = FileSendRequestResponseBody::decode(env.body()).unwrap();
        assert_eq!(pb_resp.reject_reason, Some(0));
        assert_eq!(pb_resp.request_id(), 42);
        assert_eq!(pb_resp.reject_reason(), 0);

        // Camera hardware_message must explicitly emit packet_type = 0.
        let cam_raw = camera::hardware_message("own1", &HardwareInfo::default(), 4, 5);
        let pb_cam = CameraEnvelope::decode(cam_raw.as_slice()).unwrap();
        assert_eq!(pb_cam.packet_type, Some(0));
        assert_eq!(pb_cam.body.unwrap().action(), 5);
    }

    #[test]
    fn network_device_fields_25_35_36_roundtrip() {
        let dev = NetworkDevice {
            name: Some("Phone".into()),
            device_type: Some(3),
            full_id: Some(b"full".to_vec()),
            account_id: Some(b"acct".to_vec()),
            service_version: Some(0),
            services: Vec::new(),
            group: None,
            region: Some("CN".into()),
            market_name: Some("Xiaomi 14".into()),
            supported_medium: Some(0xa0),
            short_id: Some("abcd".into()),
            lan_port: Some(34886),
            lan_ip: Some(b"192.168.1.20".to_vec()),
            wifi_ssid: Some(b"HomeWiFi".to_vec()),
        };
        let raw = encode_networking_sync(1, &dev);
        match NetworkingMessage::decode(&raw).unwrap() {
            NetworkingMessage::Sync { version, device } => {
                assert_eq!(version, 1);
                assert_eq!(device, dev);
                assert_eq!(device.lan_port_u16(), Some(34886));
                assert_eq!(device.lan_ip_addr(), Some(Ipv4Addr::new(192, 168, 1, 20)));
                assert_eq!(device.wifi_ssid_str().as_deref(), Some("HomeWiFi"));
            }
            other => panic!("unexpected networking message: {other:?}"),
        }
    }
}

//! Camera hardware metadata envelopes backed by `features.proto`.
use crate::Result;
use crate::epoch_ms;
pub use crate::wire::features::{CameraBody, CameraEnvelope, HardwareInfo};
use anyhow::Context;
use prost::Message as _;

pub const METADATA_CATEGORY: &str = "CATEG:com.xiaomi.dist.hardware.service:hardware_service:cmd";
pub const COMMAND_VERSION: [u8; 4] = [1; 4];
pub const QUERY_REQUEST: u64 = 3;
pub const QUERY_REPLY: u64 = 4;
pub const BIND_REQUEST: u64 = 5;
pub const BIND_REPLY: u64 = 6;
pub const UNBIND_REQUEST: u64 = 7;
pub const UNBIND_REPLY: u64 = 8;
pub const RESET_DEFAULT_REQUEST: u64 = 11;
pub const RESET_DEFAULT_REPLY: u64 = 12;

pub fn metadata_request(own_id: &str, device_type: u64) -> Vec<u8> {
    CameraEnvelope {
        version: Some(1),
        own_id: Some(own_id.to_owned()),
        timestamp: Some(epoch_ms()),
        category: Some(METADATA_CATEGORY.to_owned()),
        seq_id: Some(1),
        packet_type: Some(1),
        response_code: None,
        body: Some(CameraBody {
            code: Some(3000011),
            action: Some(QUERY_REQUEST),
            device_type: Some(device_type),
            service_name: Some("HardwareService".to_owned()),
            ..Default::default()
        }),
    }
    .encode_to_vec()
}

pub fn hardware_message(
    own_id: &str,
    hardware: &HardwareInfo,
    device_type: u64,
    action: u64,
) -> Vec<u8> {
    // SET_DEFAULT/RESET_DEFAULT are one-way MESSAGE packets (packet_type = 0).
    let mut normalized = hardware.clone();
    normalized.kind.get_or_insert(0);
    normalized.device_type.get_or_insert(0);
    CameraEnvelope {
        version: Some(1),
        own_id: Some(own_id.to_owned()),
        timestamp: Some(epoch_ms()),
        category: Some(METADATA_CATEGORY.to_owned()),
        seq_id: None,
        packet_type: Some(0),
        response_code: None,
        body: Some(CameraBody {
            code: Some(3000011),
            action: Some(action),
            sub_action: (action == BIND_REQUEST).then_some(1),
            device_type: Some(device_type),
            service_name: Some("HardwareService".to_owned()),
            flag: Some(1),
            hardware: vec![normalized],
            status: None,
        }),
    }
    .encode_to_vec()
}

/// Hardware metadata response carrying local distributed hardware descriptors.
pub fn metadata_response(
    own_id: &str,
    seq_id: u64,
    device_type: u64,
    action: u64,
    status: u64,
    hardware: Vec<HardwareInfo>,
) -> Vec<u8> {
    let count = (!hardware.is_empty()).then_some(hardware.len() as u64);
    CameraEnvelope {
        version: Some(1),
        own_id: Some(own_id.to_owned()),
        timestamp: Some(epoch_ms()),
        category: Some(METADATA_CATEGORY.to_owned()),
        seq_id: (seq_id != 0).then_some(seq_id),
        packet_type: Some(2),
        response_code: Some(1),
        body: Some(CameraBody {
            code: Some(3000011),
            action: Some(action),
            device_type: Some(device_type),
            service_name: Some("HardwareService".to_owned()),
            flag: count,
            status: (status != 0).then_some(status),
            hardware,
            ..Default::default()
        }),
    }
    .encode_to_vec()
}

/// One-way message (`packet_type = 0`) acknowledging hardware association actions (6, 8, 12).
pub fn hardware_association_reply(
    own_id: &str,
    device_type: u64,
    action: u64,
    hardware: Vec<HardwareInfo>,
    status: u64,
) -> Vec<u8> {
    CameraEnvelope {
        version: Some(1),
        own_id: Some(own_id.to_owned()),
        timestamp: Some(epoch_ms()),
        category: Some(METADATA_CATEGORY.to_owned()),
        seq_id: None,
        packet_type: Some(0),
        response_code: None,
        body: Some(CameraBody {
            code: Some(3000011),
            action: Some(action),
            device_type: Some(device_type),
            service_name: Some("HardwareService".to_owned()),
            flag: Some(hardware.len() as u64),
            hardware,
            status: Some(status),
            ..Default::default()
        }),
    }
    .encode_to_vec()
}

pub fn hardware_from_envelope(env: &CameraEnvelope, index: usize) -> Result<HardwareInfo> {
    let body = env.body.as_ref().context("Camera envelope missing body")?;
    let mut hardware = body
        .hardware
        .get(index)
        .cloned()
        .context("Phone did not expose the selected camera hardware")?;
    if hardware.device_id().is_empty() && !env.own_id().is_empty() {
        hardware.device_id = env.own_id.clone();
    }
    if hardware.device_type() == 0 && body.device_type() != 0 {
        hardware.device_type = body.device_type;
    }
    Ok(hardware)
}

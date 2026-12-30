//! Cross-device calling relay and distributed audio JSON-RPC wire formats.
use crate::Result;
use crate::messages::camera::HardwareInfo;
use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};

/// 4-byte little-endian service version advertised on `com.windows.phone:relayCall`.
pub const RELAY_SERVICE_VERSION: [u8; 4] = 1u32.to_le_bytes();

/// Call state codes used in `update_call_state`.
pub mod telecom_state {
    pub const INITIALIZING: i32 = 0;
    pub const NEW: i32 = 1;
    pub const RINGING: i32 = 2;
    pub const ACTIVE: i32 = 4;
    pub const HOLDING: i32 = 5;
    pub const DISCONNECTED: i32 = 6;
}

/// Release reason codes for call handoff.
pub mod release_reason {
    pub const RELAY_END: i32 = 7;
}

/// Remote call operation codes (`operateType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum CallOperate {
    Answer = 0,
    Reject = 1,
    Disconnect = 2,
    Hold = 3,
    Unhold = 4,
    Silence = 5,
}

/// Decoded `relay://<method>:<id>/(request|response)?<json>` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayFrame {
    pub method: String,
    pub method_id: u32,
    pub is_response: bool,
    pub payload_json: String,
}

impl RelayFrame {
    pub fn request(
        method: impl Into<String>,
        method_id: u32,
        payload: &impl Serialize,
    ) -> Result<Self> {
        Ok(Self {
            method: method.into(),
            method_id,
            is_response: false,
            payload_json: serde_json::to_string(payload)?,
        })
    }

    pub fn response(
        method: impl Into<String>,
        method_id: u32,
        payload: &impl Serialize,
    ) -> Result<Self> {
        Ok(Self {
            method: method.into(),
            method_id,
            is_response: true,
            payload_json: serde_json::to_string(payload)?,
        })
    }

    pub fn encode(&self) -> String {
        let kind = if self.is_response {
            "response"
        } else {
            "request"
        };
        format!(
            "relay://{}:{}/{kind}?{}",
            self.method, self.method_id, self.payload_json
        )
    }

    pub fn decode(raw: &str) -> Result<Self> {
        let rest = raw
            .trim()
            .strip_prefix("relay://")
            .context("relay frame missing relay:// scheme")?;
        let (authority, tail) = rest
            .split_once('/')
            .context("relay frame missing path separator")?;
        let (method, id_str) = authority
            .split_once(':')
            .context("relay frame missing method id")?;
        ensure!(!method.is_empty(), "relay frame has empty method");
        let method_id: u32 = id_str.parse().context("invalid relay method id")?;
        let (kind, payload_json) = tail
            .split_once('?')
            .context("relay frame missing JSON query payload")?;
        let is_response = match kind {
            "request" => false,
            "response" => true,
            other => bail!("unknown relay frame kind: {other}"),
        };
        Ok(Self {
            method: method.to_owned(),
            method_id,
            is_response,
            payload_json: payload_json.to_owned(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayRingRequest {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub request_device_id: String,
    #[serde(default)]
    pub host_device_name: String,
    #[serde(default)]
    pub telecom_call_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayTransferRequest {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub request_device_id: String,
    #[serde(default)]
    pub host_device_name: String,
    #[serde(default)]
    pub connect_time_millis: i64,
    #[serde(default)]
    pub connect_duration: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayCallStateRequest {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub request_device_id: String,
    #[serde(default)]
    pub call_state: i32,
    #[serde(default)]
    pub disconnect_code: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayCallInfoRequest {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub request_device_id: String,
    #[serde(default)]
    pub contact_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayOperateRequest {
    pub address: String,
    pub request_device_id: String,
    pub operate_type: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayReleaseRequest {
    pub address: String,
    pub request_device_id: String,
    pub release_type: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayCallStateIdleRequest {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub request_device_id: String,
    #[serde(default)]
    pub call_state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayResponse {
    pub code: i32,
    pub msg: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub response_device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_device_name: Option<String>,
}

impl RelayResponse {
    pub fn ok(address: impl Into<String>, response_device_id: impl Into<String>) -> Self {
        Self {
            code: 200,
            msg: "ok".to_owned(),
            address: address.into(),
            response_device_id: response_device_id.into(),
            host_device_name: None,
        }
    }
}

/// Parameter payload exchanged by `com.miui.audiomonitor:DistAudioService` JSON-RPC methods.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DistAudioParams {
    #[serde(default)]
    pub bit_depth: u32,
    #[serde(default)]
    pub channels: u32,
    #[serde(default)]
    pub dynamic_change: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypt_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub sample_rate: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DistAudioObject {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<DistAudioParams>,
    #[serde(default)]
    pub return_status: bool,
}

/// Extract `DistAudioObject` from JSON-RPC `params` (supports both single object and 1-element array).
pub fn parse_dist_audio_param(params: &serde_json::Value) -> Result<DistAudioObject> {
    let target = match params {
        serde_json::Value::Array(items) => items.first().unwrap_or(&serde_json::Value::Null),
        other => other,
    };
    if target.is_null() {
        return Ok(DistAudioObject::default());
    }
    serde_json::from_value(target.clone()).context("invalid DistAudioObject JSON-RPC param")
}

/// Local virtual microphone (type 3) and speaker (type 4) descriptors for distributed audio.
pub fn dist_audio_hardware(own_id: &str, device_name: &str, device_type: u64) -> Vec<HardwareInfo> {
    const OWNER: &str = "com.xiaomi.distaudio";
    const SPEAKER_ATTR: &str =
        r#"{"version":1,"defaults":{"params":[{"channels":1,"bitDepth":16,"sampleRate":16000}]}}"#;
    const MIC_ATTR: &str = r#"{"version":1,"defaults":{"params":[{"channels":1,"bitDepth":16,"sampleRate":16000},{"channels":2,"bitDepth":16,"sampleRate":8000}]}}"#;
    vec![
        HardwareInfo {
            id: Some(format!("{own_id}_speaker")),
            owner: Some(OWNER.to_owned()),
            kind: Some(4),
            property: Some(String::new()),
            attributes: Some(SPEAKER_ATTR.to_owned()),
            device_id: Some(own_id.to_owned()),
            device_name: Some(device_name.to_owned()),
            device_type: Some(device_type),
        },
        HardwareInfo {
            id: Some(format!("{own_id}_mic")),
            owner: Some(OWNER.to_owned()),
            kind: Some(3),
            property: Some(String::new()),
            attributes: Some(MIC_ATTR.to_owned()),
            device_id: Some(own_id.to_owned()),
            device_name: Some(device_name.to_owned()),
            device_type: Some(device_type),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::camera::{CameraEnvelope, hardware_association_reply, metadata_response};
    use prost::Message as _;

    #[test]
    fn relay_frame_round_trip() {
        let req = RelayOperateRequest {
            address: "10086".into(),
            request_device_id: "ABCD1234".into(),
            operate_type: CallOperate::Answer as i32,
        };
        let encoded = RelayFrame::request("operate", 10421, &req)
            .unwrap()
            .encode();
        assert!(encoded.starts_with("relay://operate:10421/request?{"));
        let decoded = RelayFrame::decode(&encoded).unwrap();
        assert_eq!(decoded.method, "operate");
        assert_eq!(decoded.method_id, 10421);
        assert!(!decoded.is_response);
        let parsed: RelayOperateRequest = serde_json::from_str(&decoded.payload_json).unwrap();
        assert_eq!(parsed.address, "10086");
        assert_eq!(parsed.operate_type, 0);

        let resp = RelayFrame::response("ring", 10421, &RelayResponse::ok("10086", "ABCD1234"))
            .unwrap()
            .encode();
        let decoded_resp = RelayFrame::decode(&resp).unwrap();
        assert!(decoded_resp.is_response);
        let parsed_resp: RelayResponse = serde_json::from_str(&decoded_resp.payload_json).unwrap();
        assert_eq!(parsed_resp.code, 200);
    }

    #[test]
    fn dist_audio_param_accepts_object_and_array() {
        let obj = serde_json::json!({
            "speakerId": "DEV1",
            "params": {
                "ip": "192.168.1.50",
                "port": 17236,
                "encryptKey": "AAAAAAAAAAAAAAAAAAAAAA==",
                "sampleRate": 16000,
                "channels": 1,
                "bitDepth": 16
            }
        });
        let a = parse_dist_audio_param(&obj).unwrap();
        let b = parse_dist_audio_param(&serde_json::Value::Array(vec![obj])).unwrap();
        assert_eq!(a.speaker_id.as_deref(), Some("DEV1"));
        assert_eq!(b.params.unwrap().port, 17236);
    }

    #[test]
    fn dist_audio_hardware_encodes_mic_and_speaker() {
        let hw = dist_audio_hardware("DEV1", "Desktop PC", 4);
        assert_eq!(hw.len(), 2);
        let bytes = metadata_response("DEV1", 9, 4, 4, 0, hw.clone());
        let env = CameraEnvelope::decode(bytes.as_slice()).unwrap();
        let body = env.body.unwrap();
        assert_eq!(body.flag, Some(2));
        assert_eq!(body.hardware.len(), 2);
        assert_eq!(body.hardware[0].kind(), 4);
        assert_eq!(body.hardware[1].kind(), 3);

        let assoc_bytes = hardware_association_reply("DEV1", 4, 6, hw, 4);
        let assoc_env = CameraEnvelope::decode(assoc_bytes.as_slice()).unwrap();
        assert_eq!(assoc_env.packet_type, Some(0));
        assert_eq!(assoc_env.response_code, None);
        assert_eq!(assoc_env.seq_id, None);
        let assoc_body = assoc_env.body.unwrap();
        assert_eq!(assoc_body.action, Some(6));
        assert_eq!(assoc_body.status, Some(4));
        assert_eq!(assoc_body.flag, Some(2));
        assert_eq!(assoc_body.hardware.len(), 2);
    }
}

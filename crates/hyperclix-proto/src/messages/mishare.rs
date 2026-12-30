//! File transfer control envelopes backed by `features.proto`.
pub use crate::wire::features::{
    FileSendCancelBody, FileSendCompleteRequestBody, FileSendCompleteResponseBody,
    FileSendEnvelope, FileSendRequestBody, FileSendRequestResponseBody, WireFileInfo,
};
use prost::Message as _;

/// Control envelope tag values.
pub const TAG_REQUEST: u64 = 1;
pub const TAG_REQUEST_RESPONSE: u64 = 2;
pub const TAG_CANCEL: u64 = 3;
pub const TAG_CANCEL_RESPONSE: u64 = 4;
pub const TAG_COMPLETE: u64 = 7;
pub const TAG_COMPLETE_RESPONSE: u64 = 8;

fn wrap_envelope(tag: u64, body: Vec<u8>, version: i32) -> Vec<u8> {
    FileSendEnvelope {
        tag: (tag != 0).then_some(tag as i32),
        body: (!body.is_empty()).then_some(body),
        version: (version != 0).then_some(version),
    }
    .encode_to_vec()
}

pub fn request_envelope(
    request_id: i32,
    device_name: String,
    job_id: String,
    files: Vec<WireFileInfo>,
) -> Vec<u8> {
    let body = FileSendRequestBody {
        request_id: Some(request_id),
        device_name: Some(device_name),
        job_id: Some(job_id),
        files,
    }
    .encode_to_vec();
    wrap_envelope(TAG_REQUEST, body, 1)
}

/// Accept every file of the request (`reject_reason = 0`).
pub fn request_response(request_id: i32) -> Vec<u8> {
    let body = FileSendRequestResponseBody {
        request_id: (request_id != 0).then_some(request_id),
        reject_reason: Some(0),
    }
    .encode_to_vec();
    wrap_envelope(TAG_REQUEST_RESPONSE, body, 1)
}

/// Receiver completion response carrying `requestId` and `action = "wifi"`.
pub fn complete_response(request_id: i32) -> Vec<u8> {
    let body = FileSendCompleteResponseBody {
        request_id: (request_id != 0).then_some(request_id),
        action: Some("wifi".to_owned()),
    }
    .encode_to_vec();
    wrap_envelope(TAG_COMPLETE_RESPONSE, body, 1)
}

pub fn complete_request(request_id: i32, job_id: Option<&str>) -> Vec<u8> {
    match job_id {
        Some(job_id) => {
            let body = FileSendCompleteRequestBody {
                request_id: Some(request_id),
                job_id: Some(job_id.to_owned()),
            }
            .encode_to_vec();
            wrap_envelope(TAG_COMPLETE, body, 1)
        }
        None => wrap_envelope(TAG_COMPLETE, Vec::new(), 0),
    }
}

pub fn cancel_request(request_id: i32) -> Vec<u8> {
    let body = FileSendCancelBody {
        request_id: (request_id != 0).then_some(request_id),
        reason: Some(0),
    }
    .encode_to_vec();
    wrap_envelope(TAG_CANCEL, body, 1)
}

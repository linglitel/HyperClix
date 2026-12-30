//! Typed CAST/Mirror framing backed directly by `prost` types from `mirror.proto`.
use crate::Result;
use crate::wire::mirror as pb;
pub use crate::wire::mirror::{
    AudioFocusMsg, DragMsg, InputMsg, KeyData, MouseInputMsg, RecentAppsMsg, RelayAppIntent,
    RelayApplication, RelayBrowser, RelayOffice, ScreenAckMsg, ScreenCommandMsg, ScreenUpdate,
    SimpleEventMsg, VolumeSetMsg,
};
use anyhow::ensure;
use bytes::{Buf, BytesMut};
use prost::Message as _;

pub const TYPE_HEARTBEAT: u8 = 0;
pub const TYPE_MOUSE: u8 = 3;
pub const TYPE_INPUT: u8 = 4;
pub const TYPE_SCREEN: u8 = 5;
pub const TYPE_DRAG: u8 = 8;
pub const TYPE_SCREEN_COMMAND: u8 = 12;
pub const TYPE_SIMPLE_EVENT: u8 = 18;
pub const TYPE_RELAY_APP: u8 = 22;
pub const TYPE_RELAY_OFFICE: u8 = 23;
pub const TYPE_RELAY_APP_INTENT: u8 = 30;
pub const TYPE_RELAY_BROWSER: u8 = 32;
pub const TYPE_AUDIO_FOCUS: u8 = 46;
pub const TYPE_VOLUME_SET: u8 = 53;
pub const TYPE_APP_COMMAND: u8 = 62;
pub const TYPE_RECENT_APPS: u8 = 72;

#[derive(Clone, Debug)]
pub struct Frame {
    pub message_type: u8,
    pub payload: Vec<u8>,
}

pub fn frame(message_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 5);
    out.push(message_type);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn frame_msg<M: prost::Message>(message_type: u8, msg: &M) -> Vec<u8> {
    frame(message_type, &msg.encode_to_vec())
}

#[derive(Default)]
pub struct FrameDecoder {
    buffer: BytesMut,
}

impl FrameDecoder {
    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<Frame>> {
        self.buffer.extend_from_slice(data);
        let mut out = Vec::new();
        while self.buffer.len() >= 5 {
            let size = u32::from_le_bytes(self.buffer[1..5].try_into()?) as usize;
            ensure!(
                size <= 16 * 1024 * 1024,
                "Mirror payload exceeds protocol limit"
            );
            if self.buffer.len() < 5 + size {
                break;
            }
            let message_type = self.buffer[0];
            self.buffer.advance(5);
            let payload = self.buffer.split_to(size).to_vec();
            out.push(Frame {
                message_type,
                payload,
            });
        }
        Ok(out)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScreenCommand {
    Desktop,
    App {
        package: String,
        width: u32,
        height: u32,
        density: u32,
        screen_id: u32,
        resize: bool,
        prefer_phone_ime: bool,
    },
    Destroy {
        session_id: u64,
        screen_id: u32,
    },
    Close {
        session_id: u64,
        screen_id: u32,
    },
}

/// Screen command response for a phone-initiated "send app" prepare.
pub fn open_mirror_from_send_app() -> Vec<u8> {
    frame_msg(
        TYPE_SCREEN_COMMAND,
        &pb::ScreenCommandMsg {
            command: Some(4),
            reason: Some(6),
            ..Default::default()
        },
    )
}

impl ScreenCommand {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Desktop => frame_msg(
                TYPE_SCREEN_COMMAND,
                &pb::ScreenCommandMsg {
                    command: Some(4),
                    ..Default::default()
                },
            ),
            Self::App {
                package,
                width,
                height,
                density,
                screen_id,
                resize,
                prefer_phone_ime,
            } => {
                let full_phone = *width == 0 && *height == 0 && !*resize;
                frame_msg(
                    TYPE_APP_COMMAND,
                    &pb::AppCommandMsg {
                        command: Some(if full_phone { 0 } else { 2 }),
                        is_portrait: (!full_phone && *height >= *width).then_some(true),
                        resize: (*resize).then_some(true),
                        package: Some(package.clone()),
                        width: (*width != 0).then_some(*width),
                        height: (*height != 0).then_some(*height),
                        screen_id: (*screen_id != 0).then_some(*screen_id),
                        density: (*density != 0).then_some(*density),
                        prefer_phone_ime: (*prefer_phone_ime).then_some(true),
                    },
                )
            }
            Self::Destroy {
                session_id,
                screen_id,
            } => frame_msg(
                TYPE_SCREEN_COMMAND,
                &pb::ScreenCommandMsg {
                    session_id: (*session_id != 0).then_some(*session_id),
                    screen_id: (*screen_id != 0).then_some(*screen_id),
                    command: Some(5),
                    ..Default::default()
                },
            ),
            Self::Close {
                session_id,
                screen_id,
            } => frame_msg(
                TYPE_SCREEN_COMMAND,
                &pb::ScreenCommandMsg {
                    session_id: (*session_id != 0).then_some(*session_id),
                    screen_id: (*screen_id != 0).then_some(*screen_id),
                    ..Default::default()
                },
            ),
        }
    }
}

pub fn screen_ack(session_id: u64, screen_id: u32) -> Vec<u8> {
    frame_msg(
        TYPE_SCREEN,
        &pb::ScreenAckMsg {
            session_id: (session_id != 0).then_some(session_id),
            screen_id: (screen_id != 0).then_some(screen_id),
            update_flag: Some(1),
        },
    )
}

pub fn mouse_input(
    session_id: u64,
    screen_id: u32,
    action: u32,
    state: u32,
    x: i32,
    y: i32,
    scroll: i32,
) -> Vec<u8> {
    frame_msg(
        TYPE_MOUSE,
        &pb::MouseInputMsg {
            session_id: (session_id != 0).then_some(session_id),
            screen_id: (screen_id != 0).then_some(screen_id),
            action: (action != 0).then_some(action),
            state: (state != 0).then_some(state),
            x: (x != 0).then_some(x),
            y: (y != 0).then_some(y),
            scroll: (scroll != 0).then_some(scroll),
        },
    )
}

pub fn key_input(session_id: u64, screen_id: u32, code: u32, meta: u32, down: bool) -> Vec<u8> {
    frame_msg(
        TYPE_INPUT,
        &pb::InputMsg {
            session_id: (session_id != 0).then_some(session_id),
            screen_id: (screen_id != 0).then_some(screen_id),
            key: Some(pb::KeyData {
                code: Some(code),
                meta: (meta != 0).then_some(meta),
                down: down.then_some(true),
            }),
            text: None,
            kind: Some(1),
        },
    )
}

pub fn text_input(session_id: u64, screen_id: u32, text: String) -> Vec<u8> {
    frame_msg(
        TYPE_INPUT,
        &pb::InputMsg {
            session_id: (session_id != 0).then_some(session_id),
            screen_id: (screen_id != 0).then_some(screen_id),
            key: None,
            text: Some(text),
            kind: None,
        },
    )
}

pub fn audio_focus_sync(session_id: u64, screen_id: u32) -> Vec<u8> {
    frame_msg(
        TYPE_AUDIO_FOCUS,
        &pb::AudioFocusMsg {
            session_id: (session_id != 0).then_some(session_id),
            screen_id: (screen_id != 0).then_some(screen_id),
            update_flag: Some(1),
            ..Default::default()
        },
    )
}

pub fn simple_event(session_id: u64, event: u32, int_value: i32) -> Vec<u8> {
    frame_msg(
        TYPE_SIMPLE_EVENT,
        &pb::SimpleEventMsg {
            session_id: (session_id != 0).then_some(session_id),
            event: Some(event),
            int_value: Some(int_value),
        },
    )
}

pub fn recent_apps_request() -> Vec<u8> {
    frame_msg(
        TYPE_RECENT_APPS,
        &pb::RecentAppsMsg {
            clip: None,
            command: Some(1),
        },
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentApp {
    pub package: String,
    pub name: String,
    pub icon: Vec<u8>,
}

pub fn decode_recent_apps(payload: &[u8]) -> Result<Vec<RecentApp>> {
    let response = pb::RecentAppsMsg::decode(payload)?;
    ensure!(response.command() == 2, "unexpected recent-apps response");
    let clip = response.clip.unwrap_or_default();
    let names: Vec<String> = clip
        .names
        .into_iter()
        .map(|entry| entry.name.unwrap_or_default())
        .collect();
    let mut apps = Vec::new();
    for (index, app) in clip.apps.into_iter().enumerate() {
        let package = app.package.unwrap_or_default();
        let name = names
            .get(index)
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| package.clone());
        apps.push(RecentApp {
            package,
            name,
            icon: app.icon.unwrap_or_default(),
        });
    }
    Ok(apps)
}

const RELAY_TRACK_TIME_TAG: u32 = 8;

/// Decode `RelayApplication`, tolerating peers (such as HyperOS 3) that encode
/// field 8 (`track_time`) as a varint instead of a nested `RelayTrackTime` message.
pub fn decode_relay_application(payload: &[u8]) -> Result<RelayApplication> {
    match RelayApplication::decode(payload) {
        Ok(app) => Ok(app),
        Err(orig) => {
            use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};

            let mut cur = payload;
            let mut filtered = Vec::with_capacity(payload.len());
            let mut stripped = false;
            let ctx = DecodeContext::default();
            while !cur.is_empty() {
                let start = cur;
                let (tag, wire) = decode_key(&mut cur)?;
                if tag == RELAY_TRACK_TIME_TAG && wire == WireType::Varint {
                    let _ = decode_varint(&mut cur)?;
                    stripped = true;
                    continue;
                }
                skip_field(wire, tag, &mut cur, ctx.clone())?;
                filtered.extend_from_slice(&start[..start.len() - cur.len()]);
            }
            if !stripped {
                return Err(orig.into());
            }
            Ok(RelayApplication::decode(filtered.as_slice())?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::encoding::{WireType, encode_key, encode_varint};

    #[test]
    fn decode_relay_application_accepts_nested_and_varint_track_time() {
        let base = RelayApplication {
            app_name: Some("Gallery".into()),
            process_name: Some("com.example.gallery".into()),
            kind: Some(1),
            is_relay: Some(true),
            support_sub_screen: Some(true),
            ..Default::default()
        };

        let mut nested = base.clone();
        nested.track_time = Some(pb::RelayTrackTime {
            start_time: Some(100),
            send_time: Some(200),
        });
        assert_eq!(
            decode_relay_application(&nested.encode_to_vec()).unwrap(),
            nested
        );

        let mut with_varint = base.encode_to_vec();
        encode_key(RELAY_TRACK_TIME_TAG, WireType::Varint, &mut with_varint);
        encode_varint(1_734_250_000_000, &mut with_varint);
        assert!(RelayApplication::decode(with_varint.as_slice()).is_err());
        assert_eq!(decode_relay_application(&with_varint).unwrap(), base);

        let mut invalid = Vec::new();
        encode_key(1, WireType::Varint, &mut invalid);
        encode_varint(42, &mut invalid);
        assert!(decode_relay_application(&invalid).is_err());
    }
}

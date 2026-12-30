//! Desktop & app screen mirroring control, direct input, drag-drop, and HTTPS resource server.
mod drop;
mod input;
mod resource;
mod screen;

pub use drop::DropReceipt;
pub use input::MouseAction;
pub use screen::Screen;

use std::net::Ipv4Addr;

#[derive(Clone, Debug, Default)]
pub struct AppOptions {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub density: Option<u32>,
    pub prefer_phone_ime: bool,
}

#[derive(Clone, Debug)]
pub struct ScreenConfig {
    pub phone_ip: Ipv4Addr,
    pub screen_id: u32,
    pub session_id: u64,
    pub port: u16,
    pub width: u32,
    pub height: u32,
    pub real_width: u32,
    pub real_height: u32,
    pub landscape: bool,
    pub app_name: String,
    pub configuration: u32,
    pub support_max: u32,
    pub supports_volume: bool,
    pub volume_value: i32,
}

#[derive(Clone, Debug)]
pub struct AudioFocus {
    pub screen_id: u32,
    pub muted: bool,
    pub channel_type: u32,
    pub focus_gain: u32,
    pub usage: u32,
    pub package_name: String,
    pub client_id: String,
}

#[derive(Clone, Debug)]
pub enum ScreenEvent {
    ConfigChanged(ScreenConfig),
    AudioFocusChanged(AudioFocus),
    Closed(String),
    Error(String),
}

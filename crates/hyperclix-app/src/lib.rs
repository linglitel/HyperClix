//! In-process HyperClix application layer. Desktop and core events enter one reducer.
pub mod actor;
pub mod config;
pub mod i18n;
pub mod logs;
pub mod media;
pub mod sys;
pub mod ui;

use hyperclix_core::LinkKind;

/// Lifecycle and system-tray actions delivered to the single application event loop.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Lifecycle {
    Open,
    Quit,
    OpenReceivedDir,
    MirrorDesktop(String),
    ToggleClipboard(String, bool),
    ToggleRelay(String, bool),
    ToggleCalling(String, bool),
    Disconnect(String),
    DisconnectAll,
}

/// Snapshot of one connected peer rendered in the dynamic system tray menu.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TraySession {
    pub session_id: String,
    pub device_name: String,
    pub link_kind: LinkKind,
    pub clipboard_enabled: bool,
    pub relay_enabled: bool,
    pub calling_enabled: bool,
}

/// Dynamic state reflected in the OS system tray menu.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TraySnapshot {
    pub sessions: Vec<TraySession>,
}

mod clipboard;
pub mod notify;
pub mod state;

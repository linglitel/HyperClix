//! Shared UI formatting, image decoding, device labels, and Android key mapping helpers.
use crate::{
    i18n::Language,
    ui::store::{AppStore, UiCommand},
};
use gpui::{Context, Entity, Keystroke, PathPromptOptions, RenderImage};
use gpui_kit_assets::IconName;
use hyperclix_core::{LinkKind, SessionState};
use image::{Frame, RgbaImage};
use smallvec::smallvec;
use std::sync::Arc;

pub const DEVICE_TYPE_PHONE: u32 = 1;
pub const DEVICE_TYPE_TABLET: u32 = 3;

pub const KEYCODE_HOME: u32 = 3;
pub const KEYCODE_BACK: u32 = 4;
pub const KEYCODE_APP_SWITCH: u32 = 187;

/// Decode an encoded image (PNG/JPEG/WebP) into GPUI's native BGRA `RenderImage`.
pub fn decode_render_image(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let mut rgba = image::load_from_memory(bytes).ok()?.to_rgba8();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(smallvec![Frame::new(rgba)])))
}

pub fn default_device_name() -> String {
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| "HyperClix PC".into())
}

pub fn device_icon(device_type: u32) -> IconName {
    if device_type == DEVICE_TYPE_TABLET {
        IconName::Tablet
    } else {
        IconName::Smartphone
    }
}

pub fn link_label(kind: LinkKind, lang: Language) -> &'static str {
    match kind {
        LinkKind::Lan => lang.text("common.lan"),
        LinkKind::Direct => "Wi-Fi Direct",
        LinkKind::Ble => lang.text("common.ble"),
    }
}

pub fn link_badge(kind: LinkKind, lang: Language) -> &'static str {
    match kind {
        LinkKind::Lan => lang.text("common.lan"),
        LinkKind::Direct => "Direct",
        LinkKind::Ble => lang.text("common.ble"),
    }
}

pub fn session_state_label(state: SessionState, connected: bool, lang: Language) -> &'static str {
    match state {
        SessionState::Ready if connected => lang.text("dashboard.stateReady"),
        SessionState::Upgrading => lang.text("dashboard.stateUpgrading"),
        SessionState::Authenticating => lang.text("dashboard.stateAuthenticating"),
        _ => lang.text("dashboard.connecting"),
    }
}

/// Open the native multi-file picker and dispatch `UiCommand::SendFiles` if files were chosen.
pub fn prompt_and_send_files<V: 'static>(
    store: &Entity<AppStore>,
    session_id: String,
    cx: &mut Context<V>,
) {
    let rx = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: true,
        prompt: None,
    });
    let store = store.clone();
    cx.spawn(async move |_, cx| {
        if let Ok(Ok(Some(paths))) = rx.await
            && !paths.is_empty()
        {
            store.update(cx, |s, _| {
                s.send(UiCommand::SendFiles { session_id, paths });
            });
        }
    })
    .detach();
}

/// Wrap an already-BGRA video frame buffer into GPUI's `RenderImage` without copying when unique.
pub fn bgra_frame_to_render_image(
    width: u32,
    height: u32,
    data: Arc<Vec<u8>>,
) -> Option<Arc<RenderImage>> {
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if data.len() < expected || width == 0 || height == 0 {
        return None;
    }
    let mut raw = Arc::try_unwrap(data).unwrap_or_else(|shared| (*shared).clone());
    raw.truncate(expected);
    let buf = RgbaImage::from_raw(width, height, raw)?;
    Some(Arc::new(RenderImage::new(smallvec![Frame::new(buf)])))
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn format_duration_mmss(total_secs: u64) -> String {
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}")
}

/// Convert GPUI modifiers into Android `KeyEvent` metastate bits.
pub fn android_meta(ks: &Keystroke) -> u32 {
    let mut meta = 0u32;
    if ks.modifiers.shift {
        meta |= 0x1;
    }
    if ks.modifiers.alt {
        meta |= 0x2;
    }
    if ks.modifiers.control {
        meta |= 0x1000;
    }
    if ks.modifiers.platform {
        meta |= 0x10000;
    }
    meta
}

/// Map a GPUI key name to an Android `KEYCODE_*` constant.
pub fn gpui_key_to_android(key: &str) -> Option<u32> {
    match key.to_ascii_lowercase().as_str() {
        "backspace" => Some(67),
        "delete" => Some(112),
        "enter" | "return" => Some(66),
        "tab" => Some(61),
        "space" | " " => Some(62),
        "escape" => Some(111),
        "up" => Some(19),
        "down" => Some(20),
        "left" => Some(21),
        "right" => Some(22),
        "home" => Some(122),
        "end" => Some(123),
        "pageup" => Some(92),
        "pagedown" => Some(93),
        "-" => Some(69),
        "=" => Some(70),
        "[" => Some(71),
        "]" => Some(72),
        "\\" => Some(73),
        ";" => Some(74),
        "'" => Some(75),
        "," => Some(55),
        "." => Some(56),
        "/" => Some(76),
        "`" => Some(68),
        k if k.len() == 1 => match k.as_bytes()[0] {
            b'0'..=b'9' => Some(7 + u32::from(k.as_bytes()[0] - b'0')),
            b'a'..=b'z' => Some(29 + u32::from(k.as_bytes()[0] - b'a')),
            _ => None,
        },
        _ => None,
    }
}

/// Returns true when the keystroke should be sent as a raw Android key event rather than IME text.
pub fn is_non_text_key(ks: &Keystroke) -> bool {
    if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
        return true;
    }
    matches!(
        ks.key.to_ascii_lowercase().as_str(),
        "backspace"
            | "delete"
            | "enter"
            | "return"
            | "tab"
            | "escape"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "f11"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes_and_durations() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_duration_mmss(65), "01:05");
    }

    #[test]
    fn maps_common_keys_and_wraps_bgra_frame() {
        assert_eq!(gpui_key_to_android("enter"), Some(66));
        assert_eq!(gpui_key_to_android("a"), Some(29));
        assert_eq!(gpui_key_to_android("0"), Some(7));
        assert_eq!(gpui_key_to_android("unknown"), None);

        let frame =
            bgra_frame_to_render_image(2, 2, Arc::new([10, 20, 30, 255].repeat(4))).unwrap();
        assert_eq!(frame.size(0).width.0, 2);
        assert_eq!(frame.size(0).height.0, 2);
        assert!(bgra_frame_to_render_image(2, 2, Arc::new(vec![0; 8])).is_none());
    }
}

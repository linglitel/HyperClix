//! Linux Wayland window options and compile-time desktop capability descriptors.
use gpui::{TitlebarOptions, WindowBounds, WindowDecorations, WindowKind, WindowOptions, px, size};
use gpui_component::TitleBar;

/// Linux Wayland tiling compositors benefit from an explicit floating viewer hint.
pub const SUPPORTS_FLOATING_HINT: bool = true;

/// Reserved for platform shell context-menu integration (e.g. Windows Explorer in a later milestone).
pub const SUPPORTS_CONTEXT_MENU: bool = false;

/// Display name for the active OS clipboard backend shown in system diagnostics.
pub const CLIPBOARD_BACKEND_NAME: &str = "Wayland";

/// Platform-specific open-source dependencies listed in About -> Third-Party Notices.
pub const THIRD_PARTY_PLATFORM_NOTICES: &str = "\
• PipeWire Rust bindings (MIT)\n\
• ksni, zbus, wl-clipboard-rs (MIT / Apache-2.0)";

pub const MAIN_APP_ID: &str = "io.hyperclix.App";
pub const VIEWER_APP_ID: &str = "io.hyperclix.Viewer";
pub const VIEWER_FLOATING_APP_ID: &str = "io.hyperclix.ViewerFloating";
pub const CALL_APP_ID: &str = "io.hyperclix.Call";

pub fn main_window_options(bounds: Option<WindowBounds>) -> WindowOptions {
    WindowOptions {
        window_bounds: bounds,
        window_min_size: Some(size(px(900.), px(620.))),
        app_id: Some(MAIN_APP_ID.into()),
        window_decorations: Some(WindowDecorations::Client),
        is_resizable: true,
        is_minimizable: true,
        ..TitleBar::window_options()
    }
}

pub fn viewer_window_options(
    bounds: Option<WindowBounds>,
    floating: bool,
    title: &str,
) -> WindowOptions {
    WindowOptions {
        window_bounds: bounds,
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_owned().into()),
            ..TitleBar::title_bar_options()
        }),
        kind: if floating {
            WindowKind::Floating
        } else {
            WindowKind::Normal
        },
        app_id: Some(
            if floating {
                VIEWER_FLOATING_APP_ID
            } else {
                VIEWER_APP_ID
            }
            .into(),
        ),
        window_decorations: Some(WindowDecorations::Client),
        window_min_size: Some(size(px(320.), px(320.))),
        inactive_frame_interval: None,
        is_resizable: true,
        is_minimizable: true,
        ..TitleBar::window_options()
    }
}

pub fn call_window_options(bounds: Option<WindowBounds>, title: &str) -> WindowOptions {
    WindowOptions {
        window_bounds: bounds,
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_owned().into()),
            ..TitleBar::title_bar_options()
        }),
        kind: WindowKind::Floating,
        app_id: Some(CALL_APP_ID.into()),
        window_decorations: Some(WindowDecorations::Client),
        window_min_size: Some(size(px(340.), px(190.))),
        is_resizable: false,
        is_minimizable: true,
        ..TitleBar::window_options()
    }
}

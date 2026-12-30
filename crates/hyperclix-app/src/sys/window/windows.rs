//! Windows window options and compile-time desktop capability descriptors.
use gpui::{TitlebarOptions, WindowBounds, WindowKind, WindowOptions, px, size};
use gpui_component::TitleBar;

/// Windows does not use Linux tiling-compositor floating window hints.
pub const SUPPORTS_FLOATING_HINT: bool = false;

/// Reserved for future Windows Explorer shell context-menu integration.
pub const SUPPORTS_CONTEXT_MENU: bool = false;

/// Display name for the active OS clipboard backend shown in system diagnostics.
pub const CLIPBOARD_BACKEND_NAME: &str = "Win32";

/// Platform-specific open-source dependencies listed in About -> Third-Party Notices.
pub const THIRD_PARTY_PLATFORM_NOTICES: &str = "• windows-rs (MIT / Apache-2.0)";

pub const MAIN_APP_ID: &str = "io.hyperclix.App";
pub const VIEWER_APP_ID: &str = "io.hyperclix.Viewer";
pub const VIEWER_FLOATING_APP_ID: &str = "io.hyperclix.ViewerFloating";
pub const CALL_APP_ID: &str = "io.hyperclix.Call";

pub fn main_window_options(bounds: Option<WindowBounds>) -> WindowOptions {
    WindowOptions {
        window_bounds: bounds,
        titlebar: Some(TitlebarOptions {
            title: Some("HyperClix".into()),
            ..TitleBar::title_bar_options()
        }),
        window_min_size: Some(size(px(900.), px(620.))),
        app_id: Some(MAIN_APP_ID.into()),
        is_resizable: true,
        is_minimizable: true,
        ..TitleBar::window_options()
    }
}

pub fn viewer_window_options(
    bounds: Option<WindowBounds>,
    _floating: bool,
    title: &str,
) -> WindowOptions {
    WindowOptions {
        window_bounds: bounds,
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_owned().into()),
            ..TitleBar::title_bar_options()
        }),
        kind: WindowKind::Normal,
        app_id: Some(VIEWER_APP_ID.into()),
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
        window_min_size: Some(size(px(340.), px(190.))),
        is_resizable: false,
        is_minimizable: true,
        ..TitleBar::window_options()
    }
}

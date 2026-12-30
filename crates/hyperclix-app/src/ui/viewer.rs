//! Native GPUI screen, independent app, and phone camera viewer window.
use crate::{
    config::WindowSize,
    media::MediaSession,
    ui::{
        store::{AppStore, UiCommand},
        util::{
            KEYCODE_APP_SWITCH, KEYCODE_BACK, KEYCODE_HOME, android_meta,
            bgra_frame_to_render_image, gpui_key_to_android, is_non_text_key,
        },
    },
};
use gpui::{
    Anchor, AnyElement, Bounds, Context, Corners, Decorations, ElementInputHandler, Entity,
    EntityInputHandler, ExternalPaths, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Pixels, Point, Render, RenderImage, ScrollDelta, ScrollEvent,
    Size, StatefulInteractiveElement as _, Styled as _, UTF16Selection, Window, WindowControlArea,
    canvas, div, prelude::FluentBuilder as _, px, size,
};
use gpui_component::{
    ActiveTheme as _, Icon, IconName as ComponentIconName, Sizable as _, StyledExt as _,
    TITLE_BAR_HEIGHT,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    popover::Popover,
    v_flex,
};
use gpui_kit_assets::IconName;
use hyperclix_core::{MouseAction, ScreenConfig, ScreenEvent};
use std::{
    cell::Cell,
    ops::Range,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::runtime::Handle as TokioHandle;

pub(crate) const TITLEBAR_HEIGHT_PX: f32 = 34.0;
pub(crate) const MIN_WINDOW_SIDE_PX: f32 = 320.0;
const GAIN_STEP_BP: u32 = 1_000;

/// Resolve the active display dimensions from a `ScreenConfig`, honoring `landscape`.
pub(crate) fn effective_screen_dims(cfg: &ScreenConfig) -> Option<(u32, u32)> {
    let (mut w, mut h) = if cfg.width > 0 && cfg.height > 0 {
        (cfg.width, cfg.height)
    } else if cfg.real_width > 0 && cfg.real_height > 0 {
        (cfg.real_width, cfg.real_height)
    } else {
        return None;
    };
    if cfg.landscape && w < h {
        std::mem::swap(&mut w, &mut h);
    }
    Some((w, h))
}

fn did_orientation_flip(prev: (u32, u32), next: (u32, u32)) -> bool {
    prev.0 > 0 && prev.1 > 0 && next.0 > 0 && next.1 > 0 && (prev.0 > prev.1) != (next.0 > next.1)
}

/// Compute a new viewer window size when the phone orientation flips (portrait <-> landscape),
/// preserving the visual canvas area and clamping to active display bounds and minimum window size.
fn compute_orientation_window_size(
    cur_window: (f32, f32),
    video_dims: (u32, u32),
    display_size: (f32, f32),
) -> Option<(f32, f32)> {
    let (cur_w, cur_h) = cur_window;
    let (vw, vh) = video_dims;
    if vw == 0 || vh == 0 || cur_w <= 0.0 || cur_h <= TITLEBAR_HEIGHT_PX {
        return None;
    }
    let aspect = vw as f32 / vh as f32;
    let min_canvas_h = (MIN_WINDOW_SIDE_PX - TITLEBAR_HEIGHT_PX).max(160.0);
    let cur_canvas_h = (cur_h - TITLEBAR_HEIGHT_PX).max(min_canvas_h);
    let max_w = (display_size.0 * 0.88).max(MIN_WINDOW_SIDE_PX);
    let max_canvas_h = (display_size.1 * 0.85 - TITLEBAR_HEIGHT_PX).max(min_canvas_h);
    let min_w = MIN_WINDOW_SIDE_PX.max(min_canvas_h * aspect);
    let max_fit_w = max_w.min(max_canvas_h * aspect).max(min_w);

    let area = (cur_w * cur_canvas_h).max(min_w * min_canvas_h);
    let target_w = (area * aspect).sqrt().clamp(min_w, max_fit_w);
    let target_canvas_h = (target_w / aspect).max(min_canvas_h);
    let rw = target_w.round();
    let rh = (target_canvas_h + TITLEBAR_HEIGHT_PX).round();
    if (rw - cur_w).abs() <= 2.0 && (rh - cur_h).abs() <= 2.0 {
        return None;
    }
    Some((rw, rh))
}

/// Compute phone-native virtual display pixels for a standalone app resize.
/// Anchors the longer edge to the phone's physical resolution so Android's
/// default DPI stays matched without ever sending a custom density override.
fn compute_app_resize_dims(viewport: (u32, u32), native_phone: (u32, u32)) -> Option<WindowSize> {
    let (vw, vh) = viewport;
    let (nw, nh) = native_phone;
    if vw == 0 || vh == 0 || nw == 0 || nh == 0 {
        return None;
    }
    let base_long = nw.max(nh).clamp(320, 4096) as f64;
    let ratio = f64::from(vw) / f64::from(vh);
    let (w, h) = if ratio <= 1.0 {
        ((base_long * ratio).round() as u32, base_long.round() as u32)
    } else {
        (base_long.round() as u32, (base_long / ratio).round() as u32)
    };
    Some(WindowSize::normalized(w, h))
}

pub struct ViewerWindow {
    store: Entity<AppStore>,
    session_id: String,
    title: String,
    package: Option<String>,
    media: MediaSession,
    tokio: TokioHandle,
    focus: FocusHandle,
    frame: Option<Arc<RenderImage>>,
    frame_dims: (u32, u32),
    screen_dims: (u32, u32),
    native_dims: (u32, u32),
    initial_viewport: Option<(u32, u32)>,
    last_app_resize: (u32, u32),
    programmatic_resize_until: Option<Instant>,
    video_bounds: Rc<Cell<Bounds<Pixels>>>,
    show_hud: bool,
    titlebar_dragging: bool,
    fps: u32,
    fps_counter: u32,
    fps_window_start: Instant,
    fullscreen_hover_top: bool,
    closed: bool,
    pending_resize: Option<gpui::Task<()>>,
}

impl ViewerWindow {
    pub fn new(
        store: Entity<AppStore>,
        session_id: String,
        title: String,
        package: Option<String>,
        media: MediaSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tokio = store.read(cx).tokio.clone();
        let focus = cx.focus_handle();
        focus.focus(window, cx);

        // Close remote screen/camera immediately when the user closes this viewer window.
        let weak_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak_close.update(cx, |this, cx| {
                this.teardown(window, cx);
            });
            true
        });

        // Auto-close viewer when remote phone disconnects screen/camera or session ends.
        let mut closed_rx = media.subscribe_closed();
        let media_closed_watch = media.clone();
        cx.spawn_in(window, async move |weak, cx| {
            if closed_rx.wait_for(|&closed| closed).await.is_ok() {
                let stats = media_closed_watch.stats();
                let clean_remote_close = stats.error.is_none()
                    || media_closed_watch.camera().is_some_and(|c| c.is_closed());
                let _ = weak.update_in(cx, |this, window, cx| {
                    this.closed = true;
                    if clean_remote_close {
                        this.close_self(window, cx);
                    } else {
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        // Respond immediately to phone screen orientation/resolution updates (`ScreenUpdate`).
        if let Some(screen) = media.screen().cloned() {
            let mut screen_rx = screen.subscribe();
            cx.spawn_in(window, async move |weak, cx| {
                loop {
                    match screen_rx.recv().await {
                        Ok(ScreenEvent::ConfigChanged(cfg)) => {
                            let next_dims = effective_screen_dims(&cfg);
                            let ok = weak.update_in(cx, |this, window, cx| {
                                if cfg.real_width > 0 && cfg.real_height > 0 {
                                    this.native_dims = (cfg.real_width, cfg.real_height);
                                }
                                if let Some(dims) = next_dims {
                                    this.apply_stream_dims(dims, window, cx);
                                }
                                cx.notify();
                            });
                            if ok.is_err() {
                                break;
                            }
                        }
                        Ok(ScreenEvent::Closed(_) | ScreenEvent::Error(_))
                        | Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    }
                }
            })
            .detach();
        }

        // Reactive frame consumer: zero polling, zero IPC, direct BGRA RenderImage swap + drop_image.
        let mut frame_rx = media.subscribe_frames();
        let media_watch = media.clone();
        cx.spawn_in(window, async move |weak, cx| {
            while frame_rx.changed().await.is_ok() {
                let Some(video) = media_watch.take_frame() else {
                    continue;
                };
                let Some(img) = bgra_frame_to_render_image(video.width, video.height, video.data)
                else {
                    continue;
                };
                let dims = (video.width, video.height);
                let ok = weak.update_in(cx, |this, window, cx| {
                    if let Some(prev) = this.frame.replace(img) {
                        let _ = window.drop_image(prev);
                    }
                    let prev_frame = this.frame_dims;
                    this.frame_dims = dims;
                    this.refresh_native_dims();
                    if prev_frame != dims {
                        this.apply_stream_dims(dims, window, cx);
                    }
                    if this.initial_viewport.is_none() {
                        this.initial_viewport = Some(Self::video_viewport(window));
                    }
                    this.fps_counter += 1;
                    let elapsed = this.fps_window_start.elapsed();
                    if elapsed >= Duration::from_secs(1) {
                        this.fps =
                            ((this.fps_counter as f64) / elapsed.as_secs_f64()).round() as u32;
                        this.fps_counter = 0;
                        this.fps_window_start = Instant::now();
                    }
                    cx.notify();
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Keep this window's mute/gain controls and HUD synchronized.
        let mut audio_rx = media.subscribe_audio();
        cx.spawn_in(window, async move |weak, cx| {
            while audio_rx.changed().await.is_ok() {
                if weak.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();

        // Debounced independent app window resize sync + dimension persistence.
        if package.is_some() {
            cx.observe_window_bounds(window, |this, window, cx| {
                this.schedule_app_resize(window, cx);
            })
            .detach();
        }

        cx.observe(&store, |_, _, cx| cx.notify()).detach();

        let initial_screen = media
            .screen()
            .and_then(|s| effective_screen_dims(&s.config()))
            .unwrap_or((0, 0));
        let initial_native = media
            .screen()
            .map(|s| {
                let c = s.config();
                if c.real_width > 0 && c.real_height > 0 {
                    (c.real_width, c.real_height)
                } else {
                    (c.width, c.height)
                }
            })
            .unwrap_or((0, 0));

        Self {
            store,
            session_id,
            title,
            package,
            media,
            tokio,
            focus,
            frame: None,
            frame_dims: (0, 0),
            screen_dims: initial_screen,
            native_dims: initial_native,
            initial_viewport: None,
            last_app_resize: (0, 0),
            programmatic_resize_until: None,
            video_bounds: Rc::new(Cell::new(Bounds::default())),
            show_hud: false,
            titlebar_dragging: false,
            fps: 0,
            fps_counter: 0,
            fps_window_start: Instant::now(),
            fullscreen_hover_top: false,
            closed: false,
            pending_resize: None,
        }
    }

    fn teardown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prev) = self.frame.take() {
            let _ = window.drop_image(prev);
        }
        if self.closed {
            return;
        }
        self.closed = true;
        self.media.stop();
        self.store.read(cx).send(UiCommand::CloseMedia {
            session_id: self.session_id.clone(),
            media_id: self.media.id().to_owned(),
        });
    }

    fn close_self(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.teardown(window, cx);
        window.remove_window();
    }

    fn apply_stream_dims(&mut self, dims: (u32, u32), window: &mut Window, cx: &mut Context<Self>) {
        if dims.0 == 0 || dims.1 == 0 {
            return;
        }
        let prev = self.screen_dims;
        self.screen_dims = dims;
        if window.is_fullscreen() || window.is_maximized() {
            return;
        }
        let vp = window.viewport_size();
        let cur_w = f32::from(vp.width);
        let cur_h = f32::from(vp.height);
        let cur_canvas_h = (cur_h - TITLEBAR_HEIGHT_PX).max(1.0);
        let flipped = did_orientation_flip(prev, dims);
        let window_mismatch = dims.0 != dims.1 && (cur_w > cur_canvas_h) != (dims.0 > dims.1);
        if !flipped && !(self.package.is_none() && window_mismatch) {
            return;
        }
        let display_size = window
            .display(cx)
            .map(|d| {
                let s = d.bounds().size;
                (f32::from(s.width), f32::from(s.height))
            })
            .unwrap_or((1440.0, 900.0));
        if let Some((nw, nh)) = compute_orientation_window_size((cur_w, cur_h), dims, display_size)
        {
            self.programmatic_resize_until = Some(Instant::now() + Duration::from_millis(600));
            self.initial_viewport = Some((
                nw.round() as u32,
                (nh - TITLEBAR_HEIGHT_PX).max(1.0).round() as u32,
            ));
            window.resize(size(px(nw), px(nh)));
        }
    }

    fn is_screen(&self) -> bool {
        self.media.screen().is_some()
    }

    fn video_viewport(window: &Window) -> (u32, u32) {
        let viewport = window.viewport_size();
        let w = f32::from(viewport.width).max(1.0).round() as u32;
        let h = (f32::from(viewport.height) - TITLEBAR_HEIGHT_PX)
            .max(1.0)
            .round() as u32;
        (w, h)
    }

    fn refresh_native_dims(&mut self) {
        if let Some(screen) = self.media.screen() {
            let c = screen.config();
            if c.real_width > 0 && c.real_height > 0 {
                self.native_dims = (c.real_width, c.real_height);
                return;
            }
            if self.native_dims == (0, 0) && c.width > 0 && c.height > 0 {
                self.native_dims = (c.width, c.height);
                return;
            }
        }
        if self.native_dims == (0, 0) && self.frame_dims.0 > 0 && self.frame_dims.1 > 0 {
            self.native_dims = self.frame_dims;
        }
    }

    fn schedule_app_resize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pkg) = self.package.clone() else {
            return;
        };
        let Some(screen) = self.media.screen().cloned() else {
            return;
        };
        if window.is_fullscreen() || window.is_maximized() {
            return;
        }
        if self
            .programmatic_resize_until
            .is_some_and(|until| Instant::now() < until)
        {
            self.initial_viewport = Some(Self::video_viewport(window));
            return;
        }
        let vp = Self::video_viewport(window);
        // Never resize Android's virtual display on initial window creation/configure.
        if self.frame.is_none() {
            self.initial_viewport = Some(vp);
            return;
        }
        if self.initial_viewport.is_none() || self.initial_viewport == Some(vp) {
            self.initial_viewport = Some(vp);
            return;
        }
        self.refresh_native_dims();
        let cfg = screen.config();
        let phone_dims = effective_screen_dims(&cfg).unwrap_or(self.frame_dims);
        if phone_dims.0 == 0 || phone_dims.1 == 0 {
            return;
        }
        // Proportional scaling (< 4% aspect drift) scales locally without changing Android display.
        let vp_ratio = f64::from(vp.0) / f64::from(vp.1);
        let phone_ratio = f64::from(phone_dims.0) / f64::from(phone_dims.1);
        if (vp_ratio - phone_ratio).abs() / phone_ratio < 0.04 {
            return;
        }
        let native = if self.native_dims.0 > 0 && self.native_dims.1 > 0 {
            self.native_dims
        } else {
            phone_dims
        };
        let Some(norm) = compute_app_resize_dims(vp, native) else {
            return;
        };
        let near = |a: (u32, u32), b: WindowSize| {
            a.0 > 0 && a.1 > 0 && a.0.abs_diff(b.width) < 16 && a.1.abs_diff(b.height) < 16
        };
        if near(phone_dims, norm) || near(self.last_app_resize, norm) {
            return;
        }
        self.last_app_resize = (norm.width, norm.height);
        let tokio = self.tokio.clone();
        let store = self.store.clone();
        self.pending_resize = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(320))
                .await;
            tokio.spawn(async move {
                let _ = screen.resize_app(norm.width, norm.height).await;
            });
            store.update(cx, |s, _| {
                s.send(UiCommand::SaveAppWindowSize {
                    package: pkg,
                    size: norm,
                });
            });
        }));
    }

    fn map_point(&self, pos: Point<Pixels>) -> Option<(i32, i32)> {
        let rect = self.video_bounds.get();
        let rw = f32::from(rect.size.width);
        let rh = f32::from(rect.size.height);
        if rw <= 1.0 || rh <= 1.0 {
            return None;
        }
        let rel_x = (f32::from(pos.x) - f32::from(rect.origin.x)) / rw;
        let rel_y = (f32::from(pos.y) - f32::from(rect.origin.y)) / rh;
        if !(0.0..=1.0).contains(&rel_x) || !(0.0..=1.0).contains(&rel_y) {
            return None;
        }
        let (mut target_w, mut target_h) = self
            .media
            .screen()
            .and_then(|s| effective_screen_dims(&s.config()))
            .unwrap_or(self.frame_dims);
        if self.frame_dims.0 > 0
            && self.frame_dims.1 > 0
            && target_w > 0
            && target_h > 0
            && target_w != target_h
            && self.frame_dims.0 != self.frame_dims.1
            && (target_w > target_h) != (self.frame_dims.0 > self.frame_dims.1)
        {
            std::mem::swap(&mut target_w, &mut target_h);
        }
        if target_w == 0 || target_h == 0 {
            return None;
        }
        Some((
            (rel_x * target_w as f32).round() as i32,
            (rel_y * target_h as f32).round() as i32,
        ))
    }

    fn send_mouse(&self, action: MouseAction, pos: Point<Pixels>, state: u32, scroll: i32) {
        let Some(screen) = self.media.screen().cloned() else {
            return;
        };
        let Some((x, y)) = self.map_point(pos) else {
            return;
        };
        self.tokio.spawn(async move {
            let _ = screen.mouse(action, x, y, state, scroll).await;
        });
    }

    fn send_key(&self, code: u32, down: bool, meta: u32) {
        let Some(screen) = self.media.screen().cloned() else {
            return;
        };
        self.tokio.spawn(async move {
            let _ = screen.key(code, down, meta).await;
        });
    }

    fn tap_android_key(&self, code: u32) {
        let Some(screen) = self.media.screen().cloned() else {
            return;
        };
        self.tokio.spawn(async move {
            let _ = screen.key(code, true, 0).await;
            let _ = screen.key(code, false, 0).await;
        });
    }

    fn fit_rect(container: Bounds<Pixels>, frame_dims: (u32, u32)) -> Bounds<Pixels> {
        let cw = f32::from(container.size.width);
        let ch = f32::from(container.size.height);
        let (fw, fh) = frame_dims;
        if cw <= 0.0 || ch <= 0.0 || fw == 0 || fh == 0 {
            return container;
        }
        let scale = (cw / fw as f32).min(ch / fh as f32);
        let w = fw as f32 * scale;
        let h = fh as f32 * scale;
        let x = f32::from(container.origin.x) + (cw - w) * 0.5;
        let y = f32::from(container.origin.y) + (ch - h) * 0.5;
        Bounds::new(Point::new(px(x), px(y)), size(px(w), px(h)))
    }

    fn render_hud(&self, cx: &Context<Self>) -> AnyElement {
        let stats = self.media.stats();
        let lang = self.store.read(cx).lang();
        let decoder = stats.hw_decoder.as_deref().unwrap_or("SW");
        let muted = self.media.is_muted();
        let audio_state = if stats.focus_muted {
            lang.text("viewer.audioFocusMuted")
        } else if muted {
            lang.text("viewer.audioMuted")
        } else {
            lang.text("viewer.audioNormal")
        };
        let delay = stats
            .audio_output_delay_ms
            .map(|ms| format!("{ms:.0} ms"))
            .unwrap_or_else(|| "-".into());

        let res_w = if stats.width > 0 {
            stats.width
        } else {
            self.frame_dims.0
        };
        let res_h = if stats.height > 0 {
            stats.height
        } else {
            self.frame_dims.1
        };

        v_flex()
            .absolute()
            .top_3()
            .left_3()
            .p_2p5()
            .gap_1()
            .rounded_lg()
            .bg(gpui::black().opacity(0.72))
            .text_color(gpui::white())
            .text_xs()
            .child(format!("{res_w}×{res_h} · {} FPS · {decoder}", self.fps))
            .child(format!(
                "Frames {} · Dropped {}",
                stats.shown_frames, stats.dropped_video_frames
            ))
            .when(self.is_screen(), |col| {
                let gain_pct = self.media.gain_basis_points() / 100;
                col.child(format!(
                    "{} · {} · {}",
                    lang.format("viewer.audioDelay", &[("delay", &delay)]),
                    lang.format("viewer.gain", &[("percent", &gain_pct.to_string())]),
                    audio_state
                ))
            })
            .into_any_element()
    }

    fn render_titlebar(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let lang = self.store.read(cx).lang();
        let is_fullscreen = window.is_fullscreen();
        let is_client_decorated = matches!(window.window_decorations(), Decorations::Client { .. });
        let is_screen = self.is_screen();
        let muted = self.media.is_muted();
        let gain_pct = self.media.gain_basis_points() / 100;
        let show_minimize = is_client_decorated && window.window_controls().minimize;
        let show_hud = self.show_hud;
        let border_color = theme.border;
        let muted_fg = theme.muted_foreground;
        let secondary_hover = theme.secondary_hover;
        let secondary_active = theme.secondary_active;
        let secondary_fg = theme.secondary_foreground;
        let danger = theme.danger;
        let danger_active = theme.danger_active;
        let danger_fg = theme.danger_foreground;

        let audio_icon = if muted || gain_pct == 0 {
            IconName::VolumeX
        } else if gain_pct <= 50 {
            IconName::Volume1
        } else {
            IconName::Volume2
        };
        let audio_tooltip = if muted {
            format!(
                "{} · {}",
                lang.text("viewer.audio"),
                lang.text("viewer.audioMuted")
            )
        } else {
            format!("{} · {gain_pct}%", lang.text("viewer.audio"))
        };
        let media_popover = self.media.clone();
        let weak_menu = cx.entity().downgrade();

        // Custom viewer header intentionally omits double-click maximize so users
        // cannot accidentally maximize and trigger an unwanted app resolution resize.
        h_flex()
            .id("viewer-title-bar")
            .h(TITLE_BAR_HEIGHT)
            .w_full()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .pl_3()
            .border_b_1()
            .border_color(theme.title_bar_border)
            .bg(theme.title_bar)
            .text_color(theme.foreground)
            .window_control_area(WindowControlArea::Drag)
            .on_mouse_down_out(cx.listener(|this, _, _, _| {
                this.titlebar_dragging = false;
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, _| {
                    this.titlebar_dragging = !window.default_prevented();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.titlebar_dragging = false;
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.titlebar_dragging = false;
                    return;
                }
                if this.titlebar_dragging {
                    this.titlebar_dragging = false;
                    cx.stop_active_drag(window);
                    window.start_window_move();
                }
            }))
            .when(is_client_decorated, |bar| {
                bar.on_mouse_down(MouseButton::Right, |ev, window, _| {
                    window.show_window_menu(ev.position);
                })
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .pr_1p5()
                    .gap_2()
                    // Window title (keeps comfortable space for title + drag handle)
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .overflow_hidden()
                            .child(
                                Icon::new(if is_screen {
                                    IconName::Smartphone
                                } else {
                                    IconName::Camera
                                })
                                .size_3p5()
                                .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .truncate()
                                    .child(self.title.clone()),
                            ),
                    )
                    // Streamlined controls: nav cluster + audio popover + overflow menu
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .items_center()
                            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                            })
                            .when(is_screen, |bar| {
                                bar.child(
                                    h_flex()
                                        .gap_0p5()
                                        .items_center()
                                        .child(
                                            Button::new("vw-back")
                                                .icon(IconName::ArrowLeft)
                                                .tooltip(lang.text("viewer.navBack").to_owned())
                                                .ghost()
                                                .xsmall()
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    this.tap_android_key(KEYCODE_BACK);
                                                })),
                                        )
                                        .child(
                                            Button::new("vw-home")
                                                .icon(IconName::House)
                                                .tooltip(lang.text("viewer.navHome").to_owned())
                                                .ghost()
                                                .xsmall()
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    this.tap_android_key(KEYCODE_HOME);
                                                })),
                                        )
                                        .child(
                                            Button::new("vw-recents")
                                                .icon(IconName::Square)
                                                .tooltip(lang.text("viewer.navRecents").to_owned())
                                                .ghost()
                                                .xsmall()
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    this.tap_android_key(KEYCODE_APP_SWITCH);
                                                })),
                                        ),
                                )
                                .child(div().w(px(1.)).h(px(14.)).mx_0p5().bg(border_color))
                                .child(
                                    Popover::new("vw-audio-popover")
                                        .anchor(Anchor::TopRight)
                                        .trigger(
                                            Button::new("vw-audio")
                                                .icon(audio_icon)
                                                .tooltip(audio_tooltip)
                                                .ghost()
                                                .xsmall()
                                                .toggled(muted),
                                        )
                                        .content(move |_state, _window, cx| {
                                            let cur_muted = media_popover.is_muted();
                                            let cur_bp = media_popover.gain_basis_points();
                                            let cur_pct = cur_bp / 100;
                                            let m_mute = media_popover.clone();
                                            let m_down = media_popover.clone();
                                            let m_up = media_popover.clone();
                                            h_flex()
                                                .items_center()
                                                .gap_1()
                                                .child(
                                                    Button::new("vw-pop-mute")
                                                        .icon(if cur_muted {
                                                            IconName::VolumeX
                                                        } else {
                                                            IconName::Volume2
                                                        })
                                                        .tooltip(if cur_muted {
                                                            lang.text("viewer.unmute").to_owned()
                                                        } else {
                                                            lang.text("viewer.mute").to_owned()
                                                        })
                                                        .ghost()
                                                        .xsmall()
                                                        .toggled(cur_muted)
                                                        .on_click(cx.listener(
                                                            move |_, _, _, cx| {
                                                                m_mute.toggle_mute();
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new("vw-pop-vol-down")
                                                        .icon(IconName::Minus)
                                                        .tooltip(
                                                            lang.text("viewer.volDown").to_owned(),
                                                        )
                                                        .ghost()
                                                        .xsmall()
                                                        .on_click(cx.listener(
                                                            move |_, _, _, cx| {
                                                                let cur =
                                                                    m_down.gain_basis_points();
                                                                m_down.set_gain_basis_points(
                                                                    cur.saturating_sub(
                                                                        GAIN_STEP_BP,
                                                                    ),
                                                                );
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(38.))
                                                        .text_center()
                                                        .text_xs()
                                                        .text_color(if cur_muted {
                                                            muted_fg
                                                        } else {
                                                            cx.theme().foreground
                                                        })
                                                        .child(if cur_muted {
                                                            "0%".to_owned()
                                                        } else {
                                                            format!("{cur_pct}%")
                                                        }),
                                                )
                                                .child(
                                                    Button::new("vw-pop-vol-up")
                                                        .icon(IconName::Plus)
                                                        .tooltip(
                                                            lang.text("viewer.volUp").to_owned(),
                                                        )
                                                        .ghost()
                                                        .xsmall()
                                                        .on_click(cx.listener(
                                                            move |_, _, _, cx| {
                                                                let cur = m_up.gain_basis_points();
                                                                m_up.set_gain_basis_points(
                                                                    cur.saturating_add(
                                                                        GAIN_STEP_BP,
                                                                    ),
                                                                );
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                        }),
                                )
                                .child(
                                    Button::new("vw-more")
                                        .icon(IconName::Ellipsis)
                                        .tooltip(lang.text("viewer.more").to_owned())
                                        .ghost()
                                        .xsmall()
                                        .dropdown_menu_with_anchor(
                                            Anchor::TopRight,
                                            move |menu, _, _| {
                                                let weak_hud = weak_menu.clone();
                                                menu.item(
                                                    PopupMenuItem::new(
                                                        lang.text("viewer.hud").to_owned(),
                                                    )
                                                    .checked(show_hud)
                                                    .on_click(move |_, _, cx| {
                                                        let _ = weak_hud.update(cx, |this, cx| {
                                                            this.show_hud = !this.show_hud;
                                                            cx.notify();
                                                        });
                                                    }),
                                                )
                                                .item(
                                                    PopupMenuItem::new(
                                                        lang.text("viewer.fullscreen").to_owned(),
                                                    )
                                                    .checked(is_fullscreen)
                                                    .on_click(|_, window, _| {
                                                        window.toggle_fullscreen();
                                                    }),
                                                )
                                            },
                                        ),
                                )
                            })
                            .when(!is_screen, |bar| {
                                bar.child(
                                    Button::new("vw-hud")
                                        .icon(IconName::Activity)
                                        .tooltip(lang.text("viewer.hud").to_owned())
                                        .ghost()
                                        .xsmall()
                                        .toggled(show_hud)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_hud = !this.show_hud;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("vw-fs")
                                        .icon(if is_fullscreen {
                                            IconName::Minimize
                                        } else {
                                            IconName::Maximize
                                        })
                                        .tooltip(lang.text("viewer.fullscreen").to_owned())
                                        .ghost()
                                        .xsmall()
                                        .on_click(|_, window, _| {
                                            window.toggle_fullscreen();
                                        }),
                                )
                            }),
                    ),
            )
            .when(is_client_decorated, |bar| {
                bar.child(
                    h_flex()
                        .h_full()
                        .flex_shrink_0()
                        .items_center()
                        .child(div().w(px(1.)).h(px(14.)).bg(border_color))
                        .when(show_minimize, |controls| {
                            controls.child(
                                div()
                                    .id("vw-win-min")
                                    .flex()
                                    .w(TITLE_BAR_HEIGHT)
                                    .h_full()
                                    .items_center()
                                    .justify_center()
                                    .hover(move |s| s.bg(secondary_hover).text_color(secondary_fg))
                                    .active(move |s| {
                                        s.bg(secondary_active).text_color(secondary_fg)
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                        window.prevent_default();
                                        cx.stop_propagation();
                                    })
                                    .on_click(|_, window, cx| {
                                        cx.stop_propagation();
                                        window.minimize_window();
                                    })
                                    .child(Icon::new(ComponentIconName::WindowMinimize).small()),
                            )
                        })
                        .child(
                            div()
                                .id("vw-win-close")
                                .flex()
                                .w(TITLE_BAR_HEIGHT)
                                .h_full()
                                .items_center()
                                .justify_center()
                                .hover(move |s| s.bg(danger).text_color(danger_fg))
                                .active(move |s| s.bg(danger_active).text_color(danger_fg))
                                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.close_self(window, cx);
                                }))
                                .child(Icon::new(ComponentIconName::WindowClose).small()),
                        ),
                )
            })
            .into_any_element()
    }
}

impl Focusable for ViewerWindow {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Cross-platform GPUI IME integration forwarding committed text directly to `Screen::commit_text`.
impl EntityInputHandler for ViewerWindow {
    fn text_for_range(
        &mut self,
        _range: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        Some(String::new())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if text.is_empty() {
            return;
        }
        if let Some(screen) = self.media.screen().cloned() {
            let owned = text.to_owned();
            self.tokio.spawn(async move {
                let _ = screen.commit_text(&owned).await;
            });
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        _new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(Bounds::new(
            Point::new(
                element_bounds.origin.x + px(16.),
                element_bounds.origin.y + element_bounds.size.height - px(48.),
            ),
            Size::new(px(2.), px(20.)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.is_screen()
    }
}

impl Render for ViewerWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = self.store.read(cx).lang();
        let is_fullscreen = window.is_fullscreen();
        let show_toolbar = !is_fullscreen || self.fullscreen_hover_top;
        let stats = self.media.stats();

        let current_frame = self.frame.clone();
        let frame_dims = self.frame_dims;
        let video_bounds = self.video_bounds.clone();
        let focus_for_ime = self.focus.clone();
        let self_entity = cx.entity();

        v_flex()
            .id("viewer-root")
            .size_full()
            .relative()
            .bg(gpui::black())
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key.eq_ignore_ascii_case("f11") {
                    window.toggle_fullscreen();
                    cx.notify();
                    return;
                }
                if !this.is_screen() {
                    return;
                }
                if is_non_text_key(&ev.keystroke)
                    && let Some(code) = gpui_key_to_android(&ev.keystroke.key)
                {
                    this.send_key(code, true, android_meta(&ev.keystroke));
                }
            }))
            .on_key_up(cx.listener(|this, ev: &KeyUpEvent, _, _| {
                if !this.is_screen() {
                    return;
                }
                if is_non_text_key(&ev.keystroke)
                    && let Some(code) = gpui_key_to_android(&ev.keystroke.key)
                {
                    this.send_key(code, false, android_meta(&ev.keystroke));
                }
            }))
            // Single compact integrated top toolbar (auto-hidden in fullscreen until hovered at top)
            .when(show_toolbar, |root| {
                root.child(self.render_titlebar(window, cx))
            })
            // Pure unobstructed GPU video canvas
            .child(
                div()
                    .id("viewer-canvas-wrap")
                    .relative()
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                            this.focus.focus(window, cx);
                            let action = if ev.click_count == 2 {
                                MouseAction::LeftDoubleClick
                            } else {
                                MouseAction::LeftDown
                            };
                            this.send_mouse(action, ev.position, 1, 0);
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseUpEvent, _, _| {
                            this.send_mouse(MouseAction::LeftUp, ev.position, 0, 0);
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                            this.focus.focus(window, cx);
                            if this.store.read(cx).config.right_click_back {
                                this.tap_android_key(KEYCODE_BACK);
                            } else {
                                this.send_mouse(MouseAction::RightDown, ev.position, 2, 0);
                            }
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Right,
                        cx.listener(|this, ev: &MouseUpEvent, _, cx| {
                            if !this.store.read(cx).config.right_click_back {
                                this.send_mouse(MouseAction::RightUp, ev.position, 0, 0);
                            }
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                        if window.is_fullscreen() {
                            let near_top = f32::from(ev.position.y) <= 44.0;
                            if this.fullscreen_hover_top != near_top {
                                this.fullscreen_hover_top = near_top;
                                cx.notify();
                            }
                        }
                        let state = match ev.pressed_button {
                            Some(MouseButton::Left) => 1,
                            Some(MouseButton::Right) => 2,
                            _ => 0,
                        };
                        if state != 0 {
                            this.send_mouse(MouseAction::Move, ev.position, state, 0);
                        }
                    }))
                    .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, _| {
                        let (dx, dy) = match ev.delta {
                            ScrollDelta::Lines(p) => (p.x * 120.0, p.y * 120.0),
                            ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
                        };
                        if dy.abs() >= dx.abs() && dy.abs() > 0.5 {
                            let action = if dy > 0.0 {
                                MouseAction::WheelForward
                            } else {
                                MouseAction::WheelBackward
                            };
                            this.send_mouse(action, ev.position, 0, dy.round() as i32);
                        } else if dx.abs() > 0.5 {
                            let action = if dx > 0.0 {
                                MouseAction::WheelRight
                            } else {
                                MouseAction::WheelLeft
                            };
                            this.send_mouse(action, ev.position, 0, dx.round() as i32);
                        }
                    }))
                    .drag_over::<ExternalPaths>(|s, _, _, cx| {
                        s.border_2()
                            .border_dashed()
                            .border_color(cx.theme().primary)
                    })
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, _| {
                        let Some(screen) = this.media.screen().cloned() else {
                            return;
                        };
                        let files: Vec<_> = paths.0.iter().cloned().collect();
                        if files.is_empty() {
                            return;
                        }
                        let drop_pt = window.mouse_position();
                        let (x, y) = this.map_point(drop_pt).unwrap_or((
                            (this.frame_dims.0 / 2) as i32,
                            (this.frame_dims.1 / 2) as i32,
                        ));
                        this.tokio.spawn(async move {
                            if let Err(err) = screen.drop_files(files, x, y).await {
                                tracing::warn!("screen file drop failed: {err:#}");
                            }
                        });
                    }))
                    // Direct GPU video frame paint + cross-platform IME input handler hook
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds: Bounds<Pixels>, _, window, cx| {
                                window.handle_input(
                                    &focus_for_ime,
                                    ElementInputHandler::new(bounds, self_entity.clone()),
                                    cx,
                                );
                                let fitted = Self::fit_rect(bounds, frame_dims);
                                video_bounds.set(fitted);
                                if let Some(img) = current_frame.clone() {
                                    let _ = window.paint_image(
                                        fitted,
                                        fitted,
                                        Corners::default(),
                                        img,
                                        0,
                                        false,
                                    );
                                }
                            },
                        )
                        .size_full(),
                    )
                    // Waiting / disconnected overlay
                    .when(
                        self.frame.is_none() || self.closed || stats.error.is_some(),
                        |wrap| {
                            let status = if let Some(err) = stats.error {
                                err
                            } else if self.closed || stats.finished {
                                lang.text("viewer.streamDisconnected").to_owned()
                            } else if stats.waiting_for_video_keyframe {
                                lang.text("viewer.waitingKeyframe").to_owned()
                            } else {
                                lang.text("viewer.receiving").to_owned()
                            };
                            wrap.child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        div()
                                            .px_4()
                                            .py_2()
                                            .rounded_lg()
                                            .bg(gpui::black().opacity(0.65))
                                            .text_sm()
                                            .text_color(gpui::white())
                                            .child(status),
                                    ),
                            )
                        },
                    )
                    .when(self.show_hud, |wrap| wrap.child(self.render_hud(cx))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compute_app_resize_dims, compute_orientation_window_size, did_orientation_flip,
        effective_screen_dims,
    };
    use crate::config::WindowSize;
    use hyperclix_core::ScreenConfig;
    use std::net::Ipv4Addr;

    fn sample_cfg(width: u32, height: u32, landscape: bool) -> ScreenConfig {
        ScreenConfig {
            phone_ip: Ipv4Addr::LOCALHOST,
            screen_id: 0,
            session_id: 1,
            port: 7236,
            width,
            height,
            real_width: 1200,
            real_height: 2668,
            landscape,
            app_name: String::new(),
            configuration: 0,
            support_max: 0,
            supports_volume: false,
            volume_value: 0,
        }
    }

    #[test]
    fn app_resize_anchors_long_edge_to_phone_native_resolution() {
        // Portrait phone (1200x2668) resized to a wider 16:10 desktop window keeps 2668 long edge.
        assert_eq!(
            compute_app_resize_dims((800, 500), (1200, 2668)),
            Some(WindowSize {
                width: 2668,
                height: 1668,
            })
        );
        // Portrait desktop window (460x844) keeps 2668 height instead of shrinking to 460x844.
        assert_eq!(
            compute_app_resize_dims((460, 844), (1200, 2668)),
            Some(WindowSize {
                width: 1454,
                height: 2668,
            })
        );
        assert_eq!(compute_app_resize_dims((0, 800), (1200, 2668)), None);
    }

    #[test]
    fn effective_screen_dims_honors_landscape_flag() {
        assert_eq!(
            effective_screen_dims(&sample_cfg(1200, 2668, false)),
            Some((1200, 2668))
        );
        assert_eq!(
            effective_screen_dims(&sample_cfg(1200, 2668, true)),
            Some((2668, 1200))
        );
        assert_eq!(
            effective_screen_dims(&sample_cfg(2668, 1200, true)),
            Some((2668, 1200))
        );
        assert_eq!(
            effective_screen_dims(&sample_cfg(0, 0, true)),
            Some((2668, 1200))
        );
    }

    #[test]
    fn orientation_flip_preserves_canvas_area_and_round_trips() {
        assert!(did_orientation_flip((1200, 2668), (2668, 1200)));
        assert!(!did_orientation_flip((1200, 2668), (720, 1600)));

        let landscape =
            compute_orientation_window_size((369.0, 854.0), (2668, 1200), (1920.0, 1080.0))
                .expect("portrait to landscape should resize");
        assert!((landscape.0 - 820.0).abs() <= 2.0);
        assert!((landscape.1 - 403.0).abs() <= 2.0);

        let portrait = compute_orientation_window_size(landscape, (1200, 2668), (1920.0, 1080.0))
            .expect("landscape to portrait should resize back");
        assert!((portrait.0 - 369.0).abs() <= 2.0);
        assert!((portrait.1 - 854.0).abs() <= 2.0);
    }
}

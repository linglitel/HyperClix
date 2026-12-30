//! Device workspace pages: Apps launcher, MiShare File Transfer, Clipboard Sync, and Phone Camera.
use crate::{
    media::DEFAULT_VIRTUAL_CAMERA_NAME,
    sys::window::CLIPBOARD_BACKEND_NAME,
    ui::{
        store::{AppStore, SessionView, UiCommand},
        util::{device_icon, format_bytes, link_badge, prompt_and_send_files},
    },
};
use gpui::{
    AnyElement, AppContext as _, ClipboardItem, Context, Entity, ExternalPaths,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, img, prelude::FluentBuilder as _,
    px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName;
use hyperclix_core::{CameraOptions, TransferDirection, TransferEvent};

const CAMERA_PRESETS: &[(u32, u32, &str)] = &[
    (1280, 720, "720p (1280×720)"),
    (1920, 1080, "1080p (1920×1080)"),
    (2560, 1440, "1440p (2560×1440)"),
];

fn render_no_device_placeholder(store: &Entity<AppStore>, cx: &gpui::App) -> AnyElement {
    let theme = cx.theme();
    let lang = store.read(cx).lang();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .child(
            Icon::new(IconName::Smartphone)
                .size_10()
                .text_color(theme.muted_foreground),
        )
        .child(
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(lang.text("common.connectPhoneFirst").to_owned()),
        )
        .into_any_element()
}

/// Phone screen mirroring and recent Android apps launcher.
pub struct AppsPage {
    store: Entity<AppStore>,
    search: Entity<InputState>,
    prefer_phone_ime: bool,
}

impl AppsPage {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = store
            .read(cx)
            .lang()
            .text("apps.searchPlaceholder")
            .to_owned();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        cx.subscribe_in(&search, window, |this, state, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let query = state.read(cx).value().trim().to_owned();
                if query.contains('.')
                    && let Some(sess) = this.store.read(cx).selected_session()
                    && sess.is_ip_link()
                {
                    let sid = sess.summary.session_id.clone();
                    this.store.read(cx).send(UiCommand::OpenApp {
                        session_id: sid,
                        package: query.clone(),
                        title: query,
                        prefer_phone_ime: this.prefer_phone_ime,
                    });
                }
            }
            cx.notify();
        })
        .detach();
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            search,
            prefer_phone_ime: false,
        }
    }
}

impl Render for AppsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let Some(session) = store.selected_session().cloned() else {
            return render_no_device_placeholder(&self.store, cx);
        };
        let sid = session.summary.session_id.clone();
        let ip_link = session.is_ip_link();
        let loading = store.loading_apps_session.as_deref() == Some(sid.as_str());
        let query = self.search.read(cx).value().trim().to_ascii_lowercase();
        let filtered: Vec<_> = session
            .apps
            .iter()
            .filter(|app| {
                query.is_empty()
                    || app.name.to_ascii_lowercase().contains(&query)
                    || app.package.to_ascii_lowercase().contains(&query)
            })
            .cloned()
            .collect();
        let icons = store.app_icons.clone();

        let sid_desktop = sid.clone();
        let sid_refresh = sid.clone();

        v_flex()
            .size_full()
            .p_5()
            .gap_4()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_lg()
                            .font_semibold()
                            .child(lang.text("nav.apps").to_owned()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Switch::new("apps-phone-ime")
                                    .small()
                                    .checked(self.prefer_phone_ime)
                                    .label(lang.text("viewer.imeLabel").to_owned())
                                    .on_click(cx.listener(|this, checked, _, cx| {
                                        this.prefer_phone_ime = *checked;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("apps-refresh")
                                    .icon(IconName::RefreshCw)
                                    .label(lang.text("common.refresh").to_owned())
                                    .outline()
                                    .small()
                                    .loading(loading)
                                    .disabled(!ip_link)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            s.fetch_apps(sid_refresh.clone(), cx)
                                        });
                                    })),
                            )
                            .child(
                                Button::new("apps-open-desktop")
                                    .icon(IconName::Cast)
                                    .label(lang.text("apps.openDesktop").to_owned())
                                    .primary()
                                    .small()
                                    .disabled(!ip_link)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::OpenDesktop(sid_desktop.clone()));
                                    })),
                            ),
                    ),
            )
            .child(
                Input::new(&self.search)
                    .prefix(Icon::new(IconName::Search).size_4())
                    .cleanable(true),
            )
            .child(v_flex().flex_1().overflow_y_scrollbar().child(
                if loading && filtered.is_empty() {
                    div()
                        .py_10()
                        .text_center()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(lang.text("apps.loading").to_owned())
                        .into_any_element()
                } else if filtered.is_empty() {
                    div()
                        .py_10()
                        .text_center()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(lang.text("apps.empty").to_owned())
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_3()
                        .children(filtered.into_iter().enumerate().map(|(i, app)| {
                            let pkg = app.package.clone();
                            let title = app.name.clone();
                            let sid_app = sid.clone();
                            let icon_img = icons.get(&app.package).cloned();
                            v_flex()
                                .id(SharedString::from(format!("phone-app-{i}")))
                                .w(px(124.))
                                .p_3()
                                .gap_2()
                                .items_center()
                                .rounded_xl()
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.background)
                                .cursor_pointer()
                                .hover(|s| s.border_color(theme.primary).bg(theme.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if ip_link {
                                        this.store.read(cx).send(UiCommand::OpenApp {
                                            session_id: sid_app.clone(),
                                            package: pkg.clone(),
                                            title: title.clone(),
                                            prefer_phone_ime: this.prefer_phone_ime,
                                        });
                                    }
                                }))
                                .child(
                                    div()
                                        .w(px(48.))
                                        .h(px(48.))
                                        .rounded_xl()
                                        .bg(theme.muted.opacity(0.45))
                                        .overflow_hidden()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(if let Some(render_img) = icon_img {
                                            img(render_img).size_full().into_any_element()
                                        } else {
                                            Icon::new(IconName::Smartphone)
                                                .size_6()
                                                .text_color(theme.muted_foreground)
                                                .into_any_element()
                                        }),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .text_center()
                                        .truncate()
                                        .text_xs()
                                        .font_medium()
                                        .child(app.name),
                                )
                        }))
                        .into_any_element()
                },
            ))
            .into_any_element()
    }
}

/// MiShare file transfer page with drag-and-drop zone, native file picker, and progress list.
pub struct FilesPage {
    store: Entity<AppStore>,
    target_session: Option<String>,
}

impl FilesPage {
    pub fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            target_session: None,
        }
    }

    fn effective_target<'a>(&self, store: &'a AppStore) -> Option<&'a SessionView> {
        self.target_session
            .as_deref()
            .and_then(|id| store.sessions.iter().find(|s| s.summary.session_id == id))
            .or_else(|| store.selected_session())
    }
}

impl Render for FilesPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let sessions = store.sessions.clone();
        let Some(session) = self.effective_target(store).cloned() else {
            return render_no_device_placeholder(&self.store, cx);
        };
        let sid = session.summary.session_id.clone();
        let device_name = session.name();
        let ip_link = session.is_ip_link();
        let received_dir = store
            .config
            .received_path()
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        let multi_device = sessions.len() > 1;
        let all_transfers: Vec<_> = sessions
            .iter()
            .flat_map(|s| {
                let s_id = s.summary.session_id.clone();
                let s_name = s.name();
                s.transfers
                    .iter()
                    .cloned()
                    .map(move |t| (s_id.clone(), s_name.clone(), t))
            })
            .collect();

        let sid_pick = sid.clone();
        let sid_drop = sid.clone();

        v_flex()
            .size_full()
            .p_5()
            .gap_4()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_lg()
                            .font_semibold()
                            .child(lang.text("nav.files").to_owned()),
                    )
                    .child(
                        Button::new("files-open-dir")
                            .icon(IconName::FolderOpen)
                            .label(lang.text("common.openReceivedDir").to_owned())
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.read(cx).send(UiCommand::OpenReceivedDir);
                            })),
                    ),
            )
            // Target device selector
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(theme.muted_foreground)
                            .child(format!("{}:", lang.text("files.sendTarget"))),
                    )
                    .children(sessions.iter().enumerate().map(|(i, s)| {
                        let s_id = s.summary.session_id.clone();
                        let active = s_id == sid;
                        let badge = link_badge(s.summary.link_kind, lang);
                        Button::new(SharedString::from(format!("files-target-{i}")))
                            .icon(device_icon(s.summary.device_type))
                            .label(format!("{} ({badge})", s.name()))
                            .xsmall()
                            .when(active, |b| b.primary())
                            .when(!active, |b| b.outline())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.target_session = Some(s_id.clone());
                                cx.notify();
                            }))
                    })),
            )
            // Drag & drop zone
            .child(
                v_flex()
                    .id("files-dropzone")
                    .w_full()
                    .h(px(180.))
                    .rounded_xl()
                    .border_2()
                    .border_dashed()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.22))
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .when(ip_link, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.border_color(theme.primary).bg(theme.accent.opacity(0.5)))
                    })
                    .drag_over::<ExternalPaths>(|s, _, _, cx| {
                        s.border_color(cx.theme().primary)
                            .bg(cx.theme().drop_target)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if ip_link {
                            prompt_and_send_files(&this.store, sid_pick.clone(), cx);
                        }
                    }))
                    .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                        let files: Vec<_> = paths.0.iter().cloned().collect();
                        if ip_link && !files.is_empty() {
                            this.store.read(cx).send(UiCommand::SendFiles {
                                session_id: sid_drop.clone(),
                                paths: files,
                            });
                        }
                    }))
                    .child(
                        Icon::new(IconName::Upload)
                            .size_8()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .text_color(if ip_link {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .child(if ip_link {
                                lang.format("files.dropzoneToDevice", &[("device", &device_name)])
                            } else {
                                lang.text("files.requiresIpLink").to_owned()
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{}: {received_dir}",
                                lang.text("files.receivedDir")
                            )),
                    ),
            )
            // Active transfers
            .child(
                v_flex()
                    .flex_1()
                    .overflow_y_scrollbar()
                    .gap_2()
                    .children(all_transfers.into_iter().enumerate().map(
                        |(i, (tx_sid, tx_dev, task))| {
                            let dir_label = match task.direction {
                                TransferDirection::Receive => lang.text("common.dir.incoming"),
                                TransferDirection::Send => lang.text("common.dir.outgoing"),
                            };
                            let (desc, pct) = match &task.event {
                                TransferEvent::Preparing => {
                                    (lang.text("app.transfer.preparing").to_owned(), 0.0_f32)
                                }
                                TransferEvent::WaitingForPhone => {
                                    (lang.text("app.transfer.waitingAccept").to_owned(), 0.0_f32)
                                }
                                TransferEvent::WaitingForIncoming => {
                                    (lang.text("common.dir.incoming").to_owned(), 0.0_f32)
                                }
                                TransferEvent::Progress {
                                    filename,
                                    transferred,
                                    total,
                                    file_index,
                                    file_count,
                                } => {
                                    let ratio = if *total > 0 {
                                        (*transferred as f32 / *total as f32).clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };
                                    (
                                        format!(
                                            "{filename} ({}/{}) · {} / {}",
                                            file_index + 1,
                                            file_count,
                                            format_bytes(*transferred),
                                            format_bytes(*total)
                                        ),
                                        ratio,
                                    )
                                }
                                _ => (lang.text("app.transfer.transferring").to_owned(), 0.5_f32),
                            };
                            let tid = task.task_id;
                            v_flex()
                                .p_3()
                                .gap_2()
                                .rounded_lg()
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.background)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .px_2()
                                                        .py(px(1.))
                                                        .rounded_md()
                                                        .bg(theme.secondary)
                                                        .text_xs()
                                                        .child(dir_label.to_owned()),
                                                )
                                                .when(multi_device, |row| {
                                                    row.child(
                                                        div()
                                                            .text_xs()
                                                            .font_medium()
                                                            .text_color(theme.muted_foreground)
                                                            .child(tx_dev),
                                                    )
                                                })
                                                .child(div().text_sm().child(desc)),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "tx-cancel-{i}"
                                            )))
                                            .label(lang.text("common.cancel").to_owned())
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store.read(cx).send(
                                                    UiCommand::CancelTransfer {
                                                        session_id: tx_sid.clone(),
                                                        task_id: tid.clone(),
                                                    },
                                                );
                                            })),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(theme.muted)
                                        .overflow_hidden()
                                        .child(
                                            div().h_full().w(gpui::relative(pct)).bg(theme.primary),
                                        ),
                                )
                        },
                    ))
                    .when_some(session.last_transfer.as_ref(), |col, (dir, ev)| {
                        let dir_label = match dir {
                            TransferDirection::Receive => lang.text("common.dir.incoming"),
                            TransferDirection::Send => lang.text("common.dir.outgoing"),
                        };
                        let summary_text = match ev {
                            TransferEvent::Complete(s) => format!(
                                "{} · {} ({})",
                                lang.text("app.transfer.completed"),
                                lang.format(
                                    "dashboard.filesCount",
                                    &[("count", &s.files.len().to_string())]
                                ),
                                format_bytes(s.bytes)
                            ),
                            TransferEvent::Failed { message } => message.clone(),
                            TransferEvent::Cancelled => {
                                lang.text("app.transfer.cancelled").to_owned()
                            }
                            _ => return col,
                        };
                        col.child(
                            h_flex()
                                .p_3()
                                .gap_2()
                                .rounded_lg()
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.muted.opacity(0.2))
                                .items_center()
                                .child(Icon::new(IconName::CircleCheck).size_4())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("{dir_label} · {summary_text}")),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }
}

/// Clipboard sync controls, manual text push, and in-memory session history.
pub struct ClipboardPage {
    store: Entity<AppStore>,
    draft: Entity<InputState>,
    target_session: Option<String>,
}

impl ClipboardPage {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = store
            .read(cx)
            .lang()
            .text("clipboard.placeholderEnabled")
            .to_owned();
        let draft = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        cx.subscribe_in(
            &draft,
            window,
            |this, state, event: &InputEvent, window, cx| {
                if matches!(
                    event,
                    InputEvent::PressEnter {
                        secondary: true,
                        ..
                    }
                ) {
                    this.send_draft(state, window, cx);
                }
            },
        )
        .detach();
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            draft,
            target_session: None,
        }
    }

    fn effective_target(&self, store: &AppStore) -> Option<String> {
        self.target_session.as_ref().and_then(|id| {
            store
                .sessions
                .iter()
                .any(|s| s.clipboard_enabled && &s.summary.session_id == id)
                .then(|| id.clone())
        })
    }

    fn send_draft(&self, state: &Entity<InputState>, window: &mut Window, cx: &mut Context<Self>) {
        let text = state.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let store = self.store.read(cx);
        let session_id = self.effective_target(store);
        store.send(UiCommand::PublishClipboard { session_id, text });
        state.update(cx, |s, cx| s.set_value("", window, cx));
    }
}

impl Render for ClipboardPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let sessions = store.sessions.clone();
        let any_enabled = sessions.iter().any(|s| s.clipboard_enabled);
        let manual_only = store
            .environment
            .as_ref()
            .is_some_and(|e| !e.system_clipboard);
        let effective_target = self.effective_target(store);
        let history = store.clipboard_history.clone();

        v_flex()
            .size_full()
            .p_5()
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_semibold()
                    .child(lang.text("nav.clipboard").to_owned()),
            )
            // Per-device sync toggles
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .child(lang.text("clipboard.connectedDevices").to_owned()),
                    )
                    .when(manual_only, |col| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(lang.format(
                                    "clipboard.manualOnlyHint",
                                    &[("backend", CLIPBOARD_BACKEND_NAME)],
                                )),
                        )
                    })
                    .child(if sessions.is_empty() {
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(lang.text("common.connectPhoneFirst").to_owned())
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_2()
                            .children(sessions.iter().enumerate().map(|(i, s)| {
                                let sid = s.summary.session_id.clone();
                                let on = s.clipboard_enabled;
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(Icon::new(device_icon(s.summary.device_type)).size_4())
                                            .child(div().text_sm().child(s.name())),
                                    )
                                    .child(
                                        Switch::new(SharedString::from(format!("clip-dev-{i}")))
                                            .small()
                                            .checked(on)
                                            .on_click(cx.listener(move |this, checked, _, cx| {
                                                this.store.read(cx).send(UiCommand::SetClipboard {
                                                    session_id: sid.clone(),
                                                    enabled: *checked,
                                                });
                                            })),
                                    )
                            }))
                            .into_any_element()
                    }),
            )
            // Target device selector (all enabled devices or a specific connected device)
            .when(!sessions.is_empty(), |col| {
                col.child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .flex_wrap()
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .text_color(theme.muted_foreground)
                                .child(format!("{}:", lang.text("clipboard.sendTarget"))),
                        )
                        .child(
                            Button::new("clip-target-all")
                                .label(lang.text("clipboard.targetAll").to_owned())
                                .xsmall()
                                .disabled(!any_enabled)
                                .when(effective_target.is_none(), |b| b.primary())
                                .when(effective_target.is_some(), |b| b.outline())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.target_session = None;
                                    cx.notify();
                                })),
                        )
                        .children(sessions.iter().enumerate().map(|(i, s)| {
                            let sid = s.summary.session_id.clone();
                            let active = effective_target.as_deref() == Some(sid.as_str());
                            let enabled = s.clipboard_enabled;
                            Button::new(SharedString::from(format!("clip-target-{i}")))
                                .icon(device_icon(s.summary.device_type))
                                .label(s.name())
                                .xsmall()
                                .disabled(!enabled)
                                .when(!enabled, |b| {
                                    b.tooltip(lang.text("clipboard.placeholderDisabled").to_owned())
                                })
                                .when(active, |b| b.primary())
                                .when(!active, |b| b.outline())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.target_session = Some(sid.clone());
                                    cx.notify();
                                }))
                        })),
                )
            })
            // Manual text send bar
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.draft).disabled(!any_enabled)),
                    )
                    .child(
                        Button::new("clip-send-btn")
                            .icon(IconName::Send)
                            .label(lang.text("clipboard.sendToPhone").to_owned())
                            .primary()
                            .disabled(!any_enabled)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let draft = this.draft.clone();
                                this.send_draft(&draft, window, cx);
                            })),
                    ),
            )
            // Session history list
            .child(
                v_flex()
                    .flex_1()
                    .gap_2()
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div().text_sm().font_medium().child(lang.format(
                                    "clipboard.sessionHistory",
                                    &[("count", &history.len().to_string())],
                                )),
                            )
                            .when(!history.is_empty(), |row| {
                                row.child(
                                    Button::new("clip-clear-history")
                                        .label(lang.text("common.clear").to_owned())
                                        .ghost()
                                        .xsmall()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.store
                                                .update(cx, |s, cx| s.clear_clipboard_history(cx));
                                        })),
                                )
                            }),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .overflow_y_scrollbar()
                            .gap_2()
                            .child(if history.is_empty() {
                                div()
                                    .py_8()
                                    .text_center()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(lang.text("clipboard.empty").to_owned())
                                    .into_any_element()
                            } else {
                                v_flex()
                                    .gap_2()
                                    .children(history.into_iter().map(|entry| {
                                        let dir_label = if entry.incoming {
                                            lang.text("common.dir.incoming")
                                        } else {
                                            lang.text("common.dir.outgoing")
                                        };
                                        let preview = if !entry.content.files.is_empty() {
                                            lang.format(
                                                "dashboard.filesCount",
                                                &[(
                                                    "count",
                                                    &entry.content.files.len().to_string(),
                                                )],
                                            )
                                        } else if let Some(t) = &entry.content.text {
                                            t.clone()
                                        } else {
                                            lang.text("dashboard.richText").to_owned()
                                        };
                                        let copy_text = entry.content.text.clone();
                                        let resend_text = entry.content.text.clone();
                                        let eid = entry.id;
                                        v_flex()
                                            .p_3()
                                            .gap_1p5()
                                            .rounded_lg()
                                            .border_1()
                                            .border_color(theme.border)
                                            .bg(theme.background)
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(theme.muted_foreground)
                                                            .child(format!(
                                                                "{dir_label} · {} · {}",
                                                                entry.device_name, entry.timestamp
                                                            )),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .gap_1()
                                                            .when_some(copy_text, |r, txt| {
                                                                r.child(
                                                                    Button::new(
                                                                        SharedString::from(
                                                                            format!(
                                                                                "clip-copy-{eid}"
                                                                            ),
                                                                        ),
                                                                    )
                                                                    .icon(IconName::Copy)
                                                                    .label(
                                                                        lang.text("common.copy")
                                                                            .to_owned(),
                                                                    )
                                                                    .ghost()
                                                                    .xsmall()
                                                                    .on_click(move |_, _, cx| {
                                                                        cx.write_to_clipboard(
                                                                            ClipboardItem::new_string(
                                                                                txt.clone(),
                                                                            ),
                                                                        );
                                                                    }),
                                                                )
                                                            })
                                                            .when_some(resend_text, |r, txt| {
                                                                r.child(
                                                                    Button::new(
                                                                        SharedString::from(
                                                                            format!(
                                                                                "clip-resend-{eid}"
                                                                            ),
                                                                        ),
                                                                    )
                                                                    .icon(IconName::Send)
                                                                    .label(
                                                                        lang.text(
                                                                            "clipboard.resend",
                                                                        )
                                                                        .to_owned(),
                                                                    )
                                                                    .ghost()
                                                                    .xsmall()
                                                                    .disabled(!any_enabled)
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            let store =
                                                                                this.store.read(cx);
                                                                            let session_id =
                                                                                this.effective_target(
                                                                                    store,
                                                                                );
                                                                            store.send(
                                                                                UiCommand::PublishClipboard {
                                                                                    session_id,
                                                                                    text: txt.clone(),
                                                                                },
                                                                            );
                                                                        },
                                                                    )),
                                                                )
                                                            }),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(theme.foreground)
                                                    .child(preview),
                                            )
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
    }
}

/// Phone distributed camera preview and virtual camera configuration page.
pub struct CameraPage {
    store: Entity<AppStore>,
    camera_id: u32,
    preset_idx: usize,
    enable_vcam: bool,
    vcam_name: Entity<InputState>,
}

impl CameraPage {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let vcam_name = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(DEFAULT_VIRTUAL_CAMERA_NAME)
                .placeholder(DEFAULT_VIRTUAL_CAMERA_NAME)
        });
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            camera_id: 0,
            preset_idx: 0,
            enable_vcam: false,
            vcam_name,
        }
    }
}

impl Render for CameraPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let Some(session) = store.selected_session().cloned() else {
            return render_no_device_placeholder(&self.store, cx);
        };
        let sid = session.summary.session_id.clone();
        let ip_link = session.is_ip_link();

        v_flex()
            .size_full()
            .p_5()
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_semibold()
                    .child(lang.text("nav.camera").to_owned()),
            )
            .child(
                v_flex()
                    .max_w(px(560.))
                    .p_5()
                    .gap_4()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    // Lens picker
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .child(lang.text("camera.lens").to_owned()),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("cam-rear")
                                            .label(lang.text("camera.rear").to_owned())
                                            .small()
                                            .when(self.camera_id == 0, |b| b.primary())
                                            .when(self.camera_id != 0, |b| b.outline())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.camera_id = 0;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("cam-front")
                                            .label(lang.text("camera.front").to_owned())
                                            .small()
                                            .when(self.camera_id == 1, |b| b.primary())
                                            .when(self.camera_id != 1, |b| b.outline())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.camera_id = 1;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    // Resolution presets
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .child(lang.text("camera.resolution").to_owned()),
                            )
                            .child(h_flex().gap_2().children(
                                CAMERA_PRESETS.iter().enumerate().map(|(i, (_, _, label))| {
                                    let active = self.preset_idx == i;
                                    Button::new(SharedString::from(format!("cam-res-{i}")))
                                        .label((*label).to_owned())
                                        .small()
                                        .when(active, |b| b.primary())
                                        .when(!active, |b| b.outline())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.preset_idx = i;
                                            cx.notify();
                                        }))
                                }),
                            )),
                    )
                    // Virtual camera toggle + device name
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div().text_sm().font_medium().child(
                                            lang.text("camera.virtualCameraToggle").to_owned(),
                                        ),
                                    )
                                    .child(
                                        Switch::new("cam-vcam-switch")
                                            .checked(self.enable_vcam)
                                            .on_click(cx.listener(|this, checked, _, cx| {
                                                this.enable_vcam = *checked;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .when(self.enable_vcam, |col| {
                                col.child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(
                                                    lang.text("camera.virtualCameraName")
                                                        .to_owned(),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .child(Input::new(&self.vcam_name).small()),
                                        ),
                                )
                            }),
                    )
                    // Start Preview CTA
                    .child(
                        h_flex().justify_end().child(
                            Button::new("cam-start")
                                .icon(IconName::Camera)
                                .label(lang.text("camera.openPreview").to_owned())
                                .primary()
                                .disabled(!ip_link)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let (w, h, _) = CAMERA_PRESETS[this.preset_idx];
                                    let vcam = this.enable_vcam.then(|| {
                                        let name =
                                            this.vcam_name.read(cx).value().trim().to_owned();
                                        if name.is_empty() {
                                            DEFAULT_VIRTUAL_CAMERA_NAME.to_owned()
                                        } else {
                                            name
                                        }
                                    });
                                    this.store.read(cx).send(UiCommand::OpenCamera {
                                        session_id: sid.clone(),
                                        options: CameraOptions {
                                            camera_id: this.camera_id,
                                            width: w,
                                            height: h,
                                            ..CameraOptions::default()
                                        },
                                        virtual_camera: vcam,
                                    });
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }
}

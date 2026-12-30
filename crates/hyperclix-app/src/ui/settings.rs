//! Application settings page with explicit adapter selection and compile-time OS capability rows.
use crate::{
    config::{Config, ThemePreference},
    i18n::Language,
    sys::{hwaccel::BACKEND_NAME as HW_DECODE_BACKEND_NAME, window::SUPPORTS_FLOATING_HINT},
    ui::{
        store::{AppStore, UiCommand},
        util::default_device_name,
    },
};
use gpui::{
    AnyElement, AppContext as _, Context, Entity, IntoElement, ParentElement as _,
    PathPromptOptions, Render, SharedString, Styled as _, Window, div, prelude::FluentBuilder as _,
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
use std::rc::Rc;

type WizardTrigger = Rc<dyn Fn(&mut Window, &mut gpui::App)>;

pub struct SettingsPage {
    store: Entity<AppStore>,
    device_name: Entity<InputState>,
    synced_device_name: String,
    received_dir: Entity<InputState>,
    on_rerun_wizard: WizardTrigger,
}

impl SettingsPage {
    pub fn new(
        store: Entity<AppStore>,
        on_rerun_wizard: impl Fn(&mut Window, &mut gpui::App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let cfg = store.read(cx).config.clone();
        let synced_device_name = cfg.device_name.clone();
        let placeholder = default_device_name();
        let device_name = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(cfg.device_name)
                .placeholder(placeholder)
        });
        let received_dir = cx.new(|cx| InputState::new(window, cx).default_value(cfg.received_dir));

        cx.subscribe_in(
            &device_name,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let val = state.read(cx).value().to_string();
                    this.synced_device_name = val.clone();
                    this.mutate_config(cx, |c| c.device_name = val);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &received_dir,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let val = state.read(cx).value().to_string();
                    this.mutate_config(cx, |c| c.received_dir = val);
                }
            },
        )
        .detach();
        cx.observe_in(&store, window, |this, store, window, cx| {
            let next_name = store.read(cx).config.device_name.clone();
            if next_name != this.synced_device_name {
                this.synced_device_name = next_name.clone();
                this.device_name
                    .update(cx, |s, cx| s.set_value(next_name, window, cx));
            }
            cx.notify();
        })
        .detach();
        Self {
            store,
            device_name,
            synced_device_name,
            received_dir,
            on_rerun_wizard: Rc::new(on_rerun_wizard),
        }
    }

    fn mutate_config(&self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Config)) {
        let mut next = self.store.read(cx).config.clone();
        edit(&mut next);
        self.store
            .read(cx)
            .send(UiCommand::SaveConfig(Box::new(next)));
    }

    fn choose_received_dir(&self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        let store = self.store.clone();
        let input = self.received_dir.clone();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(dir) = paths.into_iter().next()
            {
                let path_str = dir.display().to_string();
                let _ = cx.update(|window, cx| {
                    input.update(cx, |s, cx| s.set_value(path_str.clone(), window, cx));
                    let mut next = store.read(cx).config.clone();
                    next.received_dir = path_str;
                    store.read(cx).send(UiCommand::SaveConfig(Box::new(next)));
                });
            }
        })
        .detach();
    }

    fn toggle_row(
        &self,
        id: &'static str,
        title: String,
        hint: Option<String>,
        checked: bool,
        on_change: impl Fn(&mut Self, bool, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .w_full()
            .justify_between()
            .items_center()
            .gap_4()
            .py_2()
            .child(
                v_flex()
                    .flex_1()
                    .gap(px(2.))
                    .child(div().text_sm().font_medium().child(title))
                    .when_some(hint, |col, h| {
                        col.child(div().text_xs().text_color(theme.muted_foreground).child(h))
                    }),
            )
            .child(
                Switch::new(id)
                    .checked(checked)
                    .on_click(cx.listener(move |this, val, _, cx| on_change(this, *val, cx))),
            )
            .into_any_element()
    }
}

impl Render for SettingsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors;
        let store = self.store.read(cx);
        let lang = store.lang();
        let cfg = store.config.clone();
        let has_sessions = !store.sessions.is_empty();
        let adapters = store
            .environment
            .as_ref()
            .map(|e| e.adapters.clone())
            .unwrap_or_default();
        let wifi_adapters: Vec<_> = adapters.iter().filter(|a| a.wireless).collect();
        let wifi_detail = store
            .environment
            .as_ref()
            .and_then(|e| e.wifi.as_ref())
            .map(|r| match r {
                Ok(info) => info.detail.clone(),
                Err(err) => err.to_string(),
            });
        let autostart_enabled = store
            .environment
            .as_ref()
            .and_then(|e| e.autostart.as_ref().ok().copied())
            .unwrap_or(false);
        let resolved_dir = cfg
            .received_path()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let on_wizard = self.on_rerun_wizard.clone();

        let card = |cx: &gpui::App| {
            v_flex()
                .w_full()
                .max_w(px(760.))
                .p_4()
                .gap_3()
                .rounded_xl()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().background)
        };

        v_flex()
            .size_full()
            .p_5()
            .gap_4()
            .overflow_y_scrollbar()
            .child(
                div()
                    .text_lg()
                    .font_semibold()
                    .child(lang.text("nav.settings").to_owned()),
            )
            // Card 1: Theme, Language & PC Display Name
            .child(
                card(cx)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .child(lang.text("settings.theme").to_owned()),
                            )
                            .child(
                                h_flex().gap_1p5().children(
                                    [
                                        (ThemePreference::System, lang.text("common.theme.system")),
                                        (ThemePreference::Light, lang.text("common.theme.light")),
                                        (ThemePreference::Dark, lang.text("common.theme.dark")),
                                    ]
                                    .into_iter()
                                    .enumerate()
                                    .map(
                                        |(i, (val, label))| {
                                            let active = cfg.theme == val;
                                            Button::new(SharedString::from(format!(
                                                "set-theme-{i}"
                                            )))
                                            .label(label.to_owned())
                                            .small()
                                            .when(active, |b| b.primary())
                                            .when(!active, |b| b.outline())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.mutate_config(cx, |c| c.theme = val);
                                            }))
                                        },
                                    ),
                                ),
                            ),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .child(lang.text("settings.language").to_owned()),
                            )
                            .child(
                                h_flex().gap_1p5().children(
                                    [
                                        (Language::System, lang.text("settings.languageAuto")),
                                        (Language::Chinese, "简体中文"),
                                        (Language::English, "English"),
                                    ]
                                    .into_iter()
                                    .enumerate()
                                    .map(
                                        |(i, (val, label))| {
                                            let active = cfg.language == val;
                                            Button::new(SharedString::from(format!("set-lang-{i}")))
                                                .label(label.to_owned())
                                                .small()
                                                .when(active, |b| b.primary())
                                                .when(!active, |b| b.outline())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.mutate_config(cx, |c| c.language = val);
                                                }))
                                        },
                                    ),
                                ),
                            ),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_4()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .child(lang.text("settings.deviceName").to_owned()),
                            )
                            .child(
                                div()
                                    .w(px(280.))
                                    .child(Input::new(&self.device_name).small()),
                            ),
                    ),
            )
            // Card 2: Explicit LAN & Wi-Fi Direct Adapters
            .child(
                card(cx)
                    .when(has_sessions, |col| {
                        col.child(
                            h_flex()
                                .p_2p5()
                                .gap_2()
                                .rounded_lg()
                                .bg(theme.warning.opacity(0.14))
                                .items_center()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size_4()
                                        .text_color(theme.warning),
                                )
                                .child(
                                    div().text_xs().child(
                                        lang.text("settings.disconnectBeforeAdapterChange")
                                            .to_owned(),
                                    ),
                                ),
                        )
                    })
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .child(lang.text("settings.lanNic").to_owned()),
                            )
                            .child(if adapters.is_empty() {
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(lang.text("settings.noLanNic").to_owned())
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .child({
                                        let active = cfg.lan_adapter_id.is_none();
                                        Button::new("set-lan-off")
                                            .label(lang.text("dashboard.disabled").to_owned())
                                            .small()
                                            .disabled(has_sessions)
                                            .when(active, |b| b.primary())
                                            .when(!active, |b| b.outline())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.mutate_config(cx, |c| c.lan_adapter_id = None);
                                            }))
                                    })
                                    .children(adapters.iter().enumerate().map(|(i, a)| {
                                        let active =
                                            cfg.lan_adapter_id.as_deref() == Some(a.id.as_str());
                                        let id = a.id.clone();
                                        Button::new(SharedString::from(format!("set-lan-{i}")))
                                            .icon(if a.wireless {
                                                IconName::Wifi
                                            } else {
                                                IconName::Globe
                                            })
                                            .label(a.name.clone())
                                            .small()
                                            .disabled(has_sessions)
                                            .when(active, |b| b.primary())
                                            .when(!active, |b| b.outline())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let id = id.clone();
                                                this.mutate_config(cx, |c| {
                                                    c.lan_adapter_id = Some(id)
                                                });
                                            }))
                                    }))
                                    .into_any_element()
                            }),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .child(lang.text("settings.wifiNic").to_owned()),
                            )
                            .child(if wifi_adapters.is_empty() {
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(lang.text("dashboard.noWifiIface").to_owned())
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .child({
                                        let active = cfg.wifi_adapter_id.is_none();
                                        Button::new("set-wifi-off")
                                            .label(lang.text("dashboard.disabled").to_owned())
                                            .small()
                                            .disabled(has_sessions)
                                            .when(active, |b| b.primary())
                                            .when(!active, |b| b.outline())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.mutate_config(cx, |c| {
                                                    c.wifi_adapter_id = None
                                                });
                                            }))
                                    })
                                    .children(wifi_adapters.iter().enumerate().map(|(i, a)| {
                                        let active =
                                            cfg.wifi_adapter_id.as_deref() == Some(a.id.as_str());
                                        let id = a.id.clone();
                                        Button::new(SharedString::from(format!("set-wifi-{i}")))
                                            .icon(IconName::Wifi)
                                            .label(a.name.clone())
                                            .small()
                                            .disabled(has_sessions)
                                            .when(active, |b| b.primary())
                                            .when(!active, |b| b.outline())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let id = id.clone();
                                                this.mutate_config(cx, |c| {
                                                    c.wifi_adapter_id = Some(id)
                                                });
                                            }))
                                    }))
                                    .into_any_element()
                            })
                            .when_some(wifi_detail, |col, detail| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(detail),
                                )
                            }),
                    ),
            )
            // Card 3: File Transfer Settings
            .child(
                card(cx)
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .child(lang.text("settings.receivedDir").to_owned()),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .child(Input::new(&self.received_dir).small()),
                                    )
                                    .child(
                                        Button::new("set-choose-dir")
                                            .icon(IconName::Folder)
                                            .label(lang.text("common.chooseDir").to_owned())
                                            .outline()
                                            .small()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.choose_received_dir(window, cx);
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(lang.text("settings.receivedDirHint").to_owned()),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                lang.format(
                                    "settings.receivedDirResolved",
                                    &[("path", &resolved_dir)],
                                ),
                            )),
                    )
                    .child(self.toggle_row(
                        "set-received-flat",
                        lang.text("settings.receivedFlat").to_owned(),
                        Some(lang.text("settings.receivedFlatHint").to_owned()),
                        cfg.received_flat,
                        |this, v, cx| this.mutate_config(cx, |c| c.received_flat = v),
                        cx,
                    ))
                    .child(self.toggle_row(
                        "set-notify-recv",
                        lang.text("settings.notifyOnReceive").to_owned(),
                        None,
                        cfg.notify_on_receive,
                        |this, v, cx| this.mutate_config(cx, |c| c.notify_on_receive = v),
                        cx,
                    )),
            )
            // Card 4: Connection, Mirroring & Media
            .child(
                card(cx)
                    .child(self.toggle_row(
                        "set-auto-connect",
                        lang.text("settings.autoConnectOnBoot").to_owned(),
                        Some(lang.text("settings.autoConnectOnBootHint").to_owned()),
                        cfg.auto_connect,
                        |this, v, cx| this.mutate_config(cx, |c| c.auto_connect = v),
                        cx,
                    ))
                    .child(self.toggle_row(
                        "set-auto-relay",
                        lang.text("settings.autoRelay").to_owned(),
                        None,
                        cfg.auto_relay,
                        |this, v, cx| this.mutate_config(cx, |c| c.auto_relay = v),
                        cx,
                    ))
                    .child(self.toggle_row(
                        "set-auto-clip",
                        lang.text("settings.autoClipboard").to_owned(),
                        None,
                        cfg.auto_clipboard,
                        |this, v, cx| this.mutate_config(cx, |c| c.auto_clipboard = v),
                        cx,
                    ))
                    .child(self.toggle_row(
                        "set-auto-call",
                        lang.text("calling.autoEnableTitle").to_owned(),
                        Some(lang.text("calling.autoEnableDesc").to_owned()),
                        cfg.auto_calling,
                        |this, v, cx| this.mutate_config(cx, |c| c.auto_calling = v),
                        cx,
                    ))
                    .child(self.toggle_row(
                        "set-auto-mirror",
                        lang.text("settings.autoMirror").to_owned(),
                        None,
                        cfg.auto_mirror,
                        |this, v, cx| this.mutate_config(cx, |c| c.auto_mirror = v),
                        cx,
                    ))
                    .child(self.toggle_row(
                        "set-right-back",
                        lang.text("settings.rightClickBack").to_owned(),
                        None,
                        cfg.right_click_back,
                        |this, v, cx| this.mutate_config(cx, |c| c.right_click_back = v),
                        cx,
                    ))
                    .when(SUPPORTS_FLOATING_HINT, |col| {
                        col.child(self.toggle_row(
                            "set-float-viewer",
                            lang.text("settings.floatingViewerWindow").to_owned(),
                            Some(lang.text("settings.floatingViewerWindowHint").to_owned()),
                            cfg.floating_viewer_window,
                            |this, v, cx| this.mutate_config(cx, |c| c.floating_viewer_window = v),
                            cx,
                        ))
                    })
                    .child(self.toggle_row(
                        "set-hw-decode",
                        lang.format("settings.hwDecode", &[("backend", HW_DECODE_BACKEND_NAME)]),
                        Some(lang.text("settings.hwDecodeHint").to_owned()),
                        cfg.hw_decode,
                        |this, v, cx| this.mutate_config(cx, |c| c.hw_decode = v),
                        cx,
                    ))
                    .child(self.toggle_row(
                        "set-audio-play",
                        lang.text("settings.audioPlayback").to_owned(),
                        None,
                        cfg.audio_playback,
                        |this, v, cx| this.mutate_config(cx, |c| c.audio_playback = v),
                        cx,
                    )),
            )
            // Card 5: Remembered App Window Sizes
            .child(
                card(cx)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div().text_sm().font_medium().child(
                                            lang.text("settings.appWindowMemory").to_owned(),
                                        ),
                                    )
                                    .child(
                                        div().text_xs().text_color(theme.muted_foreground).child(
                                            lang.text("settings.appWindowMemoryHint").to_owned(),
                                        ),
                                    ),
                            )
                            .when(!cfg.app_window_sizes.is_empty(), |row| {
                                row.child(
                                    Button::new("set-reset-app-sizes")
                                        .label(lang.text("common.reset").to_owned())
                                        .outline()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.mutate_config(cx, |c| c.app_window_sizes.clear());
                                        })),
                                )
                            }),
                    )
                    .child(if cfg.app_window_sizes.is_empty() {
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(lang.text("settings.appWindowMemoryEmpty").to_owned())
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_1p5()
                            .children(cfg.app_window_sizes.iter().enumerate().map(
                                |(i, (pkg, sz))| {
                                    let pkg_del = pkg.clone();
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_1p5()
                                        .rounded_md()
                                        .bg(theme.muted.opacity(0.25))
                                        .child(div().text_xs().font_medium().child(pkg.clone()))
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(format!(
                                                            "{}×{}",
                                                            sz.width, sz.height
                                                        )),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "app-sz-del-{i}"
                                                    )))
                                                    .icon(IconName::Trash)
                                                    .tooltip(
                                                        lang.text("settings.removeAppSize")
                                                            .to_owned(),
                                                    )
                                                    .ghost()
                                                    .xsmall()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        let p = pkg_del.clone();
                                                        this.mutate_config(cx, |c| {
                                                            c.app_window_sizes.remove(&p);
                                                        });
                                                    })),
                                                ),
                                        )
                                },
                            ))
                            .into_any_element()
                    }),
            )
            // Card 6: System Autostart & Wizard
            .child(
                card(cx)
                    .child(self.toggle_row(
                        "set-autostart",
                        lang.text("settings.autostart").to_owned(),
                        None,
                        autostart_enabled,
                        |this, v, cx| this.store.read(cx).send(UiCommand::SetAutostart(v)),
                        cx,
                    ))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .pt_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .child(lang.text("settings.wizard").to_owned()),
                            )
                            .child(
                                Button::new("set-rerun-wizard")
                                    .icon(IconName::Sparkles)
                                    .label(lang.text("settings.rerunWizard").to_owned())
                                    .outline()
                                    .small()
                                    .on_click(move |_, window, cx| on_wizard(window, cx)),
                            ),
                    ),
            )
    }
}

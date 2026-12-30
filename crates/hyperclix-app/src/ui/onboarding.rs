//! First-run EULA agreement gate, 4-step Setup Wizard, and QR Sign-In view.
use crate::{
    i18n::Language,
    sys::{hwaccel::BACKEND_NAME as HW_DECODE_BACKEND_NAME, window::CLIPBOARD_BACKEND_NAME},
    ui::{
        store::{AppStore, UiCommand},
        util::default_device_name,
    },
};
use gpui::{
    AnyElement, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, img, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit_assets::IconName;
use std::time::{Duration, Instant};

const REGIONS: &[(&str, &str)] = &[
    ("cn", "region.cn"),
    ("sg", "region.sg"),
    ("de", "region.de"),
    ("ru", "region.ru"),
    ("i2", "region.i2"),
    ("us", "region.us"),
];

/// Full-window EULA gate modal shown until `config.eula_accepted` is true.
pub struct EulaModal {
    store: Entity<AppStore>,
    accepted: bool,
}

impl EulaModal {
    pub fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            accepted: false,
        }
    }
}

impl Render for EulaModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let lang = self.store.read(cx).lang();
        let sections = [
            ("eula.sec1.title", "eula.sec1.body"),
            ("eula.sec2.title", "eula.sec2.body"),
            ("eula.sec3.title", "eula.sec3.body"),
            ("eula.sec4.title", "eula.sec4.body"),
        ];

        div()
            .absolute()
            .inset_0()
            .bg(theme.background.opacity(0.92))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                v_flex()
                    .w(px(640.))
                    .max_h(px(620.))
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .shadow_lg()
                    .p_6()
                    .gap_4()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_semibold()
                                    .text_color(theme.foreground)
                                    .child(lang.text("eula.title").to_owned()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(lang.text("eula.intro").to_owned()),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .overflow_y_scrollbar()
                            .gap_3()
                            .p_4()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.muted.opacity(0.25))
                            .children(sections.into_iter().map(|(title, body)| {
                                v_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_semibold()
                                            .text_color(theme.foreground)
                                            .child(lang.text(title).to_owned()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(lang.text(body).to_owned()),
                                    )
                            })),
                    )
                    .child(
                        Checkbox::new("eula-accept-checkbox")
                            .checked(self.accepted)
                            .label(lang.text("eula.checkbox").to_owned())
                            .on_click(cx.listener(|this, checked, _, cx| {
                                this.accepted = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("eula-decline")
                                    .label(lang.text("eula.decline").to_owned())
                                    .outline()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store.read(cx).send(UiCommand::Shutdown);
                                        cx.quit();
                                    })),
                            )
                            .child(
                                Button::new("eula-accept")
                                    .label(lang.text("eula.accept").to_owned())
                                    .primary()
                                    .disabled(!self.accepted)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let mut cfg = this.store.read(cx).config.clone();
                                        cfg.eula_accepted = true;
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::SaveConfig(Box::new(cfg)));
                                    })),
                            ),
                    ),
            )
    }
}

/// Reusable QR login modal panel.
pub struct QrLoginModal {
    store: Entity<AppStore>,
}

impl QrLoginModal {
    pub fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        let store_tick = store.clone();
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let res = weak.update(cx, |_, cx| {
                    if store_tick.read(cx).qr.open {
                        cx.notify();
                    }
                });
                if res.is_err() {
                    break;
                }
            }
        })
        .detach();
        Self { store }
    }
}

impl Render for QrLoginModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let qr = store.qr.clone();

        div()
            .absolute()
            .inset_0()
            .bg(theme.background.opacity(0.75))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                v_flex()
                    .w(px(460.))
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .shadow_lg()
                    .p_6()
                    .gap_4()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_base()
                                    .font_semibold()
                                    .child(lang.text("qr.title").to_owned()),
                            )
                            .child(
                                Button::new("qr-close")
                                    .icon(IconName::X)
                                    .ghost()
                                    .xsmall()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |s, cx| s.close_qr_login(cx));
                                    })),
                            ),
                    )
                    .child(render_qr_body(&self.store, lang, &qr, cx)),
            )
    }
}

/// Shared QR body used in both the standalone QR modal and Wizard Step 2.
fn render_qr_body<V: 'static>(
    store: &Entity<AppStore>,
    lang: Language,
    qr: &crate::ui::store::QrState,
    cx: &mut Context<V>,
) -> AnyElement {
    let theme = cx.theme();
    let remaining_text = qr.expires_at.map(|deadline| {
        let now = Instant::now();
        if deadline <= now {
            lang.text("qr.expired").to_owned()
        } else {
            let secs = deadline.duration_since(now).as_secs();
            let mins = format!("{:02}", secs / 60);
            let rem = format!("{:02}", secs % 60);
            lang.format("qr.remaining", &[("mins", &mins), ("secs", &rem)])
        }
    });

    v_flex()
        .items_center()
        .gap_4()
        // Region pills
        .child(
            v_flex()
                .w_full()
                .gap_1p5()
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(theme.muted_foreground)
                        .child(lang.text("qr.region").to_owned()),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1p5()
                        .children(REGIONS.iter().map(|(slug, key)| {
                            let active = qr.region == *slug;
                            let slug_owned = (*slug).to_owned();
                            let store_click = store.clone();
                            Button::new(SharedString::from(format!("qr-reg-{slug}")))
                                .label(lang.text(key).to_owned())
                                .xsmall()
                                .when(active, |b| b.primary())
                                .when(!active, |b| b.outline())
                                .on_click(move |_, _, cx| {
                                    store_click.update(cx, |s, cx| {
                                        s.open_qr_login(slug_owned.clone(), cx)
                                    });
                                })
                        })),
                ),
        )
        // QR preview box
        .child(
            div()
                .w(px(220.))
                .h(px(220.))
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .bg(gpui::white())
                .p_3()
                .flex()
                .items_center()
                .justify_center()
                .child(if let Some(image) = &qr.image {
                    img(image.clone()).size_full().into_any_element()
                } else if let Some(err) = &qr.error {
                    v_flex()
                        .items_center()
                        .gap_2()
                        .p_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.danger)
                                .child(lang.text("qr.loadFailed").to_owned()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(err.clone()),
                        )
                        .into_any_element()
                } else {
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(lang.text("wizard.checking").to_owned())
                        .into_any_element()
                }),
        )
        .child(
            v_flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(lang.text("qr.scanPathHint").to_owned()),
                )
                .when_some(remaining_text, |col, rem| {
                    col.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(rem),
                    )
                }),
        )
        .child(
            Button::new("qr-refresh-btn")
                .icon(IconName::RefreshCw)
                .label(lang.text("common.refresh").to_owned())
                .outline()
                .small()
                .loading(qr.loading)
                .on_click({
                    let store_ref = store.clone();
                    let reg = qr.region.clone();
                    move |_, _, cx| {
                        store_ref.update(cx, |s, cx| s.open_qr_login(reg.clone(), cx));
                    }
                }),
        )
        .into_any_element()
}

pub struct WizardClosed;

/// 4-step first-run setup wizard (Basics/Adapters -> QR Sign-In -> System Check -> Finish).
pub struct SetupWizard {
    store: Entity<AppStore>,
    device_name: Entity<InputState>,
    step: usize,
}

impl gpui::EventEmitter<WizardClosed> for SetupWizard {}

impl SetupWizard {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let initial_name = store.read(cx).config.device_name.clone();
        let placeholder = default_device_name();
        let device_name = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_name)
                .placeholder(placeholder)
        });
        cx.subscribe_in(
            &device_name,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    this.commit_device_name(cx);
                }
            },
        )
        .detach();
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            device_name,
            step: 0,
        }
    }

    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.step = 0;
        let current = self.store.read(cx).config.device_name.clone();
        self.device_name
            .update(cx, |s, cx| s.set_value(current, window, cx));
        self.store.update(cx, |s, cx| s.begin_env_check(cx));
        cx.notify();
    }

    fn commit_device_name(&self, cx: &mut Context<Self>) {
        let val = self.device_name.read(cx).value().to_string();
        let mut cfg = self.store.read(cx).config.clone();
        if cfg.device_name != val {
            cfg.device_name = val;
            self.store
                .read(cx)
                .send(UiCommand::SaveConfig(Box::new(cfg)));
        }
    }

    fn finish(&self, cx: &mut Context<Self>) {
        let mut cfg = self.store.read(cx).config.clone();
        cfg.device_name = self.device_name.read(cx).value().to_string();
        cfg.wizard_completed = true;
        self.store.update(cx, |s, cx| {
            s.close_qr_login(cx);
            s.send(UiCommand::SaveConfig(Box::new(cfg)));
        });
        cx.emit(WizardClosed);
    }
}

impl Render for SetupWizard {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let cfg = store.config.clone();
        let account = store.account.clone();
        let env_adapters = store
            .environment
            .as_ref()
            .map(|e| e.adapters.clone())
            .unwrap_or_default();
        let checking_env = store.checking_env;
        let qr = store.qr.clone();

        let step_labels = [
            lang.text("wizard.step1").to_owned(),
            lang.text("wizard.step2").to_owned(),
            lang.text("wizard.step3").to_owned(),
            lang.text("wizard.step4").to_owned(),
        ];

        div()
            .absolute()
            .inset_0()
            .bg(theme.background.opacity(0.9))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                v_flex()
                    .w(px(660.))
                    .max_h(px(640.))
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .shadow_lg()
                    .p_6()
                    .gap_5()
                    // Step indicator bar
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .children(step_labels.into_iter().enumerate().map(|(i, label)| {
                                let active = i == self.step;
                                let done = i < self.step;
                                h_flex()
                                    .flex_1()
                                    .gap_2()
                                    .items_center()
                                    .px_3()
                                    .py_2()
                                    .rounded_lg()
                                    .border_1()
                                    .border_color(if active { theme.primary } else { theme.border })
                                    .bg(if active {
                                        theme.primary.opacity(0.08)
                                    } else {
                                        theme.muted.opacity(0.2)
                                    })
                                    .child(
                                        div()
                                            .w(px(20.))
                                            .h(px(20.))
                                            .rounded_full()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_xs()
                                            .font_semibold()
                                            .bg(if active || done {
                                                theme.primary
                                            } else {
                                                theme.muted
                                            })
                                            .text_color(if active || done {
                                                theme.primary_foreground
                                            } else {
                                                theme.muted_foreground
                                            })
                                            .child(format!("{}", i + 1)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_medium()
                                            .text_color(if active {
                                                theme.foreground
                                            } else {
                                                theme.muted_foreground
                                            })
                                            .child(label),
                                    )
                            })),
                    )
                    // Step Content
                    .child(v_flex().flex_1().overflow_y_scrollbar().gap_4().child(
                        match self.step {
                            0 => self.render_step_adapters(lang, &cfg, &env_adapters, cx),
                            1 => self.render_step_account(lang, account.as_ref(), &qr, cx),
                            2 => self.render_step_env(lang, checking_env, cx),
                            _ => self.render_step_finish(lang, &cfg, account.as_ref(), cx),
                        },
                    ))
                    // Footer navigation buttons
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                Button::new("wiz-skip")
                                    .label(lang.text("wizard.skip").to_owned())
                                    .ghost()
                                    .on_click(cx.listener(|this, _, _, cx| this.finish(cx))),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .when(self.step > 0, |row| {
                                        row.child(
                                            Button::new("wiz-prev")
                                                .label(lang.text("wizard.prev").to_owned())
                                                .outline()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.step = this.step.saturating_sub(1);
                                                    cx.notify();
                                                })),
                                        )
                                    })
                                    .child(if self.step < 3 {
                                        Button::new("wiz-next")
                                            .label(lang.text("wizard.next").to_owned())
                                            .primary()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.step == 0 {
                                                    this.commit_device_name(cx);
                                                }
                                                this.step += 1;
                                                if this.step == 1
                                                    && this.store.read(cx).account.is_none()
                                                {
                                                    let reg = this.store.read(cx).qr.region.clone();
                                                    this.store.update(cx, |s, cx| {
                                                        s.open_qr_login(reg, cx)
                                                    });
                                                } else if this.step == 2 {
                                                    this.store.update(cx, |s, cx| {
                                                        s.close_qr_login(cx);
                                                        s.begin_env_check(cx);
                                                    });
                                                }
                                                cx.notify();
                                            }))
                                    } else {
                                        Button::new("wiz-finish")
                                            .label(lang.text("wizard.finish").to_owned())
                                            .primary()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.finish(cx);
                                            }))
                                    }),
                            ),
                    ),
            )
    }
}

impl SetupWizard {
    fn render_step_adapters(
        &self,
        lang: Language,
        cfg: &crate::config::Config,
        adapters: &[hyperclix_core::net::Adapter],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let wifi_adapters: Vec<_> = adapters.iter().filter(|a| a.wireless).collect();

        v_flex()
            .gap_4()
            // Language quick pick
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .child(lang.text("settings.language").to_owned()),
                    )
                    .child(
                        h_flex().gap_2().children(
                            [
                                (
                                    Language::System,
                                    lang.text("settings.languageAuto").to_owned(),
                                ),
                                (Language::Chinese, "简体中文".to_owned()),
                                (Language::English, "English".to_owned()),
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(i, (val, label))| {
                                let active = cfg.language == val;
                                Button::new(SharedString::from(format!("wiz-lang-{i}")))
                                    .label(label)
                                    .small()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.outline())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = this.store.read(cx).config.clone();
                                        next.language = val;
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::SaveConfig(Box::new(next)));
                                    }))
                            }),
                        ),
                    ),
            )
            // PC display name
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .child(lang.text("settings.deviceName").to_owned()),
                    )
                    .child(
                        div()
                            .w(px(320.))
                            .child(Input::new(&self.device_name).small()),
                    ),
            )
            // Explicit LAN adapter selector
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
                            .child(lang.text("wizard.noLanDetected").to_owned())
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child({
                                let active = cfg.lan_adapter_id.is_none();
                                Button::new("wiz-lan-off")
                                    .label(lang.text("dashboard.disabled").to_owned())
                                    .small()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.outline())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let mut next = this.store.read(cx).config.clone();
                                        next.lan_adapter_id = None;
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::SaveConfig(Box::new(next)));
                                    }))
                            })
                            .children(adapters.iter().enumerate().map(|(i, a)| {
                                let active = cfg.lan_adapter_id.as_deref() == Some(a.id.as_str());
                                let id = a.id.clone();
                                Button::new(SharedString::from(format!("wiz-lan-{i}")))
                                    .icon(if a.wireless {
                                        IconName::Wifi
                                    } else {
                                        IconName::Globe
                                    })
                                    .label(a.name.clone())
                                    .small()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.outline())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = this.store.read(cx).config.clone();
                                        next.lan_adapter_id = Some(id.clone());
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::SaveConfig(Box::new(next)));
                                    }))
                            }))
                            .into_any_element()
                    }),
            )
            // Explicit Wi-Fi Direct adapter selector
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
                            .child(lang.text("wizard.noWifiDetected").to_owned())
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child({
                                let active = cfg.wifi_adapter_id.is_none();
                                Button::new("wiz-wifi-off")
                                    .label(lang.text("dashboard.disabled").to_owned())
                                    .small()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.outline())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let mut next = this.store.read(cx).config.clone();
                                        next.wifi_adapter_id = None;
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::SaveConfig(Box::new(next)));
                                    }))
                            })
                            .children(wifi_adapters.iter().enumerate().map(|(i, a)| {
                                let active = cfg.wifi_adapter_id.as_deref() == Some(a.id.as_str());
                                let id = a.id.clone();
                                Button::new(SharedString::from(format!("wiz-wifi-{i}")))
                                    .icon(IconName::Wifi)
                                    .label(a.name.clone())
                                    .small()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.outline())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = this.store.read(cx).config.clone();
                                        next.wifi_adapter_id = Some(id.clone());
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::SaveConfig(Box::new(next)));
                                    }))
                            }))
                            .into_any_element()
                    }),
            )
            .into_any_element()
    }

    fn render_step_account(
        &self,
        lang: Language,
        account: Option<&hyperclix_core::AccountSummary>,
        qr: &crate::ui::store::QrState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        if let Some(acc) = account {
            v_flex()
                .items_center()
                .justify_center()
                .gap_3()
                .py_8()
                .child(
                    Icon::new(IconName::CircleCheck)
                        .size_10()
                        .text_color(theme.success),
                )
                .child(
                    div()
                        .text_base()
                        .font_semibold()
                        .child(lang.format("wizard.accountLoaded", &[("name", &acc.user_id)])),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("Region: {}", acc.region.to_uppercase())),
                )
                .into_any_element()
        } else {
            render_qr_body(&self.store, lang, qr, cx)
        }
    }

    fn render_step_env(
        &self,
        lang: Language,
        checking: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let env = store.environment.as_ref();

        let row = |label: String, ok: bool, detail: String| {
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .bg(theme.muted.opacity(0.2))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Icon::new(if ok {
                                IconName::CircleCheck
                            } else {
                                IconName::TriangleAlert
                            })
                            .size_4()
                            .text_color(if ok {
                                theme.success
                            } else {
                                theme.warning
                            }),
                        )
                        .child(div().text_sm().font_medium().child(label)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(detail),
                )
        };

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(lang.text("wizard.envTitle").to_owned()),
                    )
                    .child(
                        Button::new("wiz-env-recheck")
                            .icon(IconName::RefreshCw)
                            .label(lang.text("wizard.recheck").to_owned())
                            .outline()
                            .small()
                            .loading(checking)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |s, cx| s.begin_env_check(cx));
                            })),
                    ),
            )
            .child(if let Some(e) = env {
                let wifi_detail = match &e.wifi {
                    Some(Ok(info)) => info.detail.clone(),
                    Some(Err(err)) => err.to_string(),
                    None => lang.text("dashboard.disabled").to_owned(),
                };
                let wifi_ok = matches!(&e.wifi, Some(Ok(info)) if info.supports_concurrent_p2p);
                let clip_detail = if e.system_clipboard {
                    lang.format(
                        "wizard.envClipboardAvailable",
                        &[("backend", CLIPBOARD_BACKEND_NAME)],
                    )
                } else {
                    lang.format(
                        "wizard.envClipboardUnavailable",
                        &[("backend", CLIPBOARD_BACKEND_NAME)],
                    )
                };
                let hw_detail = e.hw_decode.clone().unwrap_or_else(|| {
                    lang.format(
                        "wizard.envHwDecodeFallback",
                        &[("backend", HW_DECODE_BACKEND_NAME)],
                    )
                });

                v_flex()
                    .gap_2()
                    .child(row(
                        lang.text("wizard.envSession").to_owned(),
                        e.tray || e.notifications,
                        lang.text("wizard.envSessionOnline").to_owned(),
                    ))
                    .child(row(
                        lang.text("wizard.envBluetooth").to_owned(),
                        e.bluetooth,
                        if e.bluetooth {
                            lang.text("wizard.envBluetoothOnline").to_owned()
                        } else {
                            lang.text("dashboard.disabled").to_owned()
                        },
                    ))
                    .child(row(
                        lang.text("wizard.envWifiP2p").to_owned(),
                        wifi_ok,
                        wifi_detail,
                    ))
                    .child(row(
                        lang.text("wizard.envClipboard").to_owned(),
                        e.system_clipboard,
                        clip_detail,
                    ))
                    .child(row(
                        lang.text("wizard.envHwDecode").to_owned(),
                        e.hw_decode.is_some(),
                        hw_detail,
                    ))
                    .into_any_element()
            } else {
                div()
                    .py_6()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(lang.text("wizard.checking").to_owned())
                    .into_any_element()
            })
            .into_any_element()
    }

    fn render_step_finish(
        &self,
        lang: Language,
        cfg: &crate::config::Config,
        account: Option<&hyperclix_core::AccountSummary>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lan_label = cfg
            .lan_adapter_id
            .as_deref()
            .map(|id| store.adapter_label(id).to_owned());
        let wifi_label = cfg
            .wifi_adapter_id
            .as_deref()
            .map(|id| store.adapter_label(id).to_owned());
        v_flex()
            .items_center()
            .justify_center()
            .gap_3()
            .py_8()
            .child(
                Icon::new(IconName::Sparkles)
                    .size_10()
                    .text_color(theme.primary),
            )
            .child(
                div()
                    .text_lg()
                    .font_semibold()
                    .child(lang.text("wizard.finish").to_owned()),
            )
            .child(
                v_flex()
                    .gap_1()
                    .items_center()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{}: {}",
                        lang.text("settings.deviceName"),
                        if !cfg.device_name.trim().is_empty() {
                            cfg.device_name.trim().to_owned()
                        } else {
                            default_device_name()
                        }
                    ))
                    .child(format!(
                        "{}: {}",
                        lang.text("settings.lanNic"),
                        lan_label
                            .as_deref()
                            .unwrap_or(lang.text("dashboard.disabled"))
                    ))
                    .child(format!(
                        "{}: {}",
                        lang.text("settings.wifiNic"),
                        wifi_label
                            .as_deref()
                            .unwrap_or(lang.text("dashboard.disabled"))
                    ))
                    .child(match account {
                        Some(a) => lang.format("wizard.accountLoaded", &[("name", &a.user_id)]),
                        None => lang.text("dashboard.noAccount").to_owned(),
                    }),
            )
            .into_any_element()
    }
}

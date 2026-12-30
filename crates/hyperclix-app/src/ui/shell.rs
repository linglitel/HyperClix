//! Main GPUI window shell: integrated TitleBar, left sidebar, page router, and modal gates.
use crate::{
    config::ThemePreference,
    ui::{
        canvas::DeviceCanvas,
        onboarding::{EulaModal, QrLoginModal, SetupWizard, WizardClosed},
        settings::SettingsPage,
        store::{AppStore, CallCmd, ToastKind, UiCommand},
        system::{AboutPage, LogsPage},
        util::link_badge,
        workspace::{AppsPage, CameraPage, ClipboardPage, FilesPage},
    },
};
use gpui::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Window, div, img, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, Theme, ThemeMode, TitleBar,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    notification::Notification,
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit_assets::IconName;
use hyperclix_core::CallPhase;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavPage {
    Dashboard,
    Apps,
    Files,
    Clipboard,
    Camera,
    Settings,
    Logs,
    About,
}

pub struct MainShell {
    store: Entity<AppStore>,
    page: NavPage,
    applied_theme: Option<ThemePreference>,
    force_wizard: bool,
    canvas: Entity<DeviceCanvas>,
    apps: Entity<AppsPage>,
    files: Entity<FilesPage>,
    clipboard: Entity<ClipboardPage>,
    camera: Entity<CameraPage>,
    settings: Entity<SettingsPage>,
    logs: Entity<LogsPage>,
    about: Entity<AboutPage>,
    eula: Entity<EulaModal>,
    wizard: Entity<SetupWizard>,
    qr_modal: Entity<QrLoginModal>,
}

impl MainShell {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let canvas = cx.new(|cx| DeviceCanvas::new(store.clone(), window, cx));
        let apps = cx.new(|cx| AppsPage::new(store.clone(), window, cx));
        let files = cx.new(|cx| FilesPage::new(store.clone(), cx));
        let clipboard = cx.new(|cx| ClipboardPage::new(store.clone(), window, cx));
        let camera = cx.new(|cx| CameraPage::new(store.clone(), window, cx));
        let logs = cx.new(|cx| LogsPage::new(store.clone(), window, cx));
        let about = cx.new(|cx| AboutPage::new(store.clone(), cx));
        let eula = cx.new(|cx| EulaModal::new(store.clone(), cx));
        let wizard = cx.new(|cx| SetupWizard::new(store.clone(), window, cx));
        cx.subscribe(&wizard, |this, _, _: &WizardClosed, cx| {
            this.force_wizard = false;
            cx.notify();
        })
        .detach();
        let qr_modal = cx.new(|cx| QrLoginModal::new(store.clone(), cx));

        let weak_self = cx.entity().downgrade();
        let settings = cx.new(|cx| {
            SettingsPage::new(
                store.clone(),
                move |window, cx| {
                    let _ = weak_self.update(cx, |this, cx| {
                        this.force_wizard = true;
                        this.wizard.update(cx, |w, cx| w.reset(window, cx));
                        cx.notify();
                    });
                },
                window,
                cx,
            )
        });

        cx.observe_in(&store, window, |this, store, window, cx| {
            this.sync_theme_and_toasts(&store, window, cx);
            cx.notify();
        })
        .detach();

        let mut shell = Self {
            store: store.clone(),
            page: NavPage::Dashboard,
            applied_theme: None,
            force_wizard: false,
            canvas,
            apps,
            files,
            clipboard,
            camera,
            settings,
            logs,
            about,
            eula,
            wizard,
            qr_modal,
        };
        shell.sync_theme_and_toasts(&store, window, cx);
        shell
    }

    fn sync_theme_and_toasts(
        &mut self,
        store: &Entity<AppStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pref = store.read(cx).config.theme;
        if self.applied_theme != Some(pref) {
            self.applied_theme = Some(pref);
            apply_theme(pref, Some(window), cx);
        }
        let toasts = store.update(cx, |s, _| s.drain_toasts());
        for (kind, msg) in toasts {
            let note = match kind {
                ToastKind::Info => Notification::info(msg),
                ToastKind::Success => Notification::success(msg),
                ToastKind::Warning => Notification::warning(msg),
                ToastKind::Error => Notification::error(msg),
            };
            window.push_notification(note, cx);
        }
    }

    fn select_page(&mut self, page: NavPage, cx: &mut Context<Self>) {
        self.page = page;
        if page == NavPage::Apps
            && let Some(s) = self.store.read(cx).selected_session()
            && s.apps.is_empty()
            && s.is_ip_link()
        {
            let sid = s.summary.session_id.clone();
            self.store.update(cx, |st, cx| st.fetch_apps(sid, cx));
        }
        cx.notify();
    }

    fn render_nav_item(
        &self,
        page: NavPage,
        icon: IconName,
        label: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let active = self.page == page;
        h_flex()
            .id(SharedString::from(format!("nav-{page:?}")))
            .w_full()
            .px_2p5()
            .py_2()
            .gap_2p5()
            .items_center()
            .rounded_lg()
            .cursor_pointer()
            .bg(if active {
                theme.sidebar_accent
            } else {
                gpui::transparent_black()
            })
            .text_color(if active {
                theme.sidebar_accent_foreground
            } else {
                theme.sidebar_foreground
            })
            .hover(|s| {
                if active {
                    s
                } else {
                    s.bg(theme.sidebar_accent.opacity(0.6))
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| this.select_page(page, cx)))
            .child(Icon::new(icon).size_4())
            .child(
                div()
                    .text_sm()
                    .when(active, |d| d.font_medium())
                    .child(label),
            )
            .into_any_element()
    }

    fn render_call_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let (sid, device_name, call) = store.sessions.iter().find_map(|s| {
            s.call
                .clone()
                .map(|c| (s.summary.session_id.clone(), s.name(), c))
        })?;

        let caller = call
            .contact_name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&call.number)
            .to_owned();
        let phase_text = match call.phase {
            CallPhase::Ringing => lang.text("calling.incoming"),
            CallPhase::Active => lang.text("calling.active"),
            CallPhase::Holding => lang.text("calling.holding"),
        };

        let sid_ans = sid.clone();
        let sid_rej = sid.clone();
        let sid_hang = sid.clone();
        let sid_mute = sid;
        let muted = call.mic_muted;

        Some(
            h_flex()
                .w_full()
                .px_4()
                .py_2()
                .gap_3()
                .items_center()
                .justify_between()
                .bg(theme.primary.opacity(0.12))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Icon::new(IconName::PhoneIncoming)
                                .size_4()
                                .text_color(theme.primary),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .child(format!("{phase_text} · {caller}")),
                        )
                        .child(
                            div().text_xs().text_color(theme.muted_foreground).child(
                                lang.format("calling.fromDevice", &[("device", &device_name)]),
                            ),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .when(call.phase == CallPhase::Ringing, |row| {
                            row.child(
                                Button::new("banner-call-answer")
                                    .icon(IconName::PhoneCall)
                                    .label(lang.text("calling.answer").to_owned())
                                    .success()
                                    .xsmall()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.read(cx).send(UiCommand::CallAction {
                                            session_id: sid_ans.clone(),
                                            action: CallCmd::Answer,
                                        });
                                    })),
                            )
                            .child(
                                Button::new("banner-call-reject")
                                    .icon(IconName::PhoneOff)
                                    .label(lang.text("calling.reject").to_owned())
                                    .danger()
                                    .xsmall()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.read(cx).send(UiCommand::CallAction {
                                            session_id: sid_rej.clone(),
                                            action: CallCmd::Reject,
                                        });
                                    })),
                            )
                        })
                        .when(call.phase != CallPhase::Ringing, |row| {
                            row.child(
                                Button::new("banner-call-mute")
                                    .icon(if muted {
                                        IconName::MicOff
                                    } else {
                                        IconName::Mic
                                    })
                                    .label(if muted {
                                        lang.text("calling.unmuteMic").to_owned()
                                    } else {
                                        lang.text("calling.muteMic").to_owned()
                                    })
                                    .outline()
                                    .xsmall()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.read(cx).send(UiCommand::CallAction {
                                            session_id: sid_mute.clone(),
                                            action: CallCmd::SetMicMuted(!muted),
                                        });
                                    })),
                            )
                            .child(
                                Button::new("banner-call-hangup")
                                    .icon(IconName::PhoneOff)
                                    .label(lang.text("calling.hangup").to_owned())
                                    .danger()
                                    .xsmall()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.read(cx).send(UiCommand::CallAction {
                                            session_id: sid_hang.clone(),
                                            action: CallCmd::Hangup,
                                        });
                                    })),
                            )
                        }),
                )
                .into_any_element(),
        )
    }
}

pub fn apply_theme(pref: ThemePreference, window: Option<&mut Window>, cx: &mut gpui::App) {
    match pref {
        ThemePreference::System => Theme::sync_system_appearance(window, cx),
        ThemePreference::Light => Theme::change(ThemeMode::Light, window, cx),
        ThemePreference::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
}

impl Render for MainShell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors;
        let store = self.store.read(cx);
        let lang = store.lang();
        let cfg = store.config.clone();
        let account = store.account.clone();
        let account_avatar = store.account_avatar.clone();
        let sessions = store.sessions.clone();
        let selected_id = store
            .selected_session()
            .map(|s| s.summary.session_id.clone());
        let qr_open = store.qr.open;

        let show_eula = !cfg.eula_accepted;
        let show_wizard = cfg.eula_accepted && (!cfg.wizard_completed || self.force_wizard);

        let status_pill = if sessions.is_empty() {
            lang.text("tray.notConnected").to_owned()
        } else if sessions.len() == 1 {
            sessions[0].name()
        } else {
            lang.format(
                "tray.connectedCount",
                &[("count", &sessions.len().to_string())],
            )
        };

        v_flex()
            .relative()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            // Integrated CSD TitleBar
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .pr_3()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(svg().path("app/icon.svg").size_4())
                                .child(div().text_sm().font_semibold().child("HyperClix")),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .px_2()
                                .py(px(2.))
                                .rounded_full()
                                .bg(theme.muted.opacity(0.6))
                                .child(
                                    div()
                                        .w(px(7.))
                                        .h(px(7.))
                                        .rounded_full()
                                        .bg(if sessions.is_empty() {
                                            theme.muted_foreground
                                        } else {
                                            theme.success
                                        }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(status_pill),
                                ),
                        ),
                ),
            )
            // Synced active voice call top banner
            .when_some(self.render_call_banner(cx), |col, banner| col.child(banner))
            // Main body: left sidebar + active page
            .child(
                h_flex()
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    // Left fixed sidebar
                    .child(
                        v_flex()
                            .w(px(228.))
                            .h_full()
                            .p_3()
                            .gap_3()
                            .bg(theme.sidebar)
                            .border_r_1()
                            .border_color(theme.sidebar_border)
                            // Connected device switcher
                            .when(!sessions.is_empty(), |side| {
                                side.child(
                                    v_flex().gap_1().children(sessions.iter().enumerate().map(
                                        |(i, s)| {
                                            let active = selected_id.as_deref()
                                                == Some(s.summary.session_id.as_str());
                                            let sid = s.summary.session_id.clone();
                                            let badge = link_badge(s.summary.link_kind, lang);
                                            h_flex()
                                                .id(SharedString::from(format!("side-dev-{i}")))
                                                .w_full()
                                                .px_2p5()
                                                .py_1p5()
                                                .gap_2()
                                                .items_center()
                                                .justify_between()
                                                .rounded_lg()
                                                .border_1()
                                                .cursor_pointer()
                                                .border_color(if active {
                                                    theme.primary
                                                } else {
                                                    theme.sidebar_border
                                                })
                                                .bg(if active {
                                                    theme.primary.opacity(0.08)
                                                } else {
                                                    theme.background
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.store.update(cx, |st, cx| {
                                                        st.select_session(sid.clone(), cx)
                                                    });
                                                }))
                                                .child(
                                                    h_flex()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .overflow_hidden()
                                                        .child(
                                                            div()
                                                                .w(px(7.))
                                                                .h(px(7.))
                                                                .rounded_full()
                                                                .bg(theme.success),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_medium()
                                                                .truncate()
                                                                .child(s.name()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(badge.to_owned()),
                                                )
                                        },
                                    )),
                                )
                            })
                            // Navigation groups
                            .child(
                                v_flex()
                                    .flex_1()
                                    .overflow_y_scrollbar()
                                    .gap_4()
                                    // Device group
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .px_2p5()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(theme.muted_foreground)
                                                    .child(lang.text("nav.group.device").to_owned()),
                                            )
                                            .child(self.render_nav_item(
                                                NavPage::Dashboard,
                                                IconName::Radio,
                                                lang.text("nav.dashboard").to_owned(),
                                                cx,
                                            ))
                                            .child(self.render_nav_item(
                                                NavPage::Apps,
                                                IconName::LayoutGrid,
                                                lang.text("nav.apps").to_owned(),
                                                cx,
                                            ))
                                            .child(self.render_nav_item(
                                                NavPage::Files,
                                                IconName::Files,
                                                lang.text("nav.files").to_owned(),
                                                cx,
                                            ))
                                            .child(self.render_nav_item(
                                                NavPage::Clipboard,
                                                IconName::Clipboard,
                                                lang.text("nav.clipboard").to_owned(),
                                                cx,
                                            ))
                                            .child(self.render_nav_item(
                                                NavPage::Camera,
                                                IconName::Camera,
                                                lang.text("nav.camera").to_owned(),
                                                cx,
                                            )),
                                    )
                                    // System group
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .px_2p5()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(theme.muted_foreground)
                                                    .child(lang.text("nav.group.system").to_owned()),
                                            )
                                            .child(self.render_nav_item(
                                                NavPage::Settings,
                                                IconName::Settings,
                                                lang.text("nav.settings").to_owned(),
                                                cx,
                                            ))
                                            .child(self.render_nav_item(
                                                NavPage::Logs,
                                                IconName::ScrollText,
                                                lang.text("nav.logs").to_owned(),
                                                cx,
                                            ))
                                            .child(self.render_nav_item(
                                                NavPage::About,
                                                IconName::Info,
                                                lang.text("nav.about").to_owned(),
                                                cx,
                                            )),
                                    ),
                            )
                            // Bottom single-account area
                            .child(
                                v_flex()
                                    .p_2p5()
                                    .gap_2()
                                    .rounded_lg()
                                    .border_1()
                                    .border_color(theme.sidebar_border)
                                    .bg(theme.background)
                                    .child(if let Some(acc) = account {
                                        let display_name = acc
                                            .nickname
                                            .as_deref()
                                            .filter(|n| !n.trim().is_empty())
                                            .unwrap_or(&acc.user_id)
                                            .to_owned();
                                        let subtitle = if acc
                                            .nickname
                                            .as_deref()
                                            .is_some_and(|n| !n.trim().is_empty())
                                        {
                                            format!(
                                                "{} · {}",
                                                acc.user_id,
                                                acc.region.to_ascii_uppercase()
                                            )
                                        } else {
                                            acc.region.to_ascii_uppercase()
                                        };
                                        v_flex()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .gap_2p5()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .w(px(34.))
                                                            .h(px(34.))
                                                            .flex_shrink_0()
                                                            .rounded_full()
                                                            .overflow_hidden()
                                                            .border_1()
                                                            .border_color(theme.border)
                                                            .bg(theme.primary.opacity(0.12))
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .child(
                                                                if let Some(avatar) =
                                                                    account_avatar
                                                                {
                                                                    img(avatar)
                                                                        .size_full()
                                                                        .rounded_full()
                                                                        .object_fit(
                                                                            ObjectFit::Cover,
                                                                        )
                                                                        .into_any_element()
                                                                } else {
                                                                    Icon::new(IconName::User)
                                                                        .size_4()
                                                                        .text_color(theme.primary)
                                                                        .into_any_element()
                                                                },
                                                            ),
                                                    )
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .overflow_hidden()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_semibold()
                                                                    .truncate()
                                                                    .child(display_name),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(
                                                                        theme.muted_foreground,
                                                                    )
                                                                    .truncate()
                                                                    .child(subtitle),
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .justify_end()
                                                    .child(
                                                        Button::new("side-refresh-cert")
                                                            .icon(IconName::RefreshCw)
                                                            .tooltip(
                                                                lang.text("sidebar.refreshCert")
                                                                    .to_owned(),
                                                            )
                                                            .ghost()
                                                            .xsmall()
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.store.read(cx).send(
                                                                        UiCommand::RefreshCertificate,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("side-remove-account")
                                                            .icon(IconName::LogOut)
                                                            .tooltip(
                                                                lang.text("sidebar.removeAccount")
                                                                    .to_owned(),
                                                            )
                                                            .ghost()
                                                            .xsmall()
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.store.read(cx).send(
                                                                        UiCommand::RemoveAccount,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .into_any_element()
                                    } else {
                                        Button::new("side-qr-signin")
                                            .icon(IconName::QrCode)
                                            .label(lang.text("dashboard.qrLogin").to_owned())
                                            .primary()
                                            .small()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let reg = this.store.read(cx).qr.region.clone();
                                                this.store
                                                    .update(cx, |s, cx| s.open_qr_login(reg, cx));
                                            }))
                                            .into_any_element()
                                    }),
                            ),
                    )
                    // Main Content Viewport
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .overflow_hidden()
                            .child(match self.page {
                                NavPage::Dashboard => self.canvas.clone().into_any_element(),
                                NavPage::Apps => self.apps.clone().into_any_element(),
                                NavPage::Files => self.files.clone().into_any_element(),
                                NavPage::Clipboard => self.clipboard.clone().into_any_element(),
                                NavPage::Camera => self.camera.clone().into_any_element(),
                                NavPage::Settings => self.settings.clone().into_any_element(),
                                NavPage::Logs => self.logs.clone().into_any_element(),
                                NavPage::About => self.about.clone().into_any_element(),
                            }),
                    ),
            )
            // Modal overlays
            .when(qr_open && !show_eula && !show_wizard, |root| {
                root.child(self.qr_modal.clone())
            })
            .when(show_wizard, |root| {
                root.child(self.wizard.clone())
            })
            .when(show_eula, |root| root.child(self.eula.clone()))
    }
}

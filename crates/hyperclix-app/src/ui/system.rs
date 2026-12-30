//! System pages: live Logs viewer and About / Update Checker / Licenses / EULA.
use crate::{
    sys::window::THIRD_PARTY_PLATFORM_NOTICES,
    ui::store::{AppStore, UiCommand, UpdateStatus},
};
use gpui::{
    AppContext as _, ClipboardItem, Context, Entity, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit_assets::IconName;
use std::time::Duration;

const REPO_URL: &str = "https://github.com/ZeroFormStudio/HyperClix";
const ISSUES_URL: &str = "https://github.com/ZeroFormStudio/HyperClix/issues";
const LICENSE_URL: &str = "https://github.com/ZeroFormStudio/HyperClix/blob/main/LICENSE";
const CONTACT_EMAIL: &str = "contact@zeroform.studio";

fn third_party_notices() -> String {
    format!(
        "HyperClix v2 bundles and links the following open-source projects:\n\
         \n\
         • GPUI & gpui-platform (Apache-2.0) — Zed Industries\n\
         • GPUI Component & gpui-kit-assets (Apache-2.0) — Longbridge\n\
         • Lucide Icons (ISC)\n\
         • Tokio, Hyper, Prost, Reqwest, Rustls, RustCrypto (MIT / Apache-2.0)\n\
         • FFmpeg / ffmpeg-next (LGPL-2.1 / MIT)\n\
         • netdev, auto-launch (MIT / Apache-2.0)\n\
         {THIRD_PARTY_PLATFORM_NOTICES}\n\
         • KCP (MIT) — skywind3000\n\
         \n\
         Full license texts are distributed alongside the source repository."
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogLevelFilter {
    All,
    Error,
    Warn,
    Info,
    Debug,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogSourceFilter {
    All,
    Core,
    Ui,
}

/// Real-time tracing log viewer backed directly by `LogReader`.
pub struct LogsPage {
    store: Entity<AppStore>,
    search: Entity<InputState>,
    level_filter: LogLevelFilter,
    source_filter: LogSourceFilter,
    last_revision: u64,
}

impl LogsPage {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = store
            .read(cx)
            .lang()
            .text("logs.searchPlaceholder")
            .to_owned();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        cx.subscribe_in(&search, window, |_, _, _: &InputEvent, _, cx| cx.notify())
            .detach();
        cx.observe(&store, |_, _, cx| cx.notify()).detach();

        // Poll log revision lightly so live log lines stream into the view without extra channels.
        let reader = store.read(cx).logs.clone();
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let rev = reader.revision();
                let updated = weak.update(cx, |this, cx| {
                    if this.last_revision != rev {
                        this.last_revision = rev;
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            store,
            search,
            level_filter: LogLevelFilter::All,
            source_filter: LogSourceFilter::All,
            last_revision: 0,
        }
    }
}

impl Render for LogsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let capture_level = store.config.log_level.clone();
        let all_lines = store.logs.recent();
        let total = all_lines.len();
        let query = self.search.read(cx).value().trim().to_ascii_lowercase();

        let shown: Vec<String> = all_lines
            .into_iter()
            .filter(|line| {
                let level_ok = match self.level_filter {
                    LogLevelFilter::All => true,
                    LogLevelFilter::Error => line.contains(" ERROR "),
                    LogLevelFilter::Warn => line.contains(" WARN "),
                    LogLevelFilter::Info => line.contains(" INFO "),
                    LogLevelFilter::Debug => line.contains(" DEBUG ") || line.contains(" TRACE "),
                };
                let src_ok = match self.source_filter {
                    LogSourceFilter::All => true,
                    LogSourceFilter::Core => {
                        line.contains("hyperclix_core") || line.contains("hyperclix_proto")
                    }
                    LogSourceFilter::Ui => line.contains("hyperclix_app"),
                };
                let query_ok = query.is_empty() || line.to_ascii_lowercase().contains(&query);
                level_ok && src_ok && query_ok
            })
            .collect();
        let shown_count = shown.len();
        let copy_payload = shown.join("\n");

        v_flex()
            .size_full()
            .p_5()
            .gap_3()
            // Header + actions
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_lg()
                            .font_semibold()
                            .child(lang.text("nav.logs").to_owned()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(lang.text("logs.captureLevel").to_owned()),
                            )
                            .children(["error", "warn", "info", "debug"].into_iter().map(|lvl| {
                                let active = capture_level.eq_ignore_ascii_case(lvl);
                                Button::new(SharedString::from(format!("log-cap-{lvl}")))
                                    .label(lvl.to_ascii_uppercase())
                                    .xsmall()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.outline())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut cfg = this.store.read(cx).config.clone();
                                        cfg.log_level = lvl.to_owned();
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::SaveConfig(Box::new(cfg)));
                                    }))
                            }))
                            .child(
                                Button::new("logs-copy")
                                    .icon(IconName::Copy)
                                    .label(lang.text("common.copy").to_owned())
                                    .outline()
                                    .small()
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_payload.clone(),
                                        ));
                                    }),
                            )
                            .child(
                                Button::new("logs-clear")
                                    .icon(IconName::Trash)
                                    .label(lang.text("common.clear").to_owned())
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store.read(cx).logs.clear();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("logs-open-dir")
                                    .icon(IconName::FolderOpen)
                                    .label(lang.text("logs.openDir").to_owned())
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store.read(cx).send(UiCommand::OpenLogsDir);
                                    })),
                            ),
                    ),
            )
            // Filters bar
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        h_flex().gap_1().children(
                            [
                                (LogLevelFilter::All, lang.text("logs.levelAll")),
                                (LogLevelFilter::Error, "ERROR"),
                                (LogLevelFilter::Warn, "WARN"),
                                (LogLevelFilter::Info, "INFO"),
                                (LogLevelFilter::Debug, "DEBUG"),
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(i, (val, label))| {
                                let active = self.level_filter == val;
                                Button::new(SharedString::from(format!("log-f-lvl-{i}")))
                                    .label(label.to_owned())
                                    .xsmall()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.outline())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.level_filter = val;
                                        cx.notify();
                                    }))
                            }),
                        ),
                    )
                    .child(
                        h_flex().gap_1().children(
                            [
                                (LogSourceFilter::All, lang.text("logs.sourceAll")),
                                (LogSourceFilter::Core, lang.text("logs.sourceCore")),
                                (LogSourceFilter::Ui, lang.text("logs.sourceUi")),
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(i, (val, label))| {
                                let active = self.source_filter == val;
                                Button::new(SharedString::from(format!("log-f-src-{i}")))
                                    .label(label.to_owned())
                                    .xsmall()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.outline())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.source_filter = val;
                                        cx.notify();
                                    }))
                            }),
                        ),
                    )
                    .child(
                        div().flex_1().child(
                            Input::new(&self.search)
                                .small()
                                .prefix(Icon::new(IconName::Search).size_3p5())
                                .cleanable(true),
                        ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(lang.format(
                                "logs.countSummary",
                                &[
                                    ("shown", &shown_count.to_string()),
                                    ("total", &total.to_string()),
                                ],
                            )),
                    ),
            )
            // Monospace log console
            .child(
                v_flex()
                    .flex_1()
                    .w_full()
                    .p_3()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.25))
                    .overflow_y_scrollbar()
                    .gap_1()
                    .child(if total == 0 {
                        div()
                            .py_8()
                            .text_center()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(lang.text("logs.empty").to_owned())
                            .into_any_element()
                    } else if shown.is_empty() {
                        div()
                            .py_8()
                            .text_center()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(lang.text("logs.noMatch").to_owned())
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap(px(2.))
                            .children(shown.into_iter().map(|line| {
                                let color = if line.contains(" ERROR ") {
                                    theme.danger
                                } else if line.contains(" WARN ") {
                                    theme.warning
                                } else if line.contains(" DEBUG ") || line.contains(" TRACE ") {
                                    theme.muted_foreground
                                } else {
                                    theme.foreground
                                };
                                div()
                                    .text_xs()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(color)
                                    .child(line)
                            }))
                            .into_any_element()
                    }),
            )
    }
}

/// About page with version/update check, project links, third-party licenses, and EULA.
pub struct AboutPage {
    store: Entity<AppStore>,
    eula_expanded: bool,
    licenses_open: bool,
    email_copied: bool,
}

impl AboutPage {
    pub fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            eula_expanded: false,
            licenses_open: false,
            email_copied: false,
        }
    }
}

impl Render for AboutPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let version = env!("CARGO_PKG_VERSION");
        let update_status = store.update_status.clone();

        let card = |cx: &gpui::App| {
            v_flex()
                .w_full()
                .max_w(px(720.))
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
            // Hero header
            .child(
                h_flex()
                    .gap_4()
                    .items_center()
                    .child(
                        div()
                            .w(px(56.))
                            .h(px(56.))
                            .rounded_xl()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.background)
                            .p_2()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(svg().path("app/icon.svg").size_full()),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xl().font_bold().child(
                                lang.format("about.versionSummary", &[("version", version)]),
                            ))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(lang.text("about.tagline").to_owned()),
                            ),
                    ),
            )
            // Version & Updates card
            .child(
                card(cx).child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .child(
                            v_flex()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .child(lang.text("about.versionCard").to_owned()),
                                )
                                .child(div().text_xs().text_color(theme.muted_foreground).child(
                                    match &update_status {
                                        UpdateStatus::Idle => lang.format(
                                            "about.versionSummary",
                                            &[("version", version)],
                                        ),
                                        UpdateStatus::Checking => {
                                            lang.text("about.checkingUpdate").to_owned()
                                        }
                                        UpdateStatus::UpToDate => {
                                            lang.format("about.upToDate", &[("version", version)])
                                        }
                                        UpdateStatus::NoRelease => {
                                            lang.format(
                                                "about.noReleaseYet",
                                                &[("version", version)],
                                            )
                                        }
                                        UpdateStatus::Available { version: v, .. } => {
                                            lang.format("about.updateAvailable", &[("version", v)])
                                        }
                                        UpdateStatus::Failed(err) => {
                                            lang.format(
                                                "about.updateCheckFailed",
                                                &[("error", err)],
                                            )
                                        }
                                    },
                                )),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .when_some(
                                    match &update_status {
                                        UpdateStatus::Available { url, .. } => Some(url.clone()),
                                        _ => None,
                                    },
                                    |row, url| {
                                        row.child(
                                            Button::new("about-open-release")
                                                .icon(IconName::ExternalLink)
                                                .label(lang.text("about.openRelease").to_owned())
                                                .primary()
                                                .small()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.store
                                                        .read(cx)
                                                        .send(UiCommand::OpenUrl(url.clone()));
                                                })),
                                        )
                                    },
                                )
                                .child(
                                    Button::new("about-check-update")
                                        .icon(IconName::RefreshCw)
                                        .label(lang.text("about.checkUpdate").to_owned())
                                        .outline()
                                        .small()
                                        .loading(update_status == UpdateStatus::Checking)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.store.read(cx).send(UiCommand::CheckUpdates);
                                        })),
                                ),
                        ),
                ),
            )
            // Developer & Project card
            .child(
                card(cx)
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(lang.text("about.developerSection").to_owned()),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .child(lang.text("about.repository").to_owned()),
                            )
                            .child(
                                Button::new("about-repo")
                                    .icon(IconName::ExternalLink)
                                    .label(lang.text("about.openRepo").to_owned())
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::OpenUrl(REPO_URL.into()));
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                v_flex()
                                    .child(
                                        div()
                                            .text_sm()
                                            .child(lang.text("about.feedback").to_owned()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(lang.text("about.feedbackHint").to_owned()),
                                    ),
                            )
                            .child(
                                Button::new("about-issues")
                                    .icon(IconName::ExternalLink)
                                    .label(lang.text("common.open").to_owned())
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::OpenUrl(ISSUES_URL.into()));
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                v_flex()
                                    .child(
                                        div()
                                            .text_sm()
                                            .child(lang.text("about.contact").to_owned()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(CONTACT_EMAIL),
                                    ),
                            )
                            .child(
                                Button::new("about-copy-email")
                                    .icon(IconName::Copy)
                                    .label(if self.email_copied {
                                        lang.text("about.copied").to_owned()
                                    } else {
                                        lang.text("common.copy").to_owned()
                                    })
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            CONTACT_EMAIL.to_owned(),
                                        ));
                                        this.email_copied = true;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // License, Third-Party Notices & EULA card
            .child(
                card(cx)
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(lang.text("about.legalSection").to_owned()),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(div().text_sm().child(lang.text("about.license").to_owned()))
                            .child(
                                Button::new("about-license")
                                    .icon(IconName::ExternalLink)
                                    .label(lang.text("about.viewLicense").to_owned())
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::OpenUrl(LICENSE_URL.into()));
                                    })),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        v_flex()
                                            .child(div().text_sm().child(
                                                lang.text("about.thirdPartyLicenses").to_owned(),
                                            ))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(
                                                        lang.text("about.thirdPartyLicensesHint")
                                                            .to_owned(),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        Button::new("about-third-party")
                                            .label(if self.licenses_open {
                                                lang.text("about.collapse").to_owned()
                                            } else {
                                                lang.text("about.viewThirdParty").to_owned()
                                            })
                                            .outline()
                                            .small()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.licenses_open = !this.licenses_open;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .when(self.licenses_open, |col| {
                                col.child(
                                    div()
                                        .p_3()
                                        .rounded_lg()
                                        .bg(theme.muted.opacity(0.3))
                                        .text_xs()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme.muted_foreground)
                                        .child(third_party_notices()),
                                )
                            }),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        v_flex()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .child(lang.text("about.eulaTitle").to_owned()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(
                                                        lang.text("about.disclaimerSummary")
                                                            .to_owned(),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        Button::new("about-eula-toggle")
                                            .label(if self.eula_expanded {
                                                lang.text("about.collapse").to_owned()
                                            } else {
                                                lang.text("about.expand").to_owned()
                                            })
                                            .outline()
                                            .small()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.eula_expanded = !this.eula_expanded;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .when(self.eula_expanded, |col| {
                                col.child(
                                    v_flex()
                                        .p_3()
                                        .gap_2()
                                        .rounded_lg()
                                        .bg(theme.muted.opacity(0.25))
                                        .children(
                                            [
                                                ("eula.sec1.title", "eula.sec1.body"),
                                                ("eula.sec2.title", "eula.sec2.body"),
                                                ("eula.sec3.title", "eula.sec3.body"),
                                                ("eula.sec4.title", "eula.sec4.body"),
                                            ]
                                            .into_iter()
                                            .map(
                                                |(t, b)| {
                                                    v_flex()
                                                        .gap(px(2.))
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_semibold()
                                                                .child(lang.text(t).to_owned()),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(theme.muted_foreground)
                                                                .child(lang.text(b).to_owned()),
                                                        )
                                                },
                                            ),
                                        ),
                                )
                            }),
                    ),
            )
    }
}

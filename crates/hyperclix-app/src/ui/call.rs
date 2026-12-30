//! Compact floating cross-device voice call control window.
use crate::ui::{
    store::{AppStore, CallCmd, UiCommand},
    util::format_duration_mmss,
};
use gpui::{
    Context, Entity, IntoElement, ParentElement as _, Render, Styled as _, Window, div,
    prelude::FluentBuilder as _,
};
use gpui_component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit_assets::IconName;
use hyperclix_core::CallPhase;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct CallWindow {
    store: Entity<AppStore>,
    session_id: String,
    device_name: String,
}

impl CallWindow {
    pub fn new(
        store: Entity<AppStore>,
        session_id: String,
        device_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        // Tick once per second while active so the call elapsed timer stays current.
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if weak.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            store,
            session_id,
            device_name,
        }
    }

    fn dispatch(&self, action: CallCmd, cx: &mut Context<Self>) {
        self.store.read(cx).send(UiCommand::CallAction {
            session_id: self.session_id.clone(),
            action,
        });
    }
}

impl Render for CallWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let call = store
            .sessions
            .iter()
            .find(|s| s.summary.session_id == self.session_id)
            .and_then(|s| s.call.clone());

        let Some(call) = call else {
            return v_flex()
                .size_full()
                .bg(theme.background)
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(lang.text("calling.disabled").to_owned()),
                );
        };

        let caller = call
            .contact_name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&call.number)
            .to_owned();
        let phase_label = match call.phase {
            CallPhase::Ringing => lang.text("calling.incoming").to_owned(),
            CallPhase::Active => {
                if let Some(started_ms) = call.connected_at_ms {
                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let secs = now_ms.saturating_sub(started_ms) / 1000;
                    format!(
                        "{} · {}",
                        lang.text("calling.active"),
                        format_duration_mmss(secs)
                    )
                } else {
                    lang.text("calling.active").to_owned()
                }
            }
            CallPhase::Holding => lang.text("calling.holding").to_owned(),
        };
        let mic_muted = call.mic_muted;
        let is_holding = call.phase == CallPhase::Holding;

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                TitleBar::new().child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Icon::new(IconName::PhoneCall).size_3p5())
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .child(lang.text("calling.title").to_owned()),
                        ),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .p_4()
                    .justify_between()
                    .gap_4()
                    // Caller info
                    .child(
                        v_flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_lg().font_semibold().child(caller))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                lang.format("calling.fromDevice", &[("device", &self.device_name)]),
                            ))
                            .child(
                                div()
                                    .px_2p5()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(theme.secondary)
                                    .text_xs()
                                    .font_medium()
                                    .child(phase_label),
                            ),
                    )
                    // Action buttons
                    .child(
                        h_flex()
                            .w_full()
                            .justify_center()
                            .gap_2()
                            .when(call.phase == CallPhase::Ringing, |row| {
                                row.child(
                                    Button::new("call-answer")
                                        .icon(IconName::PhoneCall)
                                        .label(lang.text("calling.answer").to_owned())
                                        .success()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dispatch(CallCmd::Answer, cx);
                                        })),
                                )
                                .child(
                                    Button::new("call-silence")
                                        .icon(IconName::BellOff)
                                        .tooltip(lang.text("calling.silence").to_owned())
                                        .outline()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dispatch(CallCmd::Silence, cx);
                                        })),
                                )
                                .child(
                                    Button::new("call-reject")
                                        .icon(IconName::PhoneOff)
                                        .label(lang.text("calling.reject").to_owned())
                                        .danger()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dispatch(CallCmd::Reject, cx);
                                        })),
                                )
                            })
                            .when(call.phase != CallPhase::Ringing, |row| {
                                row.child(
                                    Button::new("call-mute")
                                        .icon(if mic_muted {
                                            IconName::MicOff
                                        } else {
                                            IconName::Mic
                                        })
                                        .tooltip(if mic_muted {
                                            lang.text("calling.unmuteMic").to_owned()
                                        } else {
                                            lang.text("calling.muteMic").to_owned()
                                        })
                                        .outline()
                                        .small()
                                        .toggled(mic_muted)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dispatch(CallCmd::SetMicMuted(!mic_muted), cx);
                                        })),
                                )
                                .child(
                                    Button::new("call-hold")
                                        .icon(if is_holding {
                                            IconName::Play
                                        } else {
                                            IconName::Pause
                                        })
                                        .tooltip(if is_holding {
                                            lang.text("calling.unhold").to_owned()
                                        } else {
                                            lang.text("calling.hold").to_owned()
                                        })
                                        .outline()
                                        .small()
                                        .toggled(is_holding)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dispatch(CallCmd::SetHold(!is_holding), cx);
                                        })),
                                )
                                .child(
                                    Button::new("call-transfer")
                                        .icon(IconName::PhoneForwarded)
                                        .tooltip(lang.text("calling.transferToPhone").to_owned())
                                        .outline()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dispatch(CallCmd::TransferToPhone, cx);
                                        })),
                                )
                                .child(
                                    Button::new("call-hangup")
                                        .icon(IconName::PhoneOff)
                                        .label(lang.text("calling.hangup").to_owned())
                                        .danger()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dispatch(CallCmd::Hangup, cx);
                                        })),
                                )
                            }),
                    ),
            )
    }
}

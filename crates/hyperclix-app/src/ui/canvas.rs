//! Spatial "cloth & device orbs" main overview canvas.
use crate::{
    config::SavedDevice,
    state::Peer,
    ui::{
        store::{AppStore, SessionView, UiCommand},
        util::{
            DEVICE_TYPE_PHONE, default_device_name, device_icon, format_bytes, link_label,
            prompt_and_send_files, session_state_label,
        },
    },
};
use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, ExternalPaths,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, canvas, div, fill,
    prelude::FluentBuilder as _, px, size,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName;
use hyperclix_core::{BleDevice, LanEndpoint, RelayContent, TransferDirection, TransferEvent};
use std::net::Ipv4Addr;

#[derive(Clone, Debug)]
struct NearbyOrb {
    saved: Option<SavedDevice>,
    lan: Option<LanEndpoint>,
    ble: Option<BleDevice>,
}

impl NearbyOrb {
    fn is_online(&self) -> bool {
        self.lan.is_some() || self.ble.is_some()
    }

    fn display_name(&self) -> String {
        if let Some(ep) = &self.lan
            && !ep.name.trim().is_empty()
        {
            return ep.name.clone();
        }
        if let Some(saved) = &self.saved
            && !saved.name.trim().is_empty()
        {
            return saved.name.clone();
        }
        if let Some(ble) = &self.ble {
            return ble.name.clone();
        }
        self.lan
            .as_ref()
            .map(|ep| format!("{}:{}", ep.ip, ep.port))
            .unwrap_or_default()
    }

    fn device_type(&self) -> u32 {
        self.lan
            .as_ref()
            .map(|e| e.device_type)
            .or_else(|| self.ble.as_ref().map(|b| u32::from(b.device_type)))
            .or_else(|| self.saved.as_ref().map(|s| s.device_type))
            .unwrap_or(1)
    }

    fn ble_address(&self) -> Option<String> {
        self.ble
            .as_ref()
            .map(|b| b.address.clone())
            .or_else(|| self.saved.as_ref().and_then(|s| s.ble_address.clone()))
    }
}

/// Match a possibly BLE-truncated advertisement name against a full device name.
/// Exact case-insensitive equality always matches; prefix matching is restricted to
/// names long enough to have hit the BLE advertisement length limit (>= 12 bytes) so
/// short names like "Xiaomi 14" never falsely collide with "Xiaomi 14 Pro".
fn ble_name_matches_full(ble_name: &str, full_name: &str) -> bool {
    let a = ble_name.trim();
    let b = full_name.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let a_lower = a.to_ascii_lowercase();
    let b_lower = b.to_ascii_lowercase();
    a.len() >= 12 && b_lower.len() > a_lower.len() && b_lower.starts_with(&a_lower)
}

fn session_matches_saved(session: &SessionView, saved: &SavedDevice) -> bool {
    if !session.summary.device_id.is_empty() && session.summary.device_id == saved.id {
        return true;
    }
    if let (Some(a), Some(b)) = (&session.summary.ble_address, &saved.ble_address)
        && a.eq_ignore_ascii_case(b)
    {
        return true;
    }
    false
}

fn session_matches_lan(session: &SessionView, ep: &LanEndpoint) -> bool {
    if session.summary.peer_ip == Some(ep.ip) {
        return true;
    }
    let s_name = session.name();
    !ep.name.trim().is_empty()
        && ep.name.trim().eq_ignore_ascii_case(s_name.trim())
        && (session.summary.device_type == 0 || session.summary.device_type == ep.device_type)
}

fn session_matches_ble(session: &SessionView, dev: &BleDevice) -> bool {
    if session
        .summary
        .ble_address
        .as_deref()
        .is_some_and(|a| a.eq_ignore_ascii_case(&dev.address))
    {
        return true;
    }
    dev.same_account == Some(true)
        && (session.summary.device_type == 0
            || session.summary.device_type == u32::from(dev.device_type))
        && ble_name_matches_full(&dev.name, &session.name())
}

fn lan_matches_ble(ep: &LanEndpoint, dev: &BleDevice) -> bool {
    if ep.advertising_id.is_some() && ep.advertising_id == dev.advertising_id {
        return true;
    }
    dev.same_account == Some(true)
        && ep.same_account != Some(false)
        && ep.device_type == u32::from(dev.device_type)
        && ble_name_matches_full(&dev.name, &ep.name)
}

fn orb_matches_saved(orb: &NearbyOrb, saved: &SavedDevice) -> bool {
    if let (Some(ble), Some(saved_addr)) = (&orb.ble, &saved.ble_address)
        && ble.address.eq_ignore_ascii_case(saved_addr)
    {
        return true;
    }
    if let Some(ep) = &orb.lan
        && !ep.name.trim().is_empty()
        && ep.name.trim().eq_ignore_ascii_case(saved.name.trim())
        && ep.device_type == saved.device_type
    {
        return true;
    }
    if let Some(ble) = &orb.ble
        && ble.same_account == Some(true)
        && u32::from(ble.device_type) == saved.device_type
        && ble_name_matches_full(&ble.name, &saved.name)
    {
        return true;
    }
    false
}

/// Merge connected sessions, saved devices, LAN endpoints, and BLE discoveries into
/// one deduplicated list of unconnected device orbs (connected devices are rendered separately).
fn merge_nearby_orbs(
    sessions: &[SessionView],
    saved_devices: &[SavedDevice],
    lan_devices: &[LanEndpoint],
    ble_devices: &[BleDevice],
) -> Vec<NearbyOrb> {
    let mut orbs: Vec<NearbyOrb> = Vec::new();

    for ep in lan_devices {
        if sessions.iter().any(|s| session_matches_lan(s, ep)) {
            continue;
        }
        if orbs.iter().any(|o| {
            o.lan
                .as_ref()
                .is_some_and(|e| e.ip == ep.ip && e.port == ep.port)
        }) {
            continue;
        }
        orbs.push(NearbyOrb {
            saved: None,
            lan: Some(ep.clone()),
            ble: None,
        });
    }

    for dev in ble_devices {
        if sessions.iter().any(|s| session_matches_ble(s, dev)) {
            continue;
        }
        if let Some(orb) = orbs
            .iter_mut()
            .find(|o| o.ble.is_none() && o.lan.as_ref().is_some_and(|ep| lan_matches_ble(ep, dev)))
        {
            orb.ble = Some(dev.clone());
        } else {
            orbs.push(NearbyOrb {
                saved: None,
                lan: None,
                ble: Some(dev.clone()),
            });
        }
    }

    for saved in saved_devices {
        if sessions.iter().any(|s| session_matches_saved(s, saved)) {
            continue;
        }
        if let Some(orb) = orbs
            .iter_mut()
            .find(|o| o.saved.is_none() && orb_matches_saved(o, saved))
        {
            orb.saved = Some(saved.clone());
        } else {
            orbs.push(NearbyOrb {
                saved: Some(saved.clone()),
                lan: None,
                ble: None,
            });
        }
    }

    orbs.sort_by_key(|o| !o.is_online());
    orbs
}

#[derive(Clone, Debug)]
enum DeviceStatusTarget {
    Connected(String),
    Nearby(Box<NearbyOrb>),
}

pub struct DeviceCanvas {
    store: Entity<AppStore>,
    show_network: bool,
    manual_host: Entity<InputState>,
    status_modal: Option<DeviceStatusTarget>,
}

impl DeviceCanvas {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let manual_host =
            cx.new(|cx| InputState::new(window, cx).placeholder("192.168.1.100:50000"));
        cx.subscribe_in(
            &manual_host,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let raw = state.read(cx).value().to_string();
                    this.connect_manual_host(&raw, cx);
                }
            },
        )
        .detach();
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            show_network: false,
            manual_host,
            status_modal: None,
        }
    }

    fn connect_manual_host(&self, raw: &str, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        let Some((ip_str, port_str)) = trimmed.rsplit_once(':') else {
            return;
        };
        let (Ok(ip), Ok(port)) = (ip_str.parse::<Ipv4Addr>(), port_str.parse::<u16>()) else {
            return;
        };
        let ep = LanEndpoint::manual(ip, port);
        let name = format!("{ip}:{port}");
        self.store.read(cx).send(UiCommand::Connect {
            peer: Peer::Lan(ep),
            ble_address: None,
            device_type: DEVICE_TYPE_PHONE,
            name,
        });
    }

    fn render_cloth_backdrop(&self, cx: &App) -> AnyElement {
        let dot_color = cx.theme().foreground.opacity(0.09);
        let ring_color = cx.theme().border.opacity(0.55);
        canvas(
            |_, _, _| {},
            move |bounds: Bounds<Pixels>, _, window, _| {
                let step = 26.0_f32;
                let w = f32::from(bounds.size.width);
                let h = f32::from(bounds.size.height);
                let x0 = f32::from(bounds.origin.x);
                let y0 = f32::from(bounds.origin.y);

                let mut y = 14.0_f32;
                while y < h {
                    let mut x = 14.0_f32;
                    while x < w {
                        window.paint_quad(fill(
                            Bounds::new(Point::new(px(x0 + x), px(y0 + y)), size(px(2.), px(2.))),
                            dot_color,
                        ));
                        x += step;
                    }
                    y += step;
                }

                // Subtle concentric orbital guide rings centered on the spatial cloth.
                let cx_pt = x0 + w * 0.5;
                let cy_pt = y0 + (h * 0.36).max(120.0);
                for radius in [96.0_f32, 178.0_f32, 260.0_f32] {
                    let mut pb = gpui::PathBuilder::stroke(px(1.0));
                    let segments = 64usize;
                    for i in 0..=segments {
                        let angle = (i as f32 / segments as f32) * std::f32::consts::TAU;
                        let pt = Point::new(
                            px(cx_pt + radius * angle.cos()),
                            px(cy_pt + radius * angle.sin()),
                        );
                        if i == 0 {
                            pb.move_to(pt);
                        } else {
                            pb.line_to(pt);
                        }
                    }
                    if let Ok(path) = pb.build() {
                        window.paint_path(path, ring_color);
                    }
                }
            },
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    fn render_device_icon(&self, device_type: u32, cx: &App) -> AnyElement {
        let color = if cx.theme().is_dark() {
            cx.theme().foreground
        } else {
            gpui::black()
        };
        Icon::new(device_icon(device_type))
            .size(px(44.))
            .text_color(color)
            .into_any_element()
    }

    fn render_connected_orb(
        &self,
        session: &SessionView,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let store_ref = self.store.read(cx);
        let lang = store_ref.lang();
        let has_wifi = store_ref.config.wifi_adapter_id.is_some();
        let sid = session.summary.session_id.clone();
        let sid_drop = sid.clone();
        let name = session.name();
        let menu_link_label = link_label(session.summary.link_kind, lang).to_owned();
        let is_upgrading = session.is_upgrading();
        let ip_link = session.connected && session.is_ip_link();

        // Context menu state snapshot
        let menu_store = self.store.clone();
        let menu_canvas = cx.entity().downgrade();
        let menu_sid = sid.clone();
        let menu_name = name.clone();
        let menu_state_text =
            session_state_label(session.summary.state, session.connected, lang).to_owned();
        let menu_peer = match (session.summary.peer_ip, session.summary.peer_port) {
            (Some(ip), Some(port)) if port > 0 => Some(format!("{ip}:{port}")),
            (Some(ip), _) => Some(ip.to_string()),
            (None, _) => session.summary.ble_address.clone(),
        };
        let menu_local_ip = session.summary.local_ip.map(|ip| ip.to_string());
        let menu_can_upgrade = session.can_upgrade_p2p();
        let menu_upgrade_disabled = session.upgrade_p2p_disabled(has_wifi);
        let menu_clip_on = session.clipboard_enabled;
        let menu_relay_on = session.relay_enabled;
        let menu_call_on = session.calling_enabled;

        let orb_group = SharedString::from(format!("orb-conn-grp-{sid}"));
        v_flex()
            .items_center()
            .gap_2()
            .w(px(142.))
            .child(
                div()
                    .id(SharedString::from(format!("orb-conn-{sid}")))
                    .group(orb_group.clone())
                    .relative()
                    .w(px(114.))
                    .h(px(114.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.store
                            .update(cx, |s, cx| s.select_session(sid.clone(), cx));
                    }))
                    .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                        let files: Vec<_> = paths.0.iter().cloned().collect();
                        if !files.is_empty() {
                            this.store.read(cx).send(UiCommand::SendFiles {
                                session_id: sid_drop.clone(),
                                paths: files,
                            });
                        }
                    }))
                    // Orb circle painted first so the online indicator dot stays above its border
                    .child(
                        div()
                            .size_full()
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(if selected {
                                theme.primary.opacity(0.10)
                            } else {
                                theme.background
                            })
                            .border_2()
                            .border_color(if selected {
                                theme.primary
                            } else {
                                theme.primary.opacity(0.5)
                            })
                            .shadow_md()
                            .group_hover(orb_group, |s| s.border_color(theme.primary))
                            .drag_over::<ExternalPaths>(|s, _, _, cx| {
                                s.border_color(cx.theme().primary)
                                    .bg(cx.theme().drop_target)
                            })
                            .child(self.render_device_icon(session.summary.device_type, cx)),
                    )
                    // Online indicator dot
                    .child(
                        div()
                            .absolute()
                            .top(px(10.))
                            .right(px(10.))
                            .w(px(12.))
                            .h(px(12.))
                            .rounded_full()
                            .border_2()
                            .border_color(theme.background)
                            .bg(if !session.connected || is_upgrading {
                                theme.warning
                            } else {
                                theme.success
                            }),
                    )
                    .context_menu(move |menu, _, _| {
                        let link_info = match &menu_peer {
                            Some(peer) => format!(
                                "{}: {menu_link_label} · {peer}",
                                lang.text("dashboard.linkType")
                            ),
                            None => {
                                format!("{}: {menu_link_label}", lang.text("dashboard.linkType"))
                            }
                        };
                        let mut menu = menu
                            .label(format!("{menu_name} · {menu_state_text}"))
                            .label(link_info);
                        if let Some(local) = &menu_local_ip {
                            menu = menu
                                .label(format!("{}: {local}", lang.text("dashboard.localAddress")));
                        }
                        menu = menu.separator();

                        let canvas_status = menu_canvas.clone();
                        let sid_status = menu_sid.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.text("dashboard.viewStatus").to_owned())
                                .icon(Icon::new(IconName::Info))
                                .on_click(move |_, _, cx| {
                                    let _ = canvas_status.update(cx, |this, cx| {
                                        this.status_modal =
                                            Some(DeviceStatusTarget::Connected(sid_status.clone()));
                                        cx.notify();
                                    });
                                }),
                        );

                        let store_mirror = menu_store.clone();
                        let sid_mirror = menu_sid.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.text("dashboard.openMirror").to_owned())
                                .icon(Icon::new(IconName::Cast))
                                .disabled(!ip_link)
                                .on_click(move |_, _, cx| {
                                    store_mirror
                                        .read(cx)
                                        .send(UiCommand::OpenDesktop(sid_mirror.clone()));
                                }),
                        );

                        let canvas_files = menu_canvas.clone();
                        let sid_files = menu_sid.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.text("dashboard.sendFiles").to_owned())
                                .icon(Icon::new(IconName::Upload))
                                .disabled(!ip_link)
                                .on_click(move |_, _, cx| {
                                    let _ = canvas_files.update(cx, |this, cx| {
                                        prompt_and_send_files(&this.store, sid_files.clone(), cx);
                                    });
                                }),
                        );

                        if menu_can_upgrade {
                            let store_up = menu_store.clone();
                            let sid_up = menu_sid.clone();
                            menu = menu.item(
                                PopupMenuItem::new(lang.text("dashboard.upgradeP2p").to_owned())
                                    .icon(Icon::new(IconName::Wifi))
                                    .disabled(menu_upgrade_disabled)
                                    .on_click(move |_, _, cx| {
                                        store_up
                                            .read(cx)
                                            .send(UiCommand::UpgradeP2p(sid_up.clone()));
                                    }),
                            );
                        }

                        menu = menu.separator();

                        let store_clip = menu_store.clone();
                        let sid_clip = menu_sid.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.text("dashboard.clipboardSync").to_owned())
                                .checked(menu_clip_on)
                                .on_click(move |_, _, cx| {
                                    store_clip.read(cx).send(UiCommand::SetClipboard {
                                        session_id: sid_clip.clone(),
                                        enabled: !menu_clip_on,
                                    });
                                }),
                        );

                        let store_relay = menu_store.clone();
                        let sid_relay = menu_sid.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.text("dashboard.appRelay").to_owned())
                                .checked(menu_relay_on)
                                .disabled(!ip_link)
                                .on_click(move |_, _, cx| {
                                    store_relay.read(cx).send(UiCommand::SetRelay {
                                        session_id: sid_relay.clone(),
                                        enabled: !menu_relay_on,
                                    });
                                }),
                        );

                        let store_call = menu_store.clone();
                        let sid_call = menu_sid.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.text("calling.title").to_owned())
                                .checked(menu_call_on)
                                .disabled(!ip_link)
                                .on_click(move |_, _, cx| {
                                    store_call.read(cx).send(UiCommand::SetCalling {
                                        session_id: sid_call.clone(),
                                        enabled: !menu_call_on,
                                    });
                                }),
                        );

                        let store_disc = menu_store.clone();
                        let sid_disc = menu_sid.clone();
                        menu.separator().item(
                            PopupMenuItem::new(lang.text("common.disconnect").to_owned())
                                .icon(Icon::new(IconName::Unplug))
                                .danger()
                                .on_click(move |_, _, cx| {
                                    store_disc
                                        .read(cx)
                                        .send(UiCommand::Disconnect(sid_disc.clone()));
                                }),
                        )
                    }),
            )
            .child(
                v_flex()
                    .items_center()
                    .gap(px(1.))
                    .mt_1()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .truncate()
                            .max_w(px(136.))
                            .child(name),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(
                                lang.text(if session.connected {
                                    "common.connected"
                                } else {
                                    "dashboard.connecting"
                                })
                                .to_owned(),
                            )
                            .when_some(session.summary.battery, |row, battery| {
                                let icon = if battery.charging {
                                    IconName::BatteryCharging
                                } else if battery.percent <= 20 {
                                    IconName::BatteryLow
                                } else {
                                    IconName::Battery
                                };
                                row.child(Icon::new(icon).size_3())
                                    .child(format!("{}%", battery.percent))
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_nearby_orb(&self, idx: usize, orb: &NearbyOrb, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let has_lan = store.config.lan_adapter_id.is_some();
        let has_wifi = store.config.wifi_adapter_id.is_some();

        let online = orb.is_online();
        let label = orb.display_name();
        let device_type = orb.device_type();
        let ble_addr = orb.ble_address();

        let lan_click = orb.lan.clone();
        let ble_click = orb.ble.clone();
        let saved_click = orb.saved.clone();
        let label_click = label.clone();
        let ble_addr_click = ble_addr;

        let ble_direct = orb.ble.clone();
        let ble_only = orb.ble.clone();
        let label_direct = label.clone();
        let label_ble = label.clone();

        let show_p2p_btn = orb.ble.is_some() && has_wifi && (orb.lan.is_some() || has_lan);
        let show_ble_btn = orb.ble.is_some() && (orb.lan.is_some() || has_lan || has_wifi);

        let saved_auto = orb.saved.as_ref().map(|s| (s.id.clone(), s.auto_connect));
        let saved_del = orb.saved.as_ref().map(|s| s.id.clone());

        let subtitle = orb.lan.as_ref().map(|ep| format!("{}:{}", ep.ip, ep.port));
        let ble_same = orb.ble.as_ref().and_then(|b| b.same_account) == Some(true)
            || orb.lan.as_ref().and_then(|e| e.same_account) == Some(true);
        let ble_rssi = orb.ble.as_ref().and_then(|b| b.rssi);

        let menu_store = self.store.clone();
        let menu_canvas = cx.entity().downgrade();
        let menu_orb = orb.clone();
        let menu_label = label.clone();

        v_flex()
            .items_center()
            .gap_2()
            .w(px(148.))
            .child(
                div()
                    .id(SharedString::from(format!("orb-nearby-{idx}")))
                    .w(px(108.))
                    .h(px(108.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .bg(if online {
                        theme.background
                    } else {
                        theme.background.opacity(0.92)
                    })
                    .border_1()
                    .when(!online, |d| d.border_dashed())
                    .border_color(theme.border)
                    .when(online, |d| d.shadow_sm())
                    .hover(|s| s.border_color(theme.primary).bg(theme.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ep) = &lan_click
                            && has_lan
                        {
                            this.store.read(cx).send(UiCommand::Connect {
                                peer: Peer::Lan(ep.clone()),
                                ble_address: ble_addr_click.clone(),
                                device_type,
                                name: label_click.clone(),
                            });
                        } else if let Some(dev) = &ble_click {
                            let peer = if has_lan {
                                Peer::BleToLan(dev.clone())
                            } else if has_wifi {
                                Peer::BleToDirect(dev.clone())
                            } else {
                                Peer::Ble(dev.clone())
                            };
                            this.store.read(cx).send(UiCommand::Connect {
                                peer,
                                ble_address: Some(dev.address.clone()),
                                device_type,
                                name: label_click.clone(),
                            });
                        } else if let Some(saved) = &saved_click {
                            this.store
                                .read(cx)
                                .send(UiCommand::ReconnectSaved(saved.clone()));
                        }
                    }))
                    .child(self.render_device_icon(device_type, cx))
                    .context_menu(move |menu, _, _| {
                        let status_text = if online {
                            lang.text("dashboard.online")
                        } else {
                            lang.text("dashboard.offline")
                        };
                        let mut menu = menu.label(format!("{menu_label} · {status_text}"));
                        if let Some(ep) = &menu_orb.lan {
                            menu = menu.label(format!(
                                "{}: {}:{}",
                                lang.text("common.lan"),
                                ep.ip,
                                ep.port
                            ));
                        }
                        if let Some(dev) = &menu_orb.ble {
                            let rssi = dev.rssi.map(|r| format!(" ({r} dBm)")).unwrap_or_default();
                            menu = menu.label(format!(
                                "{}: {}{}",
                                lang.text("common.ble"),
                                dev.address,
                                rssi
                            ));
                        } else if let Some(addr) =
                            menu_orb.saved.as_ref().and_then(|s| s.ble_address.as_ref())
                        {
                            menu = menu.label(format!("{}: {addr}", lang.text("common.ble")));
                        }
                        menu = menu.separator();

                        let canvas_status = menu_canvas.clone();
                        let orb_status = menu_orb.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.text("dashboard.viewStatus").to_owned())
                                .icon(Icon::new(IconName::Info))
                                .on_click(move |_, _, cx| {
                                    let _ = canvas_status.update(cx, |this, cx| {
                                        this.status_modal = Some(DeviceStatusTarget::Nearby(
                                            Box::new(orb_status.clone()),
                                        ));
                                        cx.notify();
                                    });
                                }),
                        );

                        if let Some(ep) = menu_orb.lan.clone() {
                            let store_lan = menu_store.clone();
                            let ble_addr = menu_orb.ble_address();
                            let name = menu_label.clone();
                            menu = menu.item(
                                PopupMenuItem::new(lang.text("dashboard.connectLan").to_owned())
                                    .icon(Icon::new(IconName::Globe))
                                    .disabled(!has_lan)
                                    .on_click(move |_, _, cx| {
                                        store_lan.read(cx).send(UiCommand::Connect {
                                            peer: Peer::Lan(ep.clone()),
                                            ble_address: ble_addr.clone(),
                                            device_type,
                                            name: name.clone(),
                                        });
                                    }),
                            );
                        }

                        if let Some(dev) = menu_orb.ble.clone() {
                            if has_lan {
                                let store_bl = menu_store.clone();
                                let d = dev.clone();
                                let name = menu_label.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(
                                        lang.text("dashboard.connectBleLan").to_owned(),
                                    )
                                    .icon(Icon::new(IconName::Globe))
                                    .on_click(
                                        move |_, _, cx| {
                                            store_bl.read(cx).send(UiCommand::Connect {
                                                peer: Peer::BleToLan(d.clone()),
                                                ble_address: Some(d.address.clone()),
                                                device_type,
                                                name: name.clone(),
                                            });
                                        },
                                    ),
                                );
                            }
                            if has_wifi {
                                let store_bp = menu_store.clone();
                                let d = dev.clone();
                                let name = menu_label.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(
                                        lang.text("dashboard.connectBleP2p").to_owned(),
                                    )
                                    .icon(Icon::new(IconName::Wifi))
                                    .on_click(
                                        move |_, _, cx| {
                                            store_bp.read(cx).send(UiCommand::Connect {
                                                peer: Peer::BleToDirect(d.clone()),
                                                ble_address: Some(d.address.clone()),
                                                device_type,
                                                name: name.clone(),
                                            });
                                        },
                                    ),
                                );
                            }
                            let store_b = menu_store.clone();
                            let name = menu_label.clone();
                            menu = menu.item(
                                PopupMenuItem::new(lang.text("dashboard.connectBle").to_owned())
                                    .icon(Icon::new(IconName::Bluetooth))
                                    .on_click(move |_, _, cx| {
                                        store_b.read(cx).send(UiCommand::Connect {
                                            peer: Peer::Ble(dev.clone()),
                                            ble_address: Some(dev.address.clone()),
                                            device_type,
                                            name: name.clone(),
                                        });
                                    }),
                            );
                        } else if !online && let Some(saved) = menu_orb.saved.clone() {
                            let store_rec = menu_store.clone();
                            menu = menu.item(
                                PopupMenuItem::new(lang.text("common.reconnect").to_owned())
                                    .icon(Icon::new(IconName::RefreshCw))
                                    .on_click(move |_, _, cx| {
                                        store_rec
                                            .read(cx)
                                            .send(UiCommand::ReconnectSaved(saved.clone()));
                                    }),
                            );
                        }

                        if let Some(saved) = &menu_orb.saved {
                            let id_auto = saved.id.clone();
                            let auto_on = saved.auto_connect;
                            let store_auto = menu_store.clone();
                            let id_del = saved.id.clone();
                            let store_del = menu_store.clone();
                            menu = menu
                                .separator()
                                .item(
                                    PopupMenuItem::new(
                                        lang.text("dashboard.autoConnectEnabled").to_owned(),
                                    )
                                    .checked(auto_on)
                                    .on_click(
                                        move |_, _, cx| {
                                            let mut cfg = store_auto.read(cx).config.clone();
                                            if let Some(d) = cfg
                                                .saved_devices
                                                .iter_mut()
                                                .find(|d| d.id == id_auto)
                                            {
                                                d.auto_connect = !d.auto_connect;
                                            }
                                            store_auto
                                                .read(cx)
                                                .send(UiCommand::SaveConfig(Box::new(cfg)));
                                        },
                                    ),
                                )
                                .item(
                                    PopupMenuItem::new(
                                        lang.text("dashboard.forgetDevice").to_owned(),
                                    )
                                    .icon(Icon::new(IconName::Trash))
                                    .danger()
                                    .on_click(
                                        move |_, _, cx| {
                                            let mut cfg = store_del.read(cx).config.clone();
                                            cfg.saved_devices.retain(|d| d.id != id_del);
                                            store_del
                                                .read(cx)
                                                .send(UiCommand::SaveConfig(Box::new(cfg)));
                                        },
                                    ),
                                );
                        }
                        menu
                    }),
            )
            .child(
                v_flex()
                    .items_center()
                    .gap(px(2.))
                    .mt_1()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .text_color(theme.foreground)
                            .truncate()
                            .max_w(px(140.))
                            .child(label),
                    )
                    .when_some(subtitle, |col, addr| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(addr),
                        )
                    })
                    .when(ble_same || ble_rssi.is_some(), |col| {
                        col.child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .when(ble_same, |r| {
                                    r.child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(lang.text("common.sameAccount").to_owned()),
                                    )
                                })
                                .when_some(ble_rssi, |r, rssi| {
                                    r.child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(format!("{rssi} dBm")),
                                    )
                                }),
                        )
                    })
                    .when(show_p2p_btn || show_ble_btn, |col| {
                        col.child(
                            h_flex()
                                .gap_1()
                                .when(show_p2p_btn, |row| {
                                    let dev = ble_direct.clone().unwrap();
                                    let name = label_direct.clone();
                                    row.child(
                                        Button::new(SharedString::from(format!("orb-p2p-{idx}")))
                                            .label("P2P")
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store.read(cx).send(UiCommand::Connect {
                                                    peer: Peer::BleToDirect(dev.clone()),
                                                    ble_address: Some(dev.address.clone()),
                                                    device_type,
                                                    name: name.clone(),
                                                });
                                            })),
                                    )
                                })
                                .when(show_ble_btn, |row| {
                                    let dev = ble_only.clone().unwrap();
                                    let name = label_ble.clone();
                                    row.child(
                                        Button::new(SharedString::from(format!("orb-ble-{idx}")))
                                            .label(lang.text("common.ble").to_owned())
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store.read(cx).send(UiCommand::Connect {
                                                    peer: Peer::Ble(dev.clone()),
                                                    ble_address: Some(dev.address.clone()),
                                                    device_type,
                                                    name: name.clone(),
                                                });
                                            })),
                                    )
                                }),
                        )
                    })
                    .when(saved_auto.is_some(), |col| {
                        let (saved_id_auto, auto_on) = saved_auto.unwrap();
                        let saved_id_del = saved_del.unwrap();
                        col.child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Button::new(SharedString::from(format!("saved-auto-{idx}")))
                                        .icon(IconName::Star)
                                        .label(lang.text("dashboard.autoConnectDevice").to_owned())
                                        .tooltip(
                                            lang.text("dashboard.autoConnectDeviceHint").to_owned(),
                                        )
                                        .ghost()
                                        .xsmall()
                                        .toggled(auto_on)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let mut cfg = this.store.read(cx).config.clone();
                                            if let Some(d) = cfg
                                                .saved_devices
                                                .iter_mut()
                                                .find(|d| d.id == saved_id_auto)
                                            {
                                                d.auto_connect = !d.auto_connect;
                                            }
                                            this.store
                                                .read(cx)
                                                .send(UiCommand::SaveConfig(Box::new(cfg)));
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("saved-del-{idx}")))
                                        .icon(IconName::Trash)
                                        .tooltip(lang.text("dashboard.forgetDevice").to_owned())
                                        .ghost()
                                        .xsmall()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let mut cfg = this.store.read(cx).config.clone();
                                            cfg.saved_devices.retain(|d| d.id != saved_id_del);
                                            this.store
                                                .read(cx)
                                                .send(UiCommand::SaveConfig(Box::new(cfg)));
                                        })),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_selected_dock(&self, session: &SessionView, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let lang = store.lang();
        let has_wifi = store.config.wifi_adapter_id.is_some();
        let sid = session.summary.session_id.clone();
        let ip_link = session.connected && session.is_ip_link();

        let relay_summary = match (&session.relay_app, &session.relay_content) {
            (_, Some(RelayContent::Browser { url, .. })) => Some(url.clone()),
            (_, Some(RelayContent::Office { path, .. })) => Some(path.clone()),
            (_, Some(RelayContent::Intent { uri, .. })) => Some(uri.clone()),
            (Some(app), None) => Some(app.name.clone()),
            _ => None,
        };

        let transfer_label = session
            .transfers
            .first()
            .map(|t| match &t.event {
                TransferEvent::Preparing => lang.text("app.transfer.preparing").to_owned(),
                TransferEvent::WaitingForPhone => {
                    lang.text("app.transfer.waitingAccept").to_owned()
                }
                TransferEvent::WaitingForIncoming => lang.text("common.dir.incoming").to_owned(),
                TransferEvent::Progress {
                    filename,
                    transferred,
                    total,
                    ..
                } => format!(
                    "{filename} · {} / {}",
                    format_bytes(*transferred),
                    format_bytes(*total)
                ),
                _ => lang.text("app.transfer.transferring").to_owned(),
            })
            .or_else(|| {
                session.last_transfer.as_ref().map(|(dir, ev)| {
                    let prefix = match dir {
                        TransferDirection::Receive => lang.text("common.dir.incoming"),
                        TransferDirection::Send => lang.text("common.dir.outgoing"),
                    };
                    match ev {
                        TransferEvent::Complete(s) => {
                            format!("{prefix} · {}", format_bytes(s.bytes))
                        }
                        TransferEvent::Failed { message } => format!("{prefix} · {message}"),
                        TransferEvent::Cancelled => {
                            format!("{prefix} · {}", lang.text("app.transfer.cancelled"))
                        }
                        _ => prefix.to_owned(),
                    }
                })
            });

        let sid_mirror = sid.clone();
        let sid_ring = sid.clone();
        let sid_upgrade = sid.clone();
        let sid_disc = sid.clone();
        let sid_relay_toggle = sid.clone();
        let sid_relay_open = sid.clone();
        let sid_files_pick = sid.clone();
        let sid_files_drop = sid.clone();
        let sid_clip = sid.clone();
        let sid_call = sid;
        let relay_on = session.relay_enabled;
        let clip_on = session.clipboard_enabled;
        let call_on = session.calling_enabled;

        v_flex()
            .w_full()
            .p_4()
            .gap_3()
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background.opacity(0.96))
            .shadow_md()
            // Let addresses wrap before they crowd the device controls.
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(device_icon(session.summary.device_type)).size_4())
                            .child(
                                div()
                                    .font_semibold()
                                    .text_sm()
                                    .truncate()
                                    .text_color(theme.foreground)
                                    .child(session.name()),
                            )
                            .when_some(session.summary.local_ip, |row, ip| {
                                row.child(div().text_xs().text_color(theme.muted_foreground).child(
                                    format!("{}: {ip}", lang.text("dashboard.localAddress")),
                                ))
                            })
                            .when_some(session.summary.peer_ip, |row, ip| {
                                row.child(div().text_xs().text_color(theme.muted_foreground).child(
                                    format!("{}: {ip}", lang.text("dashboard.phoneAddress")),
                                ))
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .when_some(session.summary.ringing, |row, ringing| {
                                row.child(
                                    Button::new("dock-ring")
                                        .icon(if ringing {
                                            IconName::BellOff
                                        } else {
                                            IconName::BellRing
                                        })
                                        .label(
                                            lang.text(if ringing {
                                                "dashboard.stopRing"
                                            } else {
                                                "dashboard.ringPhone"
                                            })
                                            .to_owned(),
                                        )
                                        .outline()
                                        .small()
                                        .disabled(!ip_link || session.is_upgrading())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store.read(cx).send(UiCommand::SetRinging {
                                                session_id: sid_ring.clone(),
                                                enabled: !ringing,
                                            });
                                        })),
                                )
                            })
                            .when(session.can_upgrade_p2p() && has_wifi, |row| {
                                let disabled = session.upgrade_p2p_disabled(has_wifi);
                                row.child(
                                    Button::new("dock-upgrade-p2p")
                                        .icon(IconName::Wifi)
                                        .label(lang.text("dashboard.upgradeP2p").to_owned())
                                        .outline()
                                        .small()
                                        .disabled(disabled)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store
                                                .read(cx)
                                                .send(UiCommand::UpgradeP2p(sid_upgrade.clone()));
                                        })),
                                )
                            })
                            .child(
                                Button::new("dock-disconnect")
                                    .icon(IconName::Unplug)
                                    .label(lang.text("common.disconnect").to_owned())
                                    .danger()
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::Disconnect(sid_disc.clone()));
                                    })),
                            ),
                    ),
            )
            // Bottom quick action grid
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_stretch()
                    // Tile 1: Phone Desktop Mirror
                    .child(
                        v_flex()
                            .flex_1()
                            .p_3()
                            .gap_2()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.muted.opacity(0.25))
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(Icon::new(IconName::Cast).size_4())
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_medium()
                                            .child(lang.text("dashboard.phoneDesktop").to_owned()),
                                    ),
                            )
                            .child(
                                Button::new("dock-open-mirror")
                                    .label(lang.text("dashboard.openMirror").to_owned())
                                    .primary()
                                    .small()
                                    .disabled(!ip_link)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store
                                            .read(cx)
                                            .send(UiCommand::OpenDesktop(sid_mirror.clone()));
                                    })),
                            ),
                    )
                    // Tile 2: App Relay
                    .child(
                        v_flex()
                            .flex_1()
                            .p_3()
                            .gap_2()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.muted.opacity(0.25))
                            .justify_between()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(Icon::new(IconName::Share2).size_4())
                                            .child(
                                                div().text_sm().font_medium().child(
                                                    lang.text("dashboard.appRelay").to_owned(),
                                                ),
                                            ),
                                    )
                                    .child(
                                        Switch::new("dock-relay-switch")
                                            .small()
                                            .checked(relay_on)
                                            .disabled(!ip_link)
                                            .on_click(cx.listener(move |this, checked, _, cx| {
                                                this.store.read(cx).send(UiCommand::SetRelay {
                                                    session_id: sid_relay_toggle.clone(),
                                                    enabled: *checked,
                                                });
                                            })),
                                    ),
                            )
                            .child(match relay_summary {
                                Some(label) if relay_on => Button::new("dock-open-relay")
                                    .icon(IconName::ExternalLink)
                                    .label(label)
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.read(cx).send(UiCommand::OpenRelay {
                                            session_id: sid_relay_open.clone(),
                                        });
                                    }))
                                    .into_any_element(),
                                _ => div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(if relay_on {
                                        lang.text("dashboard.waitingRelay").to_owned()
                                    } else {
                                        lang.text("dashboard.disabled").to_owned()
                                    })
                                    .into_any_element(),
                            }),
                    )
                    // Tile 3: File Transfer (drop-enabled!)
                    .child(
                        v_flex()
                            .id("dock-file-drop")
                            .flex_1()
                            .p_3()
                            .gap_2()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.muted.opacity(0.25))
                            .justify_between()
                            .drag_over::<ExternalPaths>(|s, _, _, cx| {
                                s.border_color(cx.theme().primary)
                                    .bg(cx.theme().drop_target)
                            })
                            .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                                let files: Vec<_> = paths.0.iter().cloned().collect();
                                if !files.is_empty() {
                                    this.store.read(cx).send(UiCommand::SendFiles {
                                        session_id: sid_files_drop.clone(),
                                        paths: files,
                                    });
                                }
                            }))
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(Icon::new(IconName::Send).size_4())
                                            .child(div().text_sm().font_medium().child(
                                                lang.text("dashboard.fileTransfer").to_owned(),
                                            )),
                                    )
                                    .child(
                                        Button::new("dock-open-dir")
                                            .icon(IconName::FolderOpen)
                                            .tooltip(lang.text("dashboard.openDir").to_owned())
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.store
                                                    .read(cx)
                                                    .send(UiCommand::OpenReceivedDir);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Button::new("dock-send-files")
                                            .label(lang.text("clipboard.sendToPhone").to_owned())
                                            .outline()
                                            .small()
                                            .disabled(!ip_link)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                prompt_and_send_files(
                                                    &this.store,
                                                    sid_files_pick.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .when_some(transfer_label, |r, text| {
                                        r.child(
                                            div()
                                                .flex_1()
                                                .truncate()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(text),
                                        )
                                    }),
                            ),
                    )
                    // Tile 4: Clipboard & Calling quick toggles
                    .child(
                        v_flex()
                            .w(px(210.))
                            .p_3()
                            .gap_2()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.muted.opacity(0.25))
                            .justify_center()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(Icon::new(IconName::Clipboard).size_3p5())
                                            .child(div().text_xs().font_medium().child(
                                                lang.text("dashboard.clipboardSync").to_owned(),
                                            )),
                                    )
                                    .child(
                                        Switch::new("dock-clip-switch")
                                            .small()
                                            .checked(clip_on)
                                            .on_click(cx.listener(move |this, checked, _, cx| {
                                                this.store.read(cx).send(UiCommand::SetClipboard {
                                                    session_id: sid_clip.clone(),
                                                    enabled: *checked,
                                                });
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(Icon::new(IconName::PhoneCall).size_3p5())
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_medium()
                                                    .child(lang.text("calling.title").to_owned()),
                                            ),
                                    )
                                    .child(
                                        Switch::new("dock-call-switch")
                                            .small()
                                            .checked(call_on)
                                            .disabled(!ip_link)
                                            .on_click(cx.listener(move |this, checked, _, cx| {
                                                this.store.read(cx).send(UiCommand::SetCalling {
                                                    session_id: sid_call.clone(),
                                                    enabled: *checked,
                                                });
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_status_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let target = self.status_modal.as_ref()?;
        let theme = cx.theme().colors;
        let store = self.store.read(cx);
        let lang = store.lang();
        let has_wifi = store.config.wifi_adapter_id.is_some();

        let mut rows: Vec<(String, String)> = Vec::new();
        let title: String;
        let subtitle: String;
        let device_type: u32;
        let mut upgrade_sid: Option<(String, bool)> = None;
        let mut disconnect_sid: Option<String> = None;

        match target {
            DeviceStatusTarget::Connected(sid) => {
                let session = store
                    .sessions
                    .iter()
                    .find(|s| &s.summary.session_id == sid)?;
                let sum = &session.summary;
                title = session.name();
                device_type = sum.device_type;
                let link_text = link_label(sum.link_kind, lang);
                let state_text = session_state_label(sum.state, session.connected, lang);
                subtitle = format!("{link_text} · {state_text}");

                rows.push((
                    lang.text("dashboard.linkType").to_owned(),
                    link_text.to_owned(),
                ));
                rows.push((
                    lang.text("dashboard.sessionState").to_owned(),
                    state_text.to_owned(),
                ));
                if let Some(battery) = sum.battery {
                    let value = if battery.charging {
                        lang.format(
                            "dashboard.charging",
                            &[("percent", &battery.percent.to_string())],
                        )
                    } else {
                        format!("{}%", battery.percent)
                    };
                    rows.push((lang.text("dashboard.battery").to_owned(), value));
                }
                if let Some(ip) = sum.local_ip {
                    rows.push((
                        lang.text("dashboard.localAddress").to_owned(),
                        ip.to_string(),
                    ));
                }
                if let Some(ip) = sum.peer_ip {
                    let addr = match sum.peer_port {
                        Some(p) if p > 0 => format!("{ip}:{p}"),
                        _ => ip.to_string(),
                    };
                    rows.push((lang.text("dashboard.phoneAddress").to_owned(), addr));
                }
                if let Some(ssid) = &sum.wifi_ssid {
                    rows.push((lang.text("dashboard.wifiSsid").to_owned(), ssid.clone()));
                }
                if let Some(ble) = &sum.ble_address {
                    rows.push((lang.text("dashboard.bleAddress").to_owned(), ble.clone()));
                }
                if !sum.market_name.is_empty() && sum.market_name != title {
                    rows.push((
                        lang.text("dashboard.deviceModel").to_owned(),
                        sum.market_name.clone(),
                    ));
                }
                if !sum.device_id.is_empty() {
                    rows.push((
                        lang.text("dashboard.deviceId").to_owned(),
                        sum.device_id.clone(),
                    ));
                }
                let mut features = Vec::new();
                if session.clipboard_enabled {
                    features.push(lang.text("dashboard.clipboardSync"));
                }
                if session.relay_enabled {
                    features.push(lang.text("dashboard.appRelay"));
                }
                if session.calling_enabled {
                    features.push(lang.text("calling.title"));
                }
                rows.push((
                    lang.text("dashboard.features").to_owned(),
                    if features.is_empty() {
                        lang.text("dashboard.disabled").to_owned()
                    } else {
                        features.join(" · ")
                    },
                ));

                if session.can_upgrade_p2p() && has_wifi {
                    upgrade_sid = Some((
                        sum.session_id.clone(),
                        session.upgrade_p2p_disabled(has_wifi),
                    ));
                }
                disconnect_sid = Some(sum.session_id.clone());
            }
            DeviceStatusTarget::Nearby(orb) => {
                title = orb.display_name();
                device_type = orb.device_type();
                let online = orb.is_online();
                subtitle = if online {
                    lang.text("dashboard.online").to_owned()
                } else {
                    lang.text("dashboard.offline").to_owned()
                };
                if let Some(ep) = &orb.lan {
                    rows.push((
                        lang.text("common.lan").to_owned(),
                        format!("{}:{}", ep.ip, ep.port),
                    ));
                }
                if let Some(dev) = &orb.ble {
                    rows.push((
                        lang.text("dashboard.bleAddress").to_owned(),
                        dev.address.clone(),
                    ));
                    if let Some(rssi) = dev.rssi {
                        rows.push((
                            lang.text("dashboard.signalStrength").to_owned(),
                            format!("{rssi} dBm"),
                        ));
                    }
                } else if let Some(addr) = orb.saved.as_ref().and_then(|s| s.ble_address.as_ref()) {
                    rows.push((lang.text("dashboard.bleAddress").to_owned(), addr.clone()));
                }
                if let Some(saved) = &orb.saved {
                    rows.push((lang.text("dashboard.deviceId").to_owned(), saved.id.clone()));
                    rows.push((
                        lang.text("dashboard.autoConnectEnabled").to_owned(),
                        if saved.auto_connect {
                            lang.text("dashboard.enabled").to_owned()
                        } else {
                            lang.text("dashboard.disabled").to_owned()
                        },
                    ));
                }
            }
        }

        let dev_icon = device_icon(device_type);

        Some(
            div()
                .id("device-status-backdrop")
                .absolute()
                .inset_0()
                .bg(gpui::black().opacity(0.42))
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.status_modal = None;
                    cx.notify();
                }))
                .child(
                    v_flex()
                        .id("device-status-card")
                        .w(px(440.))
                        .p_5()
                        .gap_4()
                        .rounded_xl()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .shadow_lg()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    h_flex()
                                        .gap_2p5()
                                        .items_center()
                                        .child(Icon::new(dev_icon).size_5())
                                        .child(
                                            v_flex()
                                                .child(
                                                    div().text_base().font_semibold().child(title),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(subtitle),
                                                ),
                                        ),
                                )
                                .child(
                                    Button::new("status-modal-close-x")
                                        .icon(IconName::X)
                                        .ghost()
                                        .xsmall()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.status_modal = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap_2()
                                .p_3()
                                .rounded_lg()
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.muted.opacity(0.22))
                                .children(rows.into_iter().map(|(k, v)| {
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_4()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(k),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_medium()
                                                .text_color(theme.foreground)
                                                .truncate()
                                                .max_w(px(260.))
                                                .child(v),
                                        )
                                })),
                        )
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .when_some(upgrade_sid, |row, (sid, disabled)| {
                                    row.child(
                                        Button::new("status-modal-upgrade")
                                            .icon(IconName::Wifi)
                                            .label(lang.text("dashboard.upgradeP2p").to_owned())
                                            .outline()
                                            .small()
                                            .disabled(disabled)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store
                                                    .read(cx)
                                                    .send(UiCommand::UpgradeP2p(sid.clone()));
                                                this.status_modal = None;
                                                cx.notify();
                                            })),
                                    )
                                })
                                .when_some(disconnect_sid, |row, sid| {
                                    row.child(
                                        Button::new("status-modal-disconnect")
                                            .icon(IconName::Unplug)
                                            .label(lang.text("common.disconnect").to_owned())
                                            .danger()
                                            .outline()
                                            .small()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store
                                                    .read(cx)
                                                    .send(UiCommand::Disconnect(sid.clone()));
                                                this.status_modal = None;
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("status-modal-close")
                                        .label(lang.text("common.close").to_owned())
                                        .primary()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.status_modal = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Render for DeviceCanvas {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors;
        let store = self.store.read(cx);
        let lang = store.lang();
        let has_account = store.account.is_some();
        let scanning = store.scanning;
        let connecting = store.connecting_label.clone();
        let sessions = store.sessions.clone();
        let selected_session = store.selected_session().cloned();
        let selected_id = selected_session
            .as_ref()
            .map(|s| s.summary.session_id.clone());
        let nearby_orbs = merge_nearby_orbs(
            &sessions,
            &store.config.saved_devices,
            &store.lan_devices,
            &store.ble_devices,
        );
        let pc_name = if !store.config.device_name.trim().is_empty() {
            store.config.device_name.clone()
        } else {
            default_device_name()
        };
        let lan_adapter = store.config.lan_adapter_id.clone();
        let lan_label = lan_adapter
            .as_deref()
            .map(|id| store.adapter_label(id).to_owned());
        let wifi_label = store
            .config
            .wifi_adapter_id
            .as_deref()
            .map(|id| store.adapter_label(id).to_owned());

        let total_orbs = sessions.len() + nearby_orbs.len();

        v_flex()
            .size_full()
            .p_4()
            .gap_3()
            // The Spatial Cloth Canvas ("一块布 + 设备球")
            .child(
                v_flex()
                    .relative()
                    .flex_1()
                    .w_full()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.22))
                    .overflow_hidden()
                    // Subtle woven dot-grid & orbital cloth backdrop
                    .child(self.render_cloth_backdrop(cx))
                    // Floating top toolbar
                    .child(
                        h_flex()
                            .relative()
                            .w_full()
                            .px_4()
                            .pt_3()
                            .pb_2()
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_semibold()
                                            .text_color(theme.foreground)
                                            .child(lang.text("nav.dashboard").to_owned()),
                                    )
                                    .when_some(connecting, |row, target| {
                                        row.child(
                                            h_flex()
                                                .gap_1p5()
                                                .px_2p5()
                                                .py_1()
                                                .rounded_full()
                                                .bg(theme.secondary)
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.secondary_foreground)
                                                        .child(format!(
                                                            "{} {target}",
                                                            lang.text("dashboard.connecting")
                                                        )),
                                                )
                                                .child(
                                                    Button::new("canvas-cancel-connect")
                                                        .icon(IconName::X)
                                                        .ghost()
                                                        .xsmall()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.store
                                                                .read(cx)
                                                                .send(UiCommand::CancelConnect);
                                                        })),
                                                ),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("canvas-toggle-net")
                                            .icon(IconName::SlidersHorizontal)
                                            .label(if self.show_network {
                                                lang.text("dashboard.hideNetwork").to_owned()
                                            } else {
                                                lang.text("dashboard.networkOptions").to_owned()
                                            })
                                            .outline()
                                            .small()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.show_network = !this.show_network;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("canvas-scan")
                                            .icon(IconName::RefreshCw)
                                            .label(if scanning {
                                                lang.text("dashboard.scanningBtn").to_owned()
                                            } else {
                                                lang.text("dashboard.scanBtn").to_owned()
                                            })
                                            .primary()
                                            .small()
                                            .loading(scanning)
                                            .disabled(!has_account)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.store.update(cx, |s, cx| s.begin_scan(cx));
                                            })),
                                    ),
                            ),
                    )
                    // Collapsible Network Options drawer (adapter badges + manual IP:Port)
                    .when(self.show_network, |canvas_col| {
                        canvas_col.child(
                            h_flex()
                                .relative()
                                .mx_4()
                                .mb_2()
                                .p_3()
                                .gap_4()
                                .rounded_lg()
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.background.opacity(0.95))
                                .items_center()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .gap_4()
                                        .items_center()
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .child(Icon::new(IconName::Globe).size_3p5())
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(format!(
                                                            "{}: {}",
                                                            lang.text("dashboard.lanIface"),
                                                            lan_label.as_deref().unwrap_or(
                                                                lang.text("dashboard.disabled")
                                                            )
                                                        )),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .child(Icon::new(IconName::Wifi).size_3p5())
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(format!(
                                                            "{}: {}",
                                                            lang.text("dashboard.wifiP2pIface"),
                                                            wifi_label.as_deref().unwrap_or(
                                                                lang.text("dashboard.disabled")
                                                            )
                                                        )),
                                                ),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .w(px(210.))
                                                .child(Input::new(&self.manual_host).small()),
                                        )
                                        .child(
                                            Button::new("canvas-manual-connect")
                                                .label(
                                                    lang.text("dashboard.directConnect").to_owned(),
                                                )
                                                .outline()
                                                .small()
                                                .disabled(!has_account || lan_adapter.is_none())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let raw = this
                                                        .manual_host
                                                        .read(cx)
                                                        .value()
                                                        .to_string();
                                                    this.connect_manual_host(&raw, cx);
                                                })),
                                        ),
                                ),
                        )
                    })
                    // Main spatial orb area (scrollable if many devices)
                    .child(
                        v_flex()
                            .relative()
                            .flex_1()
                            .w_full()
                            .overflow_y_scrollbar()
                            .px_6()
                            .py_4()
                            .items_center()
                            .justify_center()
                            .gap_6()
                            // Central Local PC Anchor Orb
                            .child(
                                v_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .w(px(74.))
                                            .h(px(74.))
                                            .rounded_full()
                                            .bg(theme.background)
                                            .border_2()
                                            .border_color(theme.border)
                                            .shadow_sm()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(Icon::new(IconName::Laptop).size_7()),
                                    )
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py(px(2.))
                                            .rounded_full()
                                            .bg(theme.background.opacity(0.85))
                                            .border_1()
                                            .border_color(theme.border)
                                            .text_xs()
                                            .font_medium()
                                            .text_color(theme.foreground)
                                            .child(pc_name),
                                    ),
                            )
                            // Account missing prompt right on the cloth
                            .when(!has_account, |stage| {
                                stage.child(
                                    v_flex()
                                        .items_center()
                                        .gap_3()
                                        .p_5()
                                        .rounded_xl()
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(theme.background.opacity(0.92))
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(theme.muted_foreground)
                                                .child(lang.text("dashboard.noAccount").to_owned()),
                                        )
                                        .child(
                                            Button::new("canvas-qr-login")
                                                .icon(IconName::QrCode)
                                                .label(lang.text("dashboard.qrLogin").to_owned())
                                                .primary()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let region =
                                                        this.store.read(cx).qr.region.clone();
                                                    this.store.update(cx, |s, cx| {
                                                        s.open_qr_login(region, cx)
                                                    });
                                                })),
                                        ),
                                )
                            })
                            // Device Orbs Field
                            .when(has_account && total_orbs > 0, |stage| {
                                stage.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_wrap()
                                        .justify_center()
                                        .items_start()
                                        .gap_7()
                                        .children(sessions.iter().map(|s| {
                                            let is_sel = selected_id.as_deref()
                                                == Some(s.summary.session_id.as_str());
                                            self.render_connected_orb(s, is_sel, cx)
                                        }))
                                        .children(
                                            nearby_orbs
                                                .iter()
                                                .enumerate()
                                                .map(|(i, orb)| self.render_nearby_orb(i, orb, cx)),
                                        ),
                                )
                            })
                            // Empty hint when signed in and no devices discovered yet
                            .when(has_account && total_orbs == 0, |stage| {
                                stage.child(
                                    v_flex()
                                        .items_center()
                                        .gap_2()
                                        .p_4()
                                        .rounded_xl()
                                        .bg(theme.background.opacity(0.85))
                                        .border_1()
                                        .border_color(theme.border)
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(theme.muted_foreground)
                                                .child(if scanning {
                                                    lang.text("dashboard.scanning").to_owned()
                                                } else {
                                                    lang.text("sidebar.scanNearby").to_owned()
                                                }),
                                        )
                                        .when(!scanning, |box_col| {
                                            box_col.child(
                                                Button::new("canvas-empty-scan")
                                                    .icon(IconName::RefreshCw)
                                                    .label(
                                                        lang.text("dashboard.scanBtn").to_owned(),
                                                    )
                                                    .outline()
                                                    .small()
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.store
                                                            .update(cx, |s, cx| s.begin_scan(cx));
                                                    })),
                                            )
                                        }),
                                )
                            }),
                    )
                    // Bottom Floating Quick Control Dock for the selected connected orb
                    .when_some(selected_session, |canvas_col, session| {
                        canvas_col.child(
                            div()
                                .relative()
                                .px_4()
                                .pb_4()
                                .child(self.render_selected_dock(&session, cx)),
                        )
                    })
                    // Device status details modal opened from orb context menu
                    .when_some(self.render_status_modal(cx), |canvas_col, modal| {
                        canvas_col.child(modal)
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperclix_core::{LinkKind, SessionState, SessionSummary};

    fn fake_session(name: &str, ip: Option<Ipv4Addr>, ble: Option<&str>) -> SessionView {
        SessionView {
            summary: SessionSummary {
                session_id: "s1".into(),
                device_id: "dev12345".into(),
                display_name: name.into(),
                market_name: String::new(),
                device_type: 1,
                link_kind: LinkKind::Lan,
                bind_target: None,
                local_ip: None,
                peer_ip: ip,
                peer_port: Some(34886),
                ble_address: ble.map(str::to_owned),
                wifi_ssid: None,
                services: Vec::new(),
                battery: None,
                ringing: None,
                state: SessionState::Ready,
                clipboard_enabled: false,
                relay_enabled: false,
                calling_enabled: false,
                supports_calling: false,
            },
            connected: true,
            clipboard_enabled: false,
            relay_enabled: false,
            calling_enabled: false,
            relay_app: None,
            relay_content: None,
            call: None,
            apps: Vec::new(),
            transfers: Vec::new(),
            last_transfer: None,
        }
    }

    fn fake_lan(ip: Ipv4Addr, name: &str, adv: Option<&str>) -> LanEndpoint {
        LanEndpoint {
            ip,
            port: 34886,
            name: name.into(),
            device_type: 1,
            instance: format!("{name}._lyra-mdns._udp.local."),
            advertising_id: adv.map(str::to_owned),
            same_account: Some(true),
        }
    }

    fn fake_ble(addr: &str, name: &str, adv: Option<&str>) -> BleDevice {
        BleDevice {
            adapter_address: String::new(),
            adapter_address_type: String::new(),
            address: addr.into(),
            address_type: "random".into(),
            name: name.into(),
            rssi: Some(-55),
            paired: false,
            same_account: Some(true),
            device_type: 1,
            advertising_id: adv.map(str::to_owned),
        }
    }

    #[test]
    fn merges_lan_ble_and_saved_into_single_orb_and_hides_connected_device() {
        let saved = SavedDevice {
            id: "dev12345".into(),
            name: "Xiaomi 14".into(),
            ble_address: Some("AA:BB:CC:DD:EE:01".into()),
            device_type: 1,
            auto_connect: true,
        };
        let lan = fake_lan(
            Ipv4Addr::new(192, 168, 1, 10),
            "Xiaomi 14",
            Some("deadbeef"),
        );
        let ble = fake_ble("AA:BB:CC:DD:EE:01", "Xiaomi 14", Some("deadbeef"));
        let other_lan = fake_lan(Ipv4Addr::new(192, 168, 1, 11), "Xiaomi 14 Pro", None);

        // Unconnected: saved + lan + ble for Xiaomi 14 collapse into 1 orb; Xiaomi 14 Pro stays separate.
        let orbs = merge_nearby_orbs(
            &[],
            std::slice::from_ref(&saved),
            &[lan.clone(), other_lan.clone()],
            std::slice::from_ref(&ble),
        );
        assert_eq!(orbs.len(), 2);
        let x14 = orbs
            .iter()
            .find(|o| o.display_name() == "Xiaomi 14")
            .unwrap();
        assert!(x14.saved.is_some() && x14.lan.is_some() && x14.ble.is_some());
        let x14p = orbs
            .iter()
            .find(|o| o.display_name() == "Xiaomi 14 Pro")
            .unwrap();
        assert!(x14p.saved.is_none() && x14p.lan.is_some() && x14p.ble.is_none());

        // Connected: Xiaomi 14 disappears from nearby orbs across saved, LAN, and BLE.
        let sess = fake_session(
            "Xiaomi 14",
            Some(Ipv4Addr::new(192, 168, 1, 10)),
            Some("AA:BB:CC:DD:EE:01"),
        );
        let after = merge_nearby_orbs(&[sess], &[saved], &[lan, other_lan], &[ble]);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].display_name(), "Xiaomi 14 Pro");
    }

    #[test]
    fn ble_prefix_matching_handles_truncation_without_false_merging_short_names() {
        assert!(ble_name_matches_full("Xiaomi 14", "xiaomi 14"));
        assert!(!ble_name_matches_full("Xiaomi 14", "Xiaomi 14 Pro"));
        assert!(ble_name_matches_full(
            "Linglitel的Xiao",
            "Linglitel的Xiaomi 14 Ultra"
        ));
    }
}

//! Dynamic Linux StatusNotifierItem tray menu over pure-Rust `ksni` / `zbus`.
use crate::{Lifecycle, TraySnapshot, i18n::Language};
use anyhow::Result;
use hyperclix_core::LinkKind;
use ksni::{
    Icon, MenuItem, Tray, TrayMethods,
    menu::{CheckmarkItem, StandardItem, SubMenu},
};
use tokio::sync::mpsc::UnboundedSender;

struct Item {
    icons_idle: Vec<Icon>,
    icons_connected: Vec<Icon>,
    language: Language,
    snapshot: TraySnapshot,
    tx: UnboundedSender<Lifecycle>,
}

impl Item {
    fn send(&self, action: Lifecycle) {
        let _ = self.tx.send(action);
    }

    fn link_label(&self, kind: LinkKind) -> String {
        match kind {
            LinkKind::Lan => self.language.text("tray.lan").to_owned(),
            LinkKind::Direct => "Wi-Fi Direct".to_owned(),
            LinkKind::Ble => self.language.text("tray.bluetooth").to_owned(),
        }
    }
}

impl Tray for Item {
    fn id(&self) -> String {
        "io.hyperclix.App".into()
    }

    fn title(&self) -> String {
        "HyperClix".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        if self.snapshot.sessions.is_empty() {
            self.icons_idle.clone()
        } else {
            self.icons_connected.clone()
        }
    }

    fn activate(&mut self, _: i32, _: i32) {
        self.send(Lifecycle::Open);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let lang = self.language;
        let mut items: Vec<MenuItem<Self>> = Vec::new();
        let count = self.snapshot.sessions.len();

        let status_label = if count == 0 {
            lang.text("tray.notConnected").to_owned()
        } else if count == 1 {
            let s = &self.snapshot.sessions[0];
            format!("{} ({})", s.device_name, self.link_label(s.link_kind))
        } else {
            lang.format("tray.connectedCount", &[("count", &count.to_string())])
        };
        items.push(
            StandardItem {
                label: status_label,
                enabled: false,
                ..Default::default()
            }
            .into(),
        );

        if count == 1 {
            items.push(MenuItem::Separator);
            let s = &self.snapshot.sessions[0];
            items.extend(self.session_items(s));
        } else if count > 1 {
            items.push(MenuItem::Separator);
            for s in &self.snapshot.sessions {
                let label = format!("{} ({})", s.device_name, self.link_label(s.link_kind));
                items.push(
                    SubMenu {
                        label,
                        submenu: self.session_items(s),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            items.push(
                StandardItem {
                    label: lang.text("tray.disconnectAll").to_owned(),
                    activate: Box::new(|item: &mut Self| item.send(Lifecycle::DisconnectAll)),
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: lang.text("tray.openReceived").to_owned(),
                activate: Box::new(|item: &mut Self| item.send(Lifecycle::OpenReceivedDir)),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: lang.text("tray.openApp").to_owned(),
                activate: Box::new(|item: &mut Self| item.send(Lifecycle::Open)),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: lang.text("tray.quit").to_owned(),
                activate: Box::new(|item: &mut Self| item.send(Lifecycle::Quit)),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

impl Item {
    fn session_items(&self, s: &crate::TraySession) -> Vec<MenuItem<Self>> {
        let lang = self.language;
        let ip_link = s.link_kind != LinkKind::Ble;
        let mut out = Vec::new();

        let mirror_id = s.session_id.clone();
        out.push(
            StandardItem {
                label: lang.text("tray.mirrorScreen").to_owned(),
                enabled: ip_link,
                activate: Box::new(move |item: &mut Self| {
                    item.send(Lifecycle::MirrorDesktop(mirror_id.clone()));
                }),
                ..Default::default()
            }
            .into(),
        );

        let clip_id = s.session_id.clone();
        let clip_next = !s.clipboard_enabled;
        out.push(
            CheckmarkItem {
                label: lang.text("tray.clipboardSync").to_owned(),
                checked: s.clipboard_enabled,
                activate: Box::new(move |item: &mut Self| {
                    item.send(Lifecycle::ToggleClipboard(clip_id.clone(), clip_next));
                }),
                ..Default::default()
            }
            .into(),
        );

        let relay_id = s.session_id.clone();
        let relay_next = !s.relay_enabled;
        out.push(
            CheckmarkItem {
                label: lang.text("tray.appRelay").to_owned(),
                enabled: ip_link,
                checked: s.relay_enabled,
                activate: Box::new(move |item: &mut Self| {
                    item.send(Lifecycle::ToggleRelay(relay_id.clone(), relay_next));
                }),
                ..Default::default()
            }
            .into(),
        );

        let call_id = s.session_id.clone();
        let call_next = !s.calling_enabled;
        out.push(
            CheckmarkItem {
                label: lang.text("tray.calling").to_owned(),
                enabled: ip_link,
                checked: s.calling_enabled,
                activate: Box::new(move |item: &mut Self| {
                    item.send(Lifecycle::ToggleCalling(call_id.clone(), call_next));
                }),
                ..Default::default()
            }
            .into(),
        );

        let disc_id = s.session_id.clone();
        out.push(
            StandardItem {
                label: lang.text("tray.disconnect").to_owned(),
                activate: Box::new(move |item: &mut Self| {
                    item.send(Lifecycle::Disconnect(disc_id.clone()));
                }),
                ..Default::default()
            }
            .into(),
        );
        out
    }
}

fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Render an anti-aliased ARGB32 black outline smartphone + status dot tray icon.
fn render_tray_icon(size: i32, connected: bool) -> Icon {
    const STROKE_W: f32 = 1.85;
    const STROKE_RGB: (f32, f32, f32) = (0.0, 0.0, 0.0);
    const DOT_CX: f32 = 18.8;
    const DOT_CY: f32 = 19.2;
    const DOT_R: f32 = 3.0;
    const CUTOUT_R: f32 = DOT_R + 1.15;

    let dot_rgb = if connected {
        (46.0_f32, 204.0_f32, 113.0_f32)
    } else {
        (0.0_f32, 0.0_f32, 0.0_f32)
    };

    let px_unit = 24.0 / size as f32;
    let mut data = vec![0u8; (size * size * 4) as usize];

    for y in 0..size {
        let py = (y as f32 + 0.5) * px_unit;
        for x in 0..size {
            let px = (x as f32 + 0.5) * px_unit;

            // Outline smartphone (rect 14x20 centered at 12,12, rx=2.2) + home dot at (12, 18)
            let d_box = sd_rounded_box(px, py, 12.0, 12.0, 7.0, 10.0, 2.2).abs() - STROKE_W * 0.5;
            let d_home = (px - 12.0).hypot(py - 18.0) - STROKE_W * 0.56;
            let d_phone = d_box.min(d_home);

            let dist_to_dot = (px - DOT_CX).hypot(py - DOT_CY);
            let a_dot = (0.5 - (dist_to_dot - DOT_R) / px_unit).clamp(0.0, 1.0);
            let cut_mask = (0.5 + (dist_to_dot - CUTOUT_R) / px_unit).clamp(0.0, 1.0);
            let a_phone = (0.5 - d_phone / px_unit).clamp(0.0, 1.0) * cut_mask;

            let out_a = a_dot + a_phone * (1.0 - a_dot);
            if out_a <= 0.0 {
                continue;
            }
            let inv_a = 1.0 / out_a;
            let rem = a_phone * (1.0 - a_dot);
            let r = (dot_rgb.0 * a_dot + STROKE_RGB.0 * rem) * inv_a;
            let g = (dot_rgb.1 * a_dot + STROKE_RGB.1 * rem) * inv_a;
            let b = (dot_rgb.2 * a_dot + STROKE_RGB.2 * rem) * inv_a;

            let idx = ((y * size + x) * 4) as usize;
            data[idx] = (out_a * 255.0).round() as u8;
            data[idx + 1] = r.round() as u8;
            data[idx + 2] = g.round() as u8;
            data[idx + 3] = b.round() as u8;
        }
    }

    Icon {
        width: size,
        height: size,
        data,
    }
}

fn tray_icons(connected: bool) -> Vec<Icon> {
    vec![
        render_tray_icon(32, connected),
        render_tray_icon(64, connected),
    ]
}

pub struct TrayHandle(ksni::Handle<Item>);

impl TrayHandle {
    pub async fn start(tx: UnboundedSender<Lifecycle>, language: Language) -> Result<Self> {
        Ok(Self(
            Item {
                icons_idle: tray_icons(false),
                icons_connected: tray_icons(true),
                language,
                snapshot: TraySnapshot::default(),
                tx,
            }
            .spawn()
            .await?,
        ))
    }

    pub async fn set_language(&self, language: Language) {
        self.0.update(|item| item.language = language).await;
    }

    pub async fn set_snapshot(&self, snapshot: TraySnapshot) {
        self.0.update(|item| item.snapshot = snapshot).await;
    }

    pub async fn shutdown(self) {
        self.0.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TraySession;

    #[test]
    fn embedded_icon_and_tray_actions() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tray = Item {
            icons_idle: tray_icons(false),
            icons_connected: tray_icons(true),
            language: Language::English,
            snapshot: TraySnapshot::default(),
            tx,
        };
        let idle = tray.icon_pixmap();
        assert_eq!(idle.len(), 2);
        assert_eq!(idle[0].data.len(), 32 * 32 * 4);
        assert_eq!(idle[1].data.len(), 64 * 64 * 4);
        tray.activate(0, 0);
        assert_eq!(rx.try_recv(), Ok(Lifecycle::Open));
        let ksni::MenuItem::Standard(quit) = tray.menu().pop().unwrap() else {
            panic!("missing quit action")
        };
        (quit.activate)(&mut tray);
        assert_eq!(rx.try_recv(), Ok(Lifecycle::Quit));

        tray.snapshot = TraySnapshot {
            sessions: vec![TraySession {
                session_id: "sess-1".into(),
                device_name: "Phone 15".into(),
                link_kind: LinkKind::Lan,
                clipboard_enabled: true,
                relay_enabled: false,
                calling_enabled: false,
            }],
        };
        assert_ne!(tray.icon_pixmap()[0].data, idle[0].data);
        let items = tray.menu();
        let ksni::MenuItem::Standard(mirror) = &items[2] else {
            panic!("expected mirror screen menu item");
        };
        (mirror.activate)(&mut tray);
        assert_eq!(rx.try_recv(), Ok(Lifecycle::MirrorDesktop("sess-1".into())));
    }
}

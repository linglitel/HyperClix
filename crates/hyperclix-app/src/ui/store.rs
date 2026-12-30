//! Reactive GPUI entity store bridging `crate::actor` signals into native views.
pub use crate::actor::{
    AppSignal, CallCmd, ClipboardHistoryEntry, SessionView, StoreSnapshot, ToastKind, UiCommand,
    UpdateStatus,
};

use crate::{
    config::Config, i18n::Language, logs::LogReader, state::Environment,
    ui::util::decode_render_image,
};
use gpui::{Context, RenderImage};
use hyperclix_core::{AccountSummary, BleDevice, LanEndpoint};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle as TokioHandle, sync::mpsc};

#[derive(Clone, Debug, Default)]
pub struct QrState {
    pub open: bool,
    pub region: String,
    pub loading: bool,
    pub image: Option<Arc<RenderImage>>,
    pub expires_at: Option<Instant>,
    pub error: Option<String>,
}

/// Reactive GPUI entity holding the latest snapshot of `AppState` and UI-local discovery state.
pub struct AppStore {
    pub config: Config,
    pub account: Option<AccountSummary>,
    pub account_avatar: Option<Arc<RenderImage>>,
    pub sessions: Vec<SessionView>,
    pub selected_session_id: Option<String>,
    pub environment: Option<Environment>,
    pub checking_env: bool,
    pub scanning: bool,
    pub connecting_label: Option<String>,
    pub lan_devices: Vec<LanEndpoint>,
    pub ble_devices: Vec<BleDevice>,
    pub loading_apps_session: Option<String>,
    pub app_icons: HashMap<String, Arc<RenderImage>>,
    pub clipboard_history: Vec<ClipboardHistoryEntry>,
    pub qr: QrState,
    pub update_status: UpdateStatus,
    pub pending_toasts: Vec<(ToastKind, String)>,
    pub logs: LogReader,
    pub tokio: TokioHandle,
    tx: mpsc::UnboundedSender<UiCommand>,
}

impl AppStore {
    pub fn new(
        initial: StoreSnapshot,
        logs: LogReader,
        tokio: TokioHandle,
        tx: mpsc::UnboundedSender<UiCommand>,
    ) -> Self {
        Self {
            config: initial.config,
            account: initial.account,
            account_avatar: None,
            sessions: initial.sessions,
            selected_session_id: None,
            environment: None,
            checking_env: false,
            scanning: false,
            connecting_label: None,
            lan_devices: Vec::new(),
            ble_devices: Vec::new(),
            loading_apps_session: None,
            app_icons: HashMap::new(),
            clipboard_history: Vec::new(),
            qr: QrState {
                region: "cn".into(),
                ..QrState::default()
            },
            update_status: UpdateStatus::Idle,
            pending_toasts: Vec::new(),
            logs,
            tokio,
            tx,
        }
    }

    pub fn lang(&self) -> Language {
        self.config.language
    }

    /// Resolve a persisted OS adapter ID to its human-readable label when known.
    pub fn adapter_label<'a>(&'a self, id: &'a str) -> &'a str {
        self.environment
            .as_ref()
            .and_then(|env| env.adapters.iter().find(|a| a.id == id))
            .map(|a| a.name.as_str())
            .unwrap_or(id)
    }

    pub fn send(&self, cmd: UiCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn selected_session(&self) -> Option<&SessionView> {
        self.selected_session_id
            .as_deref()
            .and_then(|id| self.sessions.iter().find(|s| s.summary.session_id == id))
            .or_else(|| self.sessions.first())
    }

    pub fn select_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.selected_session_id = Some(session_id);
        cx.notify();
    }

    pub fn begin_scan(&mut self, cx: &mut Context<Self>) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        self.send(UiCommand::ScanDevices);
        cx.notify();
    }

    pub fn begin_env_check(&mut self, cx: &mut Context<Self>) {
        self.checking_env = true;
        self.send(UiCommand::RefreshEnvironment);
        cx.notify();
    }

    pub fn open_qr_login(&mut self, region: String, cx: &mut Context<Self>) {
        self.qr = QrState {
            open: true,
            region: region.clone(),
            loading: true,
            image: None,
            expires_at: None,
            error: None,
        };
        self.send(UiCommand::StartQrLogin { region });
        cx.notify();
    }

    pub fn close_qr_login(&mut self, cx: &mut Context<Self>) {
        self.qr.open = false;
        self.qr.loading = false;
        self.send(UiCommand::CancelQrLogin);
        cx.notify();
    }

    pub fn fetch_apps(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.loading_apps_session = Some(session_id.clone());
        self.send(UiCommand::FetchApps(session_id));
        cx.notify();
    }

    pub fn clear_clipboard_history(&mut self, cx: &mut Context<Self>) {
        self.clipboard_history.clear();
        cx.notify();
    }

    pub fn drain_toasts(&mut self) -> Vec<(ToastKind, String)> {
        std::mem::take(&mut self.pending_toasts)
    }

    pub fn apply_signal(&mut self, signal: AppSignal, cx: &mut Context<Self>) {
        match signal {
            AppSignal::Snapshot(snap) => {
                let prev_uid = self.account.as_ref().map(|a| a.user_id.clone());
                self.config = snap.config;
                self.account = snap.account;
                if self
                    .account
                    .as_ref()
                    .is_none_or(|acc| prev_uid.as_deref() != Some(acc.user_id.as_str()))
                {
                    self.account_avatar = None;
                }
                self.sessions = snap.sessions;
                if let Some(sel) = &self.selected_session_id
                    && !self.sessions.iter().any(|s| &s.summary.session_id == sel)
                {
                    self.selected_session_id =
                        self.sessions.first().map(|s| s.summary.session_id.clone());
                } else if self.selected_session_id.is_none() {
                    self.selected_session_id =
                        self.sessions.first().map(|s| s.summary.session_id.clone());
                }
                for session in &self.sessions {
                    for app in &session.apps {
                        if !app.icon.is_empty()
                            && !self.app_icons.contains_key(&app.package)
                            && let Some(img) = decode_render_image(&app.icon)
                        {
                            self.app_icons.insert(app.package.clone(), img);
                        }
                    }
                }
            }
            AppSignal::Environment(env) => {
                self.environment = Some(*env);
                self.checking_env = false;
            }
            AppSignal::ScanFinished { lan, ble, warning } => {
                self.lan_devices = lan;
                self.ble_devices = ble;
                self.scanning = false;
                if let Some(msg) = warning {
                    self.pending_toasts.push((ToastKind::Warning, msg));
                }
            }
            AppSignal::AppsLoaded { session_id, apps } => {
                if self.loading_apps_session.as_deref() == Some(session_id.as_str()) {
                    self.loading_apps_session = None;
                }
                for app in &apps {
                    if !app.icon.is_empty()
                        && !self.app_icons.contains_key(&app.package)
                        && let Some(img) = decode_render_image(&app.icon)
                    {
                        self.app_icons.insert(app.package.clone(), img);
                    }
                }
                if let Some(s) = self
                    .sessions
                    .iter_mut()
                    .find(|s| s.summary.session_id == session_id)
                {
                    s.apps = apps;
                }
            }
            AppSignal::Connecting(label) => {
                self.connecting_label = label;
            }
            AppSignal::QrReady {
                region,
                png_bytes,
                expires_in_secs,
            } => {
                self.qr.region = region;
                self.qr.loading = false;
                self.qr.error = None;
                self.qr.image = decode_render_image(&png_bytes);
                self.qr.expires_at = Some(Instant::now() + Duration::from_secs(expires_in_secs));
            }
            AppSignal::QrError(err) => {
                self.qr.loading = false;
                self.qr.error = Some(err);
            }
            AppSignal::QrCompleted { account } => {
                self.qr.open = false;
                self.qr.loading = false;
                self.qr.image = None;
                let msg = self
                    .lang()
                    .format("app.toast.loginSucceeded", &[("account", &account)]);
                self.pending_toasts.push((ToastKind::Success, msg));
            }
            AppSignal::AccountAvatar { user_id, bytes } => {
                if self
                    .account
                    .as_ref()
                    .is_some_and(|acc| acc.user_id == user_id)
                {
                    let decode = cx
                        .background_executor()
                        .spawn(async move { decode_render_image(&bytes) });
                    cx.spawn(async move |weak, cx| {
                        let Some(img) = decode.await else {
                            return;
                        };
                        let _ = weak.update(cx, |this, cx| {
                            if this
                                .account
                                .as_ref()
                                .is_some_and(|acc| acc.user_id == user_id)
                            {
                                this.account_avatar = Some(img);
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }
            AppSignal::ClipboardHistory(entry) => {
                self.clipboard_history.insert(0, entry);
                self.clipboard_history.truncate(50);
            }
            AppSignal::Toast(kind, msg) => {
                self.pending_toasts.push((kind, msg));
            }
            AppSignal::UpdateStatus(status) => {
                self.update_status = status;
            }
            AppSignal::OpenMainWindow
            | AppSignal::OpenViewer { .. }
            | AppSignal::CallUpdated { .. }
            | AppSignal::Quit => {}
        }
        cx.notify();
    }
}

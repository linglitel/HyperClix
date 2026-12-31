//! Layer 2 application actor owning `AppState`, background discovery/profile tasks, and signals.
use crate::{
    Lifecycle,
    config::{self, Config, SavedDevice, WindowSize},
    media::MediaSession,
    notify,
    state::{AppState, Environment, Event, Peer, device_display_name, probe_environment},
};
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hyperclix_core::{
    AccountSummary, AppOptions, BleDevice, CallSnapshot, CameraOptions, ClipboardContent,
    CoreEvent, LanEndpoint, LinkKind, PhoneApp, QrLogin, RefreshedProfile, RelayApp, RelayContent,
    SessionState, SessionSummary, TransferDirection, TransferEvent, paths, transport::discovery,
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};

const SCAN_DURATION: Duration = Duration::from_secs(4);
const REPO_RELEASES_API: &str =
    "https://api.github.com/repos/ZeroFormStudio/HyperClix/releases/latest";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallCmd {
    Answer,
    Reject,
    Hangup,
    Silence,
    SetMicMuted(bool),
    SetHold(bool),
    TransferToPhone,
}

#[derive(Clone, Debug)]
pub struct ActiveTransfer {
    pub task_id: String,
    pub direction: TransferDirection,
    pub event: TransferEvent,
}

#[derive(Clone, Debug)]
pub struct SessionView {
    pub summary: SessionSummary,
    pub connected: bool,
    pub clipboard_enabled: bool,
    pub relay_enabled: bool,
    pub calling_enabled: bool,
    pub relay_app: Option<RelayApp>,
    pub relay_content: Option<RelayContent>,
    pub call: Option<CallSnapshot>,
    pub apps: Vec<PhoneApp>,
    pub transfers: Vec<ActiveTransfer>,
    pub last_transfer: Option<(TransferDirection, TransferEvent)>,
}

impl SessionView {
    pub fn name(&self) -> String {
        device_display_name(&self.summary)
    }

    pub fn is_ip_link(&self) -> bool {
        self.summary.link_kind != LinkKind::Ble
    }

    pub fn is_upgrading(&self) -> bool {
        self.summary.state == SessionState::Upgrading
    }

    pub fn can_upgrade_p2p(&self) -> bool {
        self.summary.link_kind != LinkKind::Direct
    }

    pub fn upgrade_p2p_disabled(&self, has_wifi: bool) -> bool {
        !has_wifi || !self.connected || self.is_upgrading()
    }
}

#[derive(Clone, Debug)]
pub struct ClipboardHistoryEntry {
    pub id: u64,
    pub incoming: bool,
    pub device_name: String,
    pub content: ClipboardContent,
    pub timestamp: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    NoRelease,
    Available {
        version: String,
        url: String,
    },
    Failed(String),
}

pub struct StoreSnapshot {
    pub config: Config,
    pub account: Option<AccountSummary>,
    pub sessions: Vec<SessionView>,
}

pub enum AppSignal {
    Snapshot(Box<StoreSnapshot>),
    Environment(Box<Environment>),
    ScanFinished {
        lan: Vec<LanEndpoint>,
        ble: Vec<BleDevice>,
        warning: Option<String>,
    },
    AppsLoaded {
        session_id: String,
        apps: Vec<PhoneApp>,
    },
    Connecting(Option<String>),
    QrReady {
        region: String,
        png_bytes: Vec<u8>,
        expires_in_secs: u64,
    },
    QrError(String),
    QrCompleted {
        account: String,
    },
    AccountAvatar {
        user_id: String,
        bytes: Vec<u8>,
    },
    ClipboardHistory(ClipboardHistoryEntry),
    OpenMainWindow,
    OpenViewer {
        session_id: String,
        title: String,
        package: Option<String>,
        media: MediaSession,
    },
    CallUpdated {
        session_id: String,
        device_name: String,
        call: Option<CallSnapshot>,
    },
    Toast(ToastKind, String),
    UpdateStatus(UpdateStatus),
    Quit,
}

pub enum UiCommand {
    SaveConfig(Box<Config>),
    SetAutostart(bool),
    RefreshEnvironment,
    StartQrLogin {
        region: String,
    },
    CancelQrLogin,
    RefreshCertificate,
    RemoveAccount,
    ScanDevices,
    Connect {
        peer: Peer,
        ble_address: Option<String>,
        device_type: u32,
        name: String,
    },
    CancelConnect,
    ReconnectSaved(SavedDevice),
    SetRinging {
        session_id: String,
        enabled: bool,
    },
    UpgradeP2p(String),
    Disconnect(String),
    FetchApps(String),
    OpenDesktop(String),
    OpenApp {
        session_id: String,
        package: String,
        title: String,
        prefer_phone_ime: bool,
    },
    OpenCamera {
        session_id: String,
        options: CameraOptions,
        virtual_camera: Option<String>,
    },
    CloseMedia {
        session_id: String,
        media_id: String,
    },
    SendFiles {
        session_id: String,
        paths: Vec<PathBuf>,
    },
    CancelTransfer {
        session_id: String,
        task_id: String,
    },
    OpenReceivedDir,
    OpenLogsDir,
    OpenUrl(String),
    SetClipboard {
        session_id: String,
        enabled: bool,
    },
    PublishClipboard {
        session_id: Option<String>,
        text: String,
    },
    SetRelay {
        session_id: String,
        enabled: bool,
    },
    OpenRelay {
        session_id: String,
    },
    SetCalling {
        session_id: String,
        enabled: bool,
    },
    CallAction {
        session_id: String,
        action: CallCmd,
    },
    SaveAppWindowSize {
        package: String,
        size: WindowSize,
    },
    CheckUpdates,
    Shutdown,
}

pub fn build_snapshot(app: &AppState) -> StoreSnapshot {
    let mut sessions: Vec<SessionView> = app
        .sessions()
        .values()
        .map(|c| {
            let mut transfers: Vec<ActiveTransfer> = c
                .transfers
                .iter()
                .filter_map(|(task_id, task)| {
                    let direction = c
                        .transfer_directions
                        .get(task_id)
                        .copied()
                        .unwrap_or(TransferDirection::Send);
                    let event = task.state();
                    // Hide the always-on idle background receive listener until a transfer begins.
                    if direction == TransferDirection::Receive
                        && matches!(
                            event,
                            TransferEvent::Preparing | TransferEvent::WaitingForIncoming
                        )
                    {
                        return None;
                    }
                    Some(ActiveTransfer {
                        task_id: task_id.clone(),
                        direction,
                        event,
                    })
                })
                .collect();
            transfers.sort_by(|a, b| a.task_id.cmp(&b.task_id));
            SessionView {
                summary: c.summary(),
                connected: c.is_connected(),
                clipboard_enabled: c.clipboard_enabled(),
                relay_enabled: c.relay_enabled(),
                calling_enabled: c.calling_enabled(),
                relay_app: c.relay_app(),
                relay_content: c.relay_content(),
                call: c.call_snapshot(),
                apps: c.apps.clone(),
                transfers,
                last_transfer: c.last_transfer.clone(),
            }
        })
        .collect();
    sessions.sort_by(|a, b| a.summary.session_id.cmp(&b.summary.session_id));
    StoreSnapshot {
        config: app.config().clone(),
        account: app.account(),
        sessions,
    }
}

enum InternalEvent {
    QrFinished(Result<hyperclix_core::account::Credentials>),
    ProfileLoaded {
        user_id: String,
        profile: RefreshedProfile,
    },
    AutoReconnectReady {
        lan: Vec<LanEndpoint>,
        ble: Vec<BleDevice>,
    },
}

/// Single Tokio background actor owning `AppState` and pushing signals into GPUI.
pub async fn run_actor(
    mut app: AppState,
    mut cmds: mpsc::UnboundedReceiver<UiCommand>,
    signals: async_channel::Sender<AppSignal>,
) {
    let (int_tx, mut int_rx) = mpsc::unbounded_channel::<InternalEvent>();
    let mut qr_task: Option<JoinHandle<()>> = None;
    let mut next_clip_id = 1u64;
    let connect_cancel = Arc::new(Notify::new());

    // Initial environment probe, account profile refresh & optional startup auto-reconnect.
    spawn_env_probe(&app, &signals);
    if let Some(acc) = app.account() {
        spawn_profile_fetch(acc, int_tx.clone(), signals.clone());
    }
    if app.config().auto_connect
        && app.account().is_some()
        && app.config().saved_devices.iter().any(|d| d.auto_connect)
    {
        spawn_startup_discovery(&app, int_tx.clone());
    }

    let emit = |app: &AppState| {
        let _ = signals.try_send(AppSignal::Snapshot(Box::new(build_snapshot(app))));
    };

    loop {
        tokio::select! {
            Some(internal) = int_rx.recv() => {
                match internal {
                    InternalEvent::QrFinished(Ok(creds)) => {
                        qr_task = None;
                        match app.finish_login(creds).await {
                            Ok(()) => {
                                let acc = app.account();
                                let name = acc
                                    .as_ref()
                                    .and_then(|a| a.nickname.clone())
                                    .or_else(|| acc.as_ref().map(|a| a.user_id.clone()))
                                    .unwrap_or_default();
                                emit(&app);
                                if let Some(acc) = acc {
                                    spawn_profile_fetch(acc, int_tx.clone(), signals.clone());
                                }
                                let _ = signals.try_send(AppSignal::QrCompleted { account: name });
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::QrError(format!("{err:#}")));
                            }
                        }
                    }
                    InternalEvent::QrFinished(Err(err)) => {
                        qr_task = None;
                        let _ = signals.try_send(AppSignal::QrError(format!("{err:#}")));
                    }
                    InternalEvent::ProfileLoaded { user_id, profile } => {
                        app.set_account_profile(&user_id, profile.nickname, profile.avatar_path);
                        emit(&app);
                        if let Some(bytes) = profile.avatar_bytes {
                            let _ = signals.try_send(AppSignal::AccountAvatar { user_id, bytes });
                        }
                    }
                    InternalEvent::AutoReconnectReady { lan, ble } => {
                        let targets: Vec<SavedDevice> = app
                            .config()
                            .saved_devices
                            .iter()
                            .filter(|d| d.auto_connect)
                            .cloned()
                            .collect();
                        for saved in targets {
                            if let Some(peer) = match_saved_peer(&saved, &lan, &ble, app.config()) {
                                let _ = signals.try_send(AppSignal::Connecting(Some(saved.name.clone())));
                                match app.connect(peer).await {
                                    Ok(_) => {
                                        let _ = signals.try_send(AppSignal::Connecting(None));
                                        emit(&app);
                                    }
                                    Err(err) => {
                                        let _ = signals.try_send(AppSignal::Connecting(None));
                                        let msg = app.config().language.format(
                                            "app.toast.reconnectFailed",
                                            &[("error", &err.to_string())],
                                        );
                                        let _ = signals.try_send(AppSignal::Toast(ToastKind::Warning, msg));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Some(cmd) = cmds.recv() => {
                match cmd {
                    UiCommand::Shutdown => {
                        if let Some(t) = qr_task.take() {
                            t.abort();
                        }
                        break;
                    }
                    UiCommand::SaveConfig(next) => {
                        match app.settings(*next).await {
                            Ok(()) => {
                                emit(&app);
                                spawn_env_probe(&app, &signals);
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                                emit(&app);
                            }
                        }
                    }
                    UiCommand::SetAutostart(enabled) => {
                        match config::autostart(Some(enabled)).await {
                            Ok(_) => spawn_env_probe(&app, &signals),
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::RefreshEnvironment => {
                        spawn_env_probe(&app, &signals);
                    }
                    UiCommand::StartQrLogin { region } => {
                        if let Some(t) = qr_task.take() {
                            t.abort();
                        }
                        let lang_tag = app.config().language.tag().to_owned();
                        let sig = signals.clone();
                        let tx = int_tx.clone();
                        qr_task = Some(tokio::spawn(async move {
                            match QrLogin::begin(&region, &lang_tag).await {
                                Ok(qr) => {
                                    if let Some(png_bytes) = decode_data_url(&qr.info.image_data_url) {
                                        let _ = sig.try_send(AppSignal::QrReady {
                                            region: region.clone(),
                                            png_bytes,
                                            expires_in_secs: qr.info.expires_in_secs,
                                        });
                                        let res = qr.wait().await;
                                        let _ = tx.send(InternalEvent::QrFinished(res));
                                    } else {
                                        let _ = sig.try_send(AppSignal::QrError("invalid QR image payload".into()));
                                    }
                                }
                                Err(err) => {
                                    let _ = sig.try_send(AppSignal::QrError(format!("{err:#}")));
                                }
                            }
                        }));
                    }
                    UiCommand::CancelQrLogin => {
                        if let Some(t) = qr_task.take() {
                            t.abort();
                        }
                    }
                    UiCommand::RefreshCertificate => {
                        match app.refresh_certificate().await {
                            Ok(()) => {
                                emit(&app);
                                if let Some(acc) = app.account() {
                                    spawn_profile_fetch(acc, int_tx.clone(), signals.clone());
                                }
                                let msg = app.config().language.text("app.toast.certRefreshed").to_owned();
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Success, msg));
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::RemoveAccount => {
                        match app.remove_account().await {
                            Ok(()) => {
                                emit(&app);
                                let msg = app.config().language.text("app.toast.accountRemoved").to_owned();
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Info, msg));
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::ScanDevices => {
                        spawn_scan(&app, &signals);
                    }
                    UiCommand::CancelConnect => {
                        connect_cancel.notify_waiters();
                    }
                    UiCommand::Connect {
                        peer,
                        ble_address,
                        device_type,
                        name,
                    } => {
                        let _ = signals.try_send(AppSignal::Connecting(Some(name.clone())));
                        let res = tokio::select! {
                            r = app.connect(peer) => Some(r),
                            _ = connect_cancel.notified() => None,
                        };
                        let _ = signals.try_send(AppSignal::Connecting(None));
                        match res {
                            Some(Ok(session_id)) => {
                                remember_connected_device(&mut app, &session_id, ble_address, device_type, name).await;
                                emit(&app);
                            }
                            Some(Err(err)) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                                emit(&app);
                            }
                            None => {
                                let msg = app.config().language.text("app.toast.connectCancelled").to_owned();
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Info, msg));
                                emit(&app);
                            }
                        }
                    }
                    UiCommand::ReconnectSaved(saved) => {
                        let _ = signals.try_send(AppSignal::Connecting(Some(saved.name.clone())));
                        let (lan, ble) = run_discovery_once(&app).await;
                        if let Some(peer) = match_saved_peer(&saved, &lan, &ble, app.config()) {
                            match app.connect(peer).await {
                                Ok(_) => emit(&app),
                                Err(err) => {
                                    let msg = app.config().language.format(
                                        "app.toast.reconnectFailed",
                                        &[("error", &err.to_string())],
                                    );
                                    let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, msg));
                                }
                            }
                        } else {
                            let msg = app.config().language.format(
                                "app.toast.reconnectFailed",
                                &[("error", "device not found nearby")],
                            );
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Warning, msg));
                        }
                        let _ = signals.try_send(AppSignal::Connecting(None));
                    }
                    UiCommand::SetRinging { session_id, enabled } => {
                        if let Err(err) = app.set_ringing(&session_id, enabled).await {
                            tracing::warn!("ringer command failed: {err:#}");
                            let message = app.config().language.text("dashboard.ringFailed").to_owned();
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, message));
                        }
                    }
                    UiCommand::UpgradeP2p(session_id) => {
                        if let Err(err) = app.upgrade(&session_id).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app);
                    }
                    UiCommand::Disconnect(session_id) => {
                        if let Err(err) = app.disconnect(&session_id).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app);
                    }
                    UiCommand::FetchApps(session_id) => {
                        match app.fetch_apps(&session_id).await {
                            Ok(apps) => {
                                let _ = signals.try_send(AppSignal::AppsLoaded {
                                    session_id,
                                    apps: apps.to_vec(),
                                });
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::AppsLoaded {
                                    session_id,
                                    apps: Vec::new(),
                                });
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::OpenDesktop(session_id) => {
                        open_desktop_viewer(&mut app, session_id, false, &signals).await;
                    }
                    UiCommand::OpenApp {
                        session_id,
                        package,
                        title,
                        prefer_phone_ime,
                    } => {
                        let remembered = app.config().app_window_sizes.get(&package).copied();
                        let opts = AppOptions {
                            width: remembered.map(|s| s.width),
                            height: remembered.map(|s| s.height),
                            density: None,
                            prefer_phone_ime,
                        };
                        match app.open_app(&session_id, &package, opts, None).await {
                            Ok(media) => {
                                let _ = signals.try_send(AppSignal::OpenViewer {
                                    session_id,
                                    title,
                                    package: Some(package),
                                    media,
                                });
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::OpenCamera {
                        session_id,
                        options,
                        virtual_camera,
                    } => {
                        let title = app.config().language.text("viewer.phoneCamera").to_owned();
                        match app.open_camera(&session_id, options, virtual_camera).await {
                            Ok(media) => {
                                let _ = signals.try_send(AppSignal::OpenViewer {
                                    session_id,
                                    title,
                                    package: None,
                                    media,
                                });
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::CloseMedia { session_id, media_id } => {
                        let _ = app.close_media(&session_id, &media_id).await;
                    }
                    UiCommand::SendFiles { session_id, paths } => {
                        if let Err(err) = app.transfer(&session_id, Some(paths)) {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        } else {
                            let msg = app.config().language.text("app.toast.sentToPhone").to_owned();
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Info, msg));
                            emit(&app);
                        }
                    }
                    UiCommand::CancelTransfer { session_id, task_id } => {
                        app.cancel_transfer(&session_id, &task_id);
                        emit(&app);
                    }
                    UiCommand::OpenReceivedDir => {
                        if let Ok(path) = app.config().received_path() {
                            let _ = tokio::fs::create_dir_all(&path).await;
                            if let Err(err) = notify::open_path(path).await {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::OpenLogsDir => {
                        let path = paths::logs_dir();
                        let _ = tokio::fs::create_dir_all(&path).await;
                        if let Err(err) = notify::open_path(path).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    UiCommand::OpenUrl(url) => {
                        if let Err(err) = notify::open_url(&url).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    UiCommand::SetClipboard { session_id, enabled } => {
                        if let Err(err) = app.set_clipboard(&session_id, enabled).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app);
                    }
                    UiCommand::PublishClipboard { session_id, text } => {
                        let content = ClipboardContent {
                            text: Some(text),
                            html: None,
                            files: Vec::new(),
                        };
                        let targets: Vec<(String, String)> = match session_id {
                            Some(id) => app
                                .connection(&id)
                                .ok()
                                .map(|c| vec![(id, device_display_name(&c.summary()))])
                                .unwrap_or_default(),
                            None => app
                                .sessions()
                                .iter()
                                .filter(|(_, c)| c.clipboard_enabled())
                                .map(|(id, c)| (id.clone(), device_display_name(&c.summary())))
                                .collect(),
                        };
                        let mut sent = false;
                        for (id, name) in targets {
                            match app.publish(&id, &content).await {
                                Ok(()) => {
                                    sent = true;
                                    let _ = signals.try_send(AppSignal::ClipboardHistory(
                                        ClipboardHistoryEntry {
                                            id: next_clip_id,
                                            incoming: false,
                                            device_name: name,
                                            content: content.clone(),
                                            timestamp: short_time_label(),
                                        },
                                    ));
                                    next_clip_id += 1;
                                }
                                Err(err) => {
                                    let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                                }
                            }
                        }
                        if sent {
                            let msg = app.config().language.text("app.toast.sentToPhone").to_owned();
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Success, msg));
                        }
                    }
                    UiCommand::SetRelay { session_id, enabled } => {
                        if let Err(err) = app.set_relay(&session_id, enabled).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app);
                    }
                    UiCommand::OpenRelay { session_id } => {
                        let title = app
                            .connection(&session_id)
                            .ok()
                            .and_then(|c| c.relay_app())
                            .map(|a| a.name)
                            .unwrap_or_else(|| app.config().language.text("dashboard.appRelay").to_owned());
                        let pkg = app
                            .connection(&session_id)
                            .ok()
                            .and_then(|c| c.relay_app())
                            .map(|a| a.package);
                        match app.open_relay(&session_id).await {
                            Ok(Some(media)) => {
                                let _ = signals.try_send(AppSignal::OpenViewer {
                                    session_id,
                                    title,
                                    package: pkg,
                                    media,
                                });
                            }
                            Ok(None) => {
                                let msg = app
                                    .config()
                                    .language
                                    .format("app.toast.openedTarget", &[("target", &title)]);
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Success, msg));
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::SetCalling { session_id, enabled } => {
                        if let Err(err) = app.set_calling(&session_id, enabled).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app);
                    }
                    UiCommand::CallAction { session_id, action } => {
                        if let Ok(conn) = app.connection(&session_id)
                            && let Ok(ctrl) = conn.calling()
                        {
                            let ctrl = ctrl.clone();
                            let res = match action {
                                CallCmd::Answer => ctrl.answer().await,
                                CallCmd::Reject => ctrl.reject().await,
                                CallCmd::Hangup => ctrl.hangup().await,
                                CallCmd::Silence => ctrl.silence().await,
                                CallCmd::SetMicMuted(m) => {
                                    ctrl.set_mic_muted(m);
                                    Ok(())
                                }
                                CallCmd::SetHold(true) => ctrl.hold().await,
                                CallCmd::SetHold(false) => ctrl.unhold().await,
                                CallCmd::TransferToPhone => ctrl.transfer_to_phone().await,
                            };
                            if let Err(err) = res {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                            let device_name = app
                                .connection(&session_id)
                                .map(|c| device_display_name(&c.summary()))
                                .unwrap_or_default();
                            let _ = signals.try_send(AppSignal::CallUpdated {
                                session_id,
                                device_name,
                                call: ctrl.current(),
                            });
                            emit(&app);
                        }
                    }
                    UiCommand::SaveAppWindowSize { package, size } => {
                        let mut next = app.config().clone();
                        next.app_window_sizes
                            .insert(package, WindowSize::normalized(size.width, size.height));
                        if app.settings(next).await.is_ok() {
                            emit(&app);
                        }
                    }
                    UiCommand::CheckUpdates => {
                        let _ = signals.try_send(AppSignal::UpdateStatus(UpdateStatus::Checking));
                        let sig = signals.clone();
                        tokio::spawn(async move {
                            let status = check_github_release().await;
                            let _ = sig.try_send(AppSignal::UpdateStatus(status));
                        });
                    }
                }
            }
            event = app.next_event() => {
                // Capture UI-relevant observations before AppState::handle consumes the event.
                let mut auto_mirror: Option<(String, bool)> = None;
                let mut call_session: Option<String> = None;
                let mut disconnected_name: Option<String> = None;
                let mut transfer_done = false;
                match &event {
                    Event::Core(Ok(CoreEvent::ClipboardReceived { session_id, content })) => {
                        let device_name = app
                            .connection(session_id)
                            .map(|c| device_display_name(&c.summary()))
                            .unwrap_or_else(|_| session_id.clone());
                        let _ = signals.try_send(AppSignal::ClipboardHistory(
                            ClipboardHistoryEntry {
                                id: next_clip_id,
                                incoming: true,
                                device_name,
                                content: content.clone(),
                                timestamp: short_time_label(),
                            },
                        ));
                        next_clip_id += 1;
                    }
                    Event::Clipboard(Ok(content)) => {
                        let active_names: Vec<String> = app
                            .sessions()
                            .values()
                            .filter(|c| c.clipboard_enabled())
                            .map(|c| device_display_name(&c.summary()))
                            .collect();
                        if !active_names.is_empty() {
                            let _ = signals.try_send(AppSignal::ClipboardHistory(
                                ClipboardHistoryEntry {
                                    id: next_clip_id,
                                    incoming: false,
                                    device_name: active_names.join(", "),
                                    content: content.clone(),
                                    timestamp: short_time_label(),
                                },
                            ));
                            next_clip_id += 1;
                        }
                    }
                    Event::Core(Ok(CoreEvent::RelayScreenRequested {
                        session_id,
                        attach,
                        ..
                    })) => {
                        if app.config().auto_mirror {
                            auto_mirror = Some((session_id.clone(), *attach));
                        }
                    }
                    Event::Core(Ok(CoreEvent::CallUpdated { session_id, .. })) => {
                        call_session = Some(session_id.clone());
                    }
                    Event::Core(Ok(CoreEvent::Disconnected { session_id, .. })) => {
                        disconnected_name = app
                            .connection(session_id)
                            .ok()
                            .map(|c| device_display_name(&c.summary()));
                    }
                    Event::Core(Ok(CoreEvent::TransferUpdated { event: TransferEvent::Complete(_), .. })) => {
                        transfer_done = true;
                    }
                    _ => {}
                }

                match app.handle(event).await {
                    Ok(Some(Lifecycle::Open)) => {
                        let _ = signals.try_send(AppSignal::OpenMainWindow);
                    }
                    Ok(Some(Lifecycle::Quit)) => {
                        let _ = signals.try_send(AppSignal::Quit);
                        break;
                    }
                    Ok(Some(Lifecycle::OpenReceivedDir)) => {
                        if let Ok(path) = app.config().received_path() {
                            let _ = tokio::fs::create_dir_all(&path).await;
                            let _ = notify::open_path(path).await;
                        }
                    }
                    Ok(Some(Lifecycle::MirrorDesktop(session_id))) => {
                        open_desktop_viewer(&mut app, session_id, false, &signals).await;
                    }
                    Ok(Some(Lifecycle::ToggleClipboard(session_id, on))) => {
                        if let Err(err) = app.set_clipboard(&session_id, on).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    Ok(Some(Lifecycle::ToggleRelay(session_id, on))) => {
                        if let Err(err) = app.set_relay(&session_id, on).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    Ok(Some(Lifecycle::ToggleCalling(session_id, on))) => {
                        if let Err(err) = app.set_calling(&session_id, on).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    Ok(Some(Lifecycle::Disconnect(session_id))) => {
                        let _ = app.disconnect(&session_id).await;
                    }
                    Ok(Some(Lifecycle::DisconnectAll)) => {
                        app.disconnect_all_sessions().await;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!("desktop action failed: {err:#}");
                    }
                }

                if let Some((session_id, attach)) = auto_mirror {
                    open_desktop_viewer(&mut app, session_id, attach, &signals).await;
                }

                if let Some(session_id) = call_session {
                    let (device_name, call) = app
                        .connection(&session_id)
                        .ok()
                        .map(|c| (device_display_name(&c.summary()), c.call_snapshot()))
                        .unwrap_or_default();
                    let _ = signals.try_send(AppSignal::CallUpdated {
                        session_id,
                        device_name,
                        call,
                    });
                }

                if let Some(name) = disconnected_name {
                    let msg = app
                        .config()
                        .language
                        .format("app.disconnectedPrompt", &[("name", &name)]);
                    let _ = signals.try_send(AppSignal::Toast(ToastKind::Warning, msg));
                }

                if transfer_done {
                    let msg = app
                        .config()
                        .language
                        .text("app.toast.transferComplete")
                        .to_owned();
                    let _ = signals.try_send(AppSignal::Toast(ToastKind::Success, msg));
                }

                emit(&app);
            }
        }
    }

    app.shutdown().await;
}

async fn open_desktop_viewer(
    app: &mut AppState,
    session_id: String,
    attach: bool,
    signals: &async_channel::Sender<AppSignal>,
) {
    let title = app
        .connection(&session_id)
        .map(|c| device_display_name(&c.summary()))
        .unwrap_or_else(|_| app.config().language.text("viewer.phoneDesktop").to_owned());
    let opened = if attach {
        app.attach_screen(&session_id, None).await
    } else {
        app.open_desktop(&session_id, None).await
    };
    match opened {
        Ok(media) => {
            let _ = signals.try_send(AppSignal::OpenViewer {
                session_id,
                title,
                package: None,
                media,
            });
        }
        Err(err) => {
            if attach {
                tracing::warn!(attach, "auto-open mirror failed: {err:#}");
            }
            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
        }
    }
}

async fn remember_connected_device(
    app: &mut AppState,
    session_id: &str,
    ble_address: Option<String>,
    device_type: u32,
    fallback_name: String,
) {
    let Ok(conn) = app.connection(session_id) else {
        return;
    };
    let summary = conn.summary();
    let id = if !summary.device_id.is_empty() {
        summary.device_id.clone()
    } else if let Some(addr) = summary.ble_address.as_ref().or(ble_address.as_ref()) {
        addr.clone()
    } else {
        return;
    };
    let name = {
        let n = device_display_name(&summary);
        if n == summary.session_id {
            fallback_name
        } else {
            n
        }
    };
    let mut next = app.config().clone();
    next.upsert_saved_device(SavedDevice {
        id,
        name,
        ble_address: summary.ble_address.or(ble_address),
        device_type: if summary.device_type != 0 {
            summary.device_type
        } else {
            device_type
        },
        auto_connect: false,
    });
    let _ = app.settings(next).await;
}

/// Load any cached avatar off the UI thread first, then refresh public profile from the cloud.
fn spawn_profile_fetch(
    acc: AccountSummary,
    tx: mpsc::UnboundedSender<InternalEvent>,
    signals: async_channel::Sender<AppSignal>,
) {
    tokio::spawn(async move {
        if let Some(path) = acc.avatar_path.as_deref()
            && let Ok(bytes) = tokio::fs::read(path).await
            && !bytes.is_empty()
        {
            let _ = signals.try_send(AppSignal::AccountAvatar {
                user_id: acc.user_id.clone(),
                bytes,
            });
        }
        let dir = PathBuf::from(&acc.directory);
        match hyperclix_core::account::refresh_profile(&acc.user_id, &dir).await {
            Ok(profile) => {
                if profile.nickname.is_some() || profile.avatar_bytes.is_some() {
                    let _ = tx.send(InternalEvent::ProfileLoaded {
                        user_id: acc.user_id,
                        profile,
                    });
                }
            }
            Err(err) => {
                tracing::debug!("account profile refresh skipped: {err:#}");
            }
        }
    });
}

fn spawn_env_probe(app: &AppState, signals: &async_channel::Sender<AppSignal>) {
    let lan_id = app.config().lan_adapter_id.clone();
    let wifi_id = app.config().wifi_adapter_id.clone();
    let tray = app.tray_available();
    let notifications = app.notifications_available();
    let sig = signals.clone();
    tokio::spawn(async move {
        if let Ok(env) = probe_environment(lan_id, wifi_id, tray, notifications).await {
            let _ = sig.try_send(AppSignal::Environment(Box::new(env)));
        }
    });
}

async fn discover_all(
    lan_id: Option<String>,
    ble_filter: Option<[u8; 2]>,
) -> (Result<Vec<LanEndpoint>>, Result<Vec<BleDevice>>) {
    let lan_fut = async {
        match lan_id {
            Some(id) => discovery::discover_lan(&id, SCAN_DURATION, ble_filter).await,
            None => Ok(Vec::new()),
        }
    };
    let ble_fut = async {
        match ble_filter {
            Some(filter) => discovery::scan_ble(SCAN_DURATION, filter).await,
            None => Ok(Vec::new()),
        }
    };
    tokio::join!(lan_fut, ble_fut)
}

fn spawn_scan(app: &AppState, signals: &async_channel::Sender<AppSignal>) {
    let lan_id = app.config().lan_adapter_id.clone();
    let ble_filter = app.ble_filter();
    let sig = signals.clone();
    tokio::spawn(async move {
        let (lan_res, ble_res) = discover_all(lan_id, ble_filter).await;
        let mut warnings = Vec::new();
        let lan = lan_res.unwrap_or_else(|e| {
            warnings.push(format!("LAN: {e}"));
            Vec::new()
        });
        let ble = ble_res.unwrap_or_else(|e| {
            warnings.push(format!("BLE: {e}"));
            Vec::new()
        });
        let warning = (!warnings.is_empty()).then(|| warnings.join(" · "));
        let _ = sig.try_send(AppSignal::ScanFinished { lan, ble, warning });
    });
}

fn spawn_startup_discovery(app: &AppState, tx: mpsc::UnboundedSender<InternalEvent>) {
    let lan_id = app.config().lan_adapter_id.clone();
    let ble_filter = app.ble_filter();
    tokio::spawn(async move {
        let (lan, ble) = discover_all(lan_id, ble_filter).await;
        let _ = tx.send(InternalEvent::AutoReconnectReady {
            lan: lan.unwrap_or_default(),
            ble: ble.unwrap_or_default(),
        });
    });
}

async fn run_discovery_once(app: &AppState) -> (Vec<LanEndpoint>, Vec<BleDevice>) {
    let (lan, ble) = discover_all(app.config().lan_adapter_id.clone(), app.ble_filter()).await;
    (lan.unwrap_or_default(), ble.unwrap_or_default())
}

fn match_saved_peer(
    saved: &SavedDevice,
    lan: &[LanEndpoint],
    ble: &[BleDevice],
    cfg: &Config,
) -> Option<Peer> {
    if cfg.lan_adapter_id.is_some()
        && let Some(ep) = lan
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(&saved.name))
    {
        return Some(Peer::Lan(ep.clone()));
    }
    let dev = ble.iter().find(|b| {
        saved
            .ble_address
            .as_deref()
            .is_some_and(|addr| addr.eq_ignore_ascii_case(&b.address))
            || b.name.eq_ignore_ascii_case(&saved.name)
    })?;
    if cfg.lan_adapter_id.is_some() {
        Some(Peer::BleToLan(dev.clone()))
    } else if cfg.wifi_adapter_id.is_some() {
        Some(Peer::BleToDirect(dev.clone()))
    } else {
        Some(Peer::Ble(dev.clone()))
    }
}

/// Decode a `data:image/...;base64,...` URL into raw bytes.
fn decode_data_url(data_url: &str) -> Option<Vec<u8>> {
    let (_, b64) = data_url.split_once(",")?;
    STANDARD.decode(b64.trim()).ok()
}

/// Current UTC HH:MM:SS timestamp using only std (zero extra time crate).
fn short_time_label() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02} UTC")
}

async fn check_github_release() -> UpdateStatus {
    let client = match reqwest::Client::builder()
        .user_agent(format!("HyperClix/{}", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => return UpdateStatus::Failed(e.to_string()),
    };
    let resp = match client.get(REPO_RELEASES_API).send().await {
        Ok(r) => r,
        Err(e) => return UpdateStatus::Failed(e.to_string()),
    };
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return UpdateStatus::NoRelease;
    }
    if !resp.status().is_success() {
        return UpdateStatus::Failed(format!("HTTP {}", resp.status()));
    }
    let json: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return UpdateStatus::Failed(e.to_string()),
    };
    let Some(tag) = json["tag_name"].as_str() else {
        return UpdateStatus::NoRelease;
    };
    let latest = tag.trim_start_matches('v');
    let current = env!("CARGO_PKG_VERSION");
    if is_newer_version(latest, current) {
        let url = json["html_url"]
            .as_str()
            .unwrap_or("https://github.com/ZeroFormStudio/HyperClix/releases")
            .to_owned();
        UpdateStatus::Available {
            version: latest.to_owned(),
            url,
        }
    } else {
        UpdateStatus::UpToDate
    }
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    let parse = |v: &str| -> (u64, u64, u64, bool) {
        let (core, pre) = match v.split_once('-') {
            Some((c, _)) => (c, true),
            None => (v, false),
        };
        let mut parts = core.split('.').filter_map(|p| p.parse::<u64>().ok());
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            !pre,
        )
    };
    parse(latest) > parse(current)
}

#[cfg(test)]
mod tests {
    use super::is_newer_version;

    #[test]
    fn compares_semver_and_prerelease_versions() {
        assert!(is_newer_version("2.0.0", "2.0.0-alpha.1"));
        assert!(is_newer_version("2.1.0", "2.0.9"));
        assert!(!is_newer_version("2.0.0-alpha.1", "2.0.0"));
        assert!(!is_newer_version("2.0.0", "2.0.0"));
    }
}

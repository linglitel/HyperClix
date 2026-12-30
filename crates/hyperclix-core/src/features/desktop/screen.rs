//! Mirror desktop and independent Android app screen lifecycle + audio focus tracking.
use super::{AppOptions, AudioFocus, ScreenConfig, ScreenEvent};
use crate::{
    net::NetBindTarget,
    session::{Channel, ChannelEvent, Session},
    transport::link::LinkKind,
};
use anyhow::{Context, Result, bail, ensure};
use hyperclix_proto::messages::mirror::{
    AudioFocusMsg, FrameDecoder, ScreenCommand, ScreenUpdate, TYPE_AUDIO_FOCUS, TYPE_SCREEN,
    audio_focus_sync, screen_ack,
};
use prost::Message as _;
use std::{
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, broadcast, watch};

pub(super) struct ScreenInner {
    pub(super) session: Session,
    pub(super) channel: Channel,
    pub(super) package: Option<String>,
    config: watch::Receiver<ScreenConfig>,
    events: broadcast::Sender<ScreenEvent>,
    audio_focus: Arc<Mutex<Option<AudioFocus>>>,
    stopped: AtomicBool,
    stop: Arc<Notify>,
}

impl Drop for ScreenInner {
    fn drop(&mut self) {
        self.stop.notify_one();
    }
}

/// Live handle to a mirrored phone desktop or independent app virtual display.
#[derive(Clone)]
pub struct Screen {
    pub(super) inner: Arc<ScreenInner>,
}

impl Screen {
    pub async fn open_desktop(session: &Session) -> Result<Self> {
        Self::open(session, None, AppOptions::default(), false).await
    }

    pub async fn attach(session: &Session) -> Result<Self> {
        Self::open(session, None, AppOptions::default(), true).await
    }

    pub async fn open_app(session: &Session, package: &str, opts: AppOptions) -> Result<Self> {
        ensure!(!package.is_empty(), "app package name cannot be empty");
        ensure!(
            opts.width.is_some() == opts.height.is_some(),
            "specify both width and height or leave both empty"
        );
        ensure!(
            opts.width != Some(0) && opts.height != Some(0) && opts.density != Some(0),
            "custom dimensions and density must be > 0"
        );
        Self::open(session, Some(package.to_owned()), opts, false).await
    }

    async fn open(
        session: &Session,
        package: Option<String>,
        opts: AppOptions,
        attach: bool,
    ) -> Result<Self> {
        let channel = session.open_cast().await?;
        let incoming = channel.subscribe();
        let init = ScreenConfig {
            phone_ip: channel.peer_ip(),
            screen_id: 0,
            session_id: 0,
            port: 0,
            width: 0,
            height: 0,
            real_width: 0,
            real_height: 0,
            landscape: false,
            app_name: String::new(),
            configuration: 0,
            support_max: 0,
            supports_volume: false,
            volume_value: 0,
        };
        let (cfg_tx, cfg_rx) = watch::channel(init);
        let (events, _) = broadcast::channel(128);
        let audio_focus = Arc::new(Mutex::new(None));
        let stop = Arc::new(Notify::new());
        let screen = Self {
            inner: Arc::new(ScreenInner {
                session: session.clone(),
                channel: channel.clone(),
                package: package.clone(),
                config: cfg_rx.clone(),
                events: events.clone(),
                audio_focus: audio_focus.clone(),
                stopped: AtomicBool::new(false),
                stop: stop.clone(),
            }),
        };
        tokio::spawn(reader_loop(
            channel.clone(),
            incoming,
            stop,
            attach,
            package.clone(),
            audio_focus,
            cfg_tx,
            events,
        ));
        if !attach {
            let cmd = match &package {
                Some(pkg) => ScreenCommand::App {
                    package: pkg.clone(),
                    width: opts.width.unwrap_or(0),
                    height: opts.height.unwrap_or(0),
                    density: opts.density.unwrap_or(0),
                    screen_id: 0,
                    resize: false,
                    prefer_phone_ime: opts.prefer_phone_ime,
                },
                None => ScreenCommand::Desktop,
            };
            if let Err(err) = channel.send(&cmd.encode()).await {
                let _ = screen.close().await;
                return Err(err);
            }
        }
        let mut ready = cfg_rx;
        let res = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                {
                    let c = ready.borrow();
                    match c.configuration {
                        3 => bail!("phone ended screen"),
                        7 if c.support_max != 0 => {
                            bail!("phone mirror limit reached (max {})", c.support_max)
                        }
                        7 => bail!("phone mirror limit reached"),
                        _ if c.port != 0 => return Ok(()),
                        _ => {}
                    }
                }
                ready
                    .changed()
                    .await
                    .context("screen configuration stream closed")?;
            }
        })
        .await
        .context("timed out waiting for phone to create screen")
        .and_then(|r| r);
        if let Err(err) = res {
            let _ = screen.close().await;
            return Err(err);
        }
        Ok(screen)
    }

    pub fn package(&self) -> Option<&str> {
        self.inner.package.as_deref()
    }
    pub fn local_ip(&self) -> Ipv4Addr {
        self.inner.channel.local_ip()
    }
    pub fn bind_target(&self) -> &NetBindTarget {
        self.inner.channel.bind_target()
    }
    pub fn link_kind(&self) -> LinkKind {
        self.inner.channel.link_kind()
    }
    pub fn config(&self) -> ScreenConfig {
        self.inner.config.borrow().clone()
    }
    pub fn subscribe(&self) -> broadcast::Receiver<ScreenEvent> {
        self.inner.events.subscribe()
    }
    pub fn focus_muted(&self) -> bool {
        self.inner
            .audio_focus
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|f| f.muted)
    }

    pub async fn sync_audio_focus(&self) -> Result<()> {
        let c = self.config();
        self.inner
            .channel
            .send(&audio_focus_sync(c.session_id, c.screen_id))
            .await
    }

    pub async fn close(&self) -> Result<()> {
        if self.inner.stopped.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let mut cfg_rx = self.inner.config.clone();
        let c = cfg_rx.borrow().clone();
        let assigned = c.port != 0 && (self.inner.package.is_none() || c.screen_id != 0);
        let send = if assigned && c.configuration != 3 {
            let cmd = if c.screen_id != 0 {
                ScreenCommand::Destroy {
                    session_id: c.session_id,
                    screen_id: c.screen_id,
                }
            } else {
                ScreenCommand::Close {
                    session_id: c.session_id,
                    screen_id: c.screen_id,
                }
            };
            self.inner.channel.send(&cmd.encode()).await
        } else {
            Ok(())
        };
        if send.is_ok() && assigned && c.configuration != 3 {
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while cfg_rx.borrow().configuration != 3 {
                    if cfg_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        }
        self.inner.stop.notify_one();
        let _ = self
            .inner
            .events
            .send(ScreenEvent::Closed("screen closed".into()));
        send
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-task screen frame reader state"
)]
async fn reader_loop(
    channel: Channel,
    mut rx: broadcast::Receiver<ChannelEvent>,
    stop: Arc<Notify>,
    attach: bool,
    requested_pkg: Option<String>,
    audio_focus: Arc<Mutex<Option<AudioFocus>>>,
    cfg_tx: watch::Sender<ScreenConfig>,
    events: broadcast::Sender<ScreenEvent>,
) {
    let mut decoder = FrameDecoder::default();
    let mut assigned = (!attach && requested_pkg.is_none()).then_some(0u32);
    loop {
        let bytes = tokio::select! {
            _ = stop.notified() => break,
            ev = rx.recv() => match ev {
                Ok(ChannelEvent::Data(b)) => b,
                Ok(ChannelEvent::Closed(reason)) => {
                    let _ = events.send(ScreenEvent::Closed(reason));
                    break;
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    let _ = events.send(ScreenEvent::Error("CAST channel closed".into()));
                    break;
                }
            }
        };
        let frames = match decoder.feed(&bytes) {
            Ok(f) => f,
            Err(err) => {
                let _ = events.send(ScreenEvent::Error(format!("screen frame error: {err:#}")));
                break;
            }
        };
        for frame in frames {
            match frame.message_type {
                TYPE_SCREEN => {
                    apply_screen_update(
                        &channel,
                        attach,
                        requested_pkg.as_deref(),
                        &mut assigned,
                        &cfg_tx,
                        &events,
                        &frame.payload,
                    )
                    .await;
                }
                TYPE_AUDIO_FOCUS => {
                    apply_audio_focus(
                        assigned,
                        requested_pkg.as_deref(),
                        &audio_focus,
                        &events,
                        &frame.payload,
                    );
                }
                _ => {}
            }
        }
    }
}

async fn apply_screen_update(
    channel: &Channel,
    attach: bool,
    requested_pkg: Option<&str>,
    assigned: &mut Option<u32>,
    cfg_tx: &watch::Sender<ScreenConfig>,
    events: &broadcast::Sender<ScreenEvent>,
    payload: &[u8],
) {
    let Ok(u) = ScreenUpdate::decode(payload) else {
        return;
    };
    if u.update_flag() != 0 {
        return;
    }
    let sid = u.screen_id();
    let kind = u.configuration();
    let Ok(port) = u16::try_from(u.port()) else {
        return;
    };
    let pkg = u.package();
    if let Some(id) = *assigned {
        if id != sid || (kind == 7 && cfg_tx.borrow().port != 0) {
            return;
        }
    } else if attach {
        if kind == 0 && sid != 0 && port != 0 {
            *assigned = Some(sid);
        } else if kind != 7 {
            return;
        }
    } else {
        let pkg_match = requested_pkg == Some(pkg);
        if kind == 0 && sid != 0 && port != 0 && pkg_match {
            *assigned = Some(sid);
        } else if !(kind == 7 && (pkg.is_empty() || pkg_match) || kind == 3 && pkg_match) {
            return;
        }
    }
    let mut cfg = cfg_tx.borrow().clone();
    if let Some(id) = *assigned {
        cfg.screen_id = id;
    }
    cfg.configuration = kind;
    cfg.support_max = u.support_max();
    if kind == 0 || u.supports_volume.is_some() {
        cfg.supports_volume = u.supports_volume();
    }
    if u.volume.is_some() {
        cfg.volume_value = u.volume();
    }
    if u.session_id() != 0 {
        cfg.session_id = u.session_id();
    }
    if port != 0 {
        cfg.port = port;
    }
    if u.width() != 0 {
        cfg.width = u.width();
    }
    if u.height() != 0 {
        cfg.height = u.height();
    }
    if u.real_width() != 0 {
        cfg.real_width = u.real_width();
    }
    if u.real_height() != 0 {
        cfg.real_height = u.real_height();
    }
    cfg.landscape = u.landscape();
    if let Some(name) = u.app_name.filter(|s| !s.is_empty()) {
        cfg.app_name = name;
    }
    if cfg.configuration == 1 {
        let _ = channel.send(&screen_ack(cfg.session_id, sid)).await;
    }
    cfg_tx.send_replace(cfg.clone());
    let ev = if cfg.configuration == 3 {
        ScreenEvent::Closed("phone ended screen".into())
    } else {
        ScreenEvent::ConfigChanged(cfg)
    };
    let _ = events.send(ev);
}

fn apply_audio_focus(
    assigned: Option<u32>,
    requested_pkg: Option<&str>,
    audio_focus: &Mutex<Option<AudioFocus>>,
    events: &broadcast::Sender<ScreenEvent>,
    payload: &[u8],
) {
    let (Some(screen_id), Ok(msg)) = (assigned, AudioFocusMsg::decode(payload)) else {
        return;
    };
    if msg.update_flag() != 0 {
        return;
    }
    let muted = msg.muted();
    let channel_type = msg.channel_type();
    let focus_gain = msg.focus_gain();
    let usage = msg.usage();
    let msg_sid = msg.screen_id;
    let pkg = msg.package_name.unwrap_or_default();
    let matched = match msg_sid {
        Some(id) => id == screen_id,
        None => requested_pkg.is_none_or(|p| p == pkg),
    };
    if !matched {
        return;
    }
    let focus = AudioFocus {
        screen_id,
        muted,
        channel_type,
        focus_gain,
        usage,
        package_name: pkg,
        client_id: msg.client_id.unwrap_or_default(),
    };
    if focus.channel_type == 0 {
        *audio_focus.lock().unwrap_or_else(|e| e.into_inner()) = Some(focus.clone());
    }
    let _ = events.send(ScreenEvent::AudioFocusChanged(focus));
}

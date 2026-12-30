//! Foreground application relay over the shared CAST channel, emitting directly to `CoreEvent`.
use crate::{
    features::safe_filename,
    net::{self, NetBindTarget},
    paths,
    session::{Channel, ChannelEvent, CoreEvent, Session},
    sys::create_private_file,
};
use anyhow::{Context, Result, ensure};
use http_body_util::BodyExt as _;
use hyper::header;
use hyperclix_proto::messages::mirror::{
    FrameDecoder, RelayAppIntent, RelayBrowser, RelayOffice, SimpleEventMsg, TYPE_RELAY_APP,
    TYPE_RELAY_APP_INTENT, TYPE_RELAY_BROWSER, TYPE_RELAY_OFFICE, TYPE_SIMPLE_EVENT,
    decode_relay_application, open_mirror_from_send_app, simple_event,
};
use prost::Message as _;
use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt as _,
    sync::{broadcast, watch},
    task::JoinHandle,
};

const MAX_OFFICE_BYTES: u64 = 256 * 1024 * 1024;
/// Launcher (home screen) package: the phone is not showing any app to relay.
const LAUNCHER_PACKAGE: &str = "com.miui.home";
const OFFICE_EXTS: &[&str] = &[
    "doc", "docx", "wps", "rtf", "odt", "xls", "xlsx", "et", "csv", "ods", "ppt", "pptx", "dps",
    "odp", "pdf", "txt", "md",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayKind {
    Mirror,
    Browser,
    Office,
    Intent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayApp {
    pub kind: RelayKind,
    pub package: String,
    pub name: String,
    pub description: String,
    pub icon: Vec<u8>,
    pub is_relay: bool,
    pub support_sub_screen: bool,
    pub support_handoff: bool,
    pub support_pin: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayContent {
    Browser {
        url: String,
        url_type: u32,
        package: String,
        targets: Vec<String>,
        session_id: u64,
    },
    Office {
        office_type: u32,
        url: String,
        path: String,
        size: u64,
        package: String,
        session_id: u64,
    },
    Intent {
        uri: String,
        package: String,
        targets: Vec<String>,
        session_id: u64,
    },
}

impl RelayContent {
    pub fn package(&self) -> &str {
        match self {
            Self::Browser { package, .. }
            | Self::Office { package, .. }
            | Self::Intent { package, .. } => package,
        }
    }
}

#[derive(Clone, Default)]
pub struct RelaySnapshot {
    pub app: Option<RelayApp>,
    pub content: Option<RelayContent>,
}

/// Active session-scoped App Relay listener over the shared CAST channel.
pub struct RelayMonitor {
    local_ip: std::net::Ipv4Addr,
    bind_target: NetBindTarget,
    state: Arc<RwLock<RelaySnapshot>>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl RelayMonitor {
    pub async fn start(session: &Session) -> Result<Self> {
        let channel = session.open_cast().await?;
        let local_ip = channel.local_ip();
        let bind_target = channel.bind_target().clone();
        let channel_rx = channel.subscribe();
        let state = Arc::new(RwLock::new(RelaySnapshot::default()));
        let (stop, stop_rx) = watch::channel(false);
        session.update_summary(|s| s.relay_enabled = true);
        let task = tokio::spawn(relay_loop(
            session.clone(),
            channel,
            channel_rx,
            state.clone(),
            stop_rx,
        ));
        Ok(Self {
            local_ip,
            bind_target,
            state,
            stop,
            task: Some(task),
        })
    }

    pub fn current_app(&self) -> Option<RelayApp> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .app
            .clone()
    }

    pub fn current_content(&self) -> Option<RelayContent> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .content
            .clone()
    }

    /// Select the foreground app and its content under the same read lock.
    pub fn snapshot(&self) -> RelaySnapshot {
        self.state.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub async fn download_office(&self, selected: RelayContent) -> Result<PathBuf> {
        let RelayContent::Office {
            office_type,
            url,
            path,
            session_id,
            ..
        } = selected
        else {
            anyhow::bail!("no relayed office document available");
        };
        download_office_file(
            &url,
            &path,
            office_type,
            session_id,
            self.local_ip,
            &self.bind_target,
        )
        .await
    }

    pub async fn stop(mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for RelayMonitor {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

async fn relay_loop(
    session: Session,
    channel: Channel,
    mut rx: broadcast::Receiver<ChannelEvent>,
    state: Arc<RwLock<RelaySnapshot>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut decoder = FrameDecoder::default();
    loop {
        let bytes = tokio::select! {
            _ = stop.changed() => break,
            ev = rx.recv() => match ev {
                Ok(ChannelEvent::Data(b)) => b,
                Ok(ChannelEvent::Closed(_)) | Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        };
        let Ok(frames) = decoder.feed(&bytes) else {
            break;
        };
        for frame in frames {
            match frame.message_type {
                TYPE_SIMPLE_EVENT => handle_prepare(&session, &channel, &frame.payload).await,
                TYPE_RELAY_APP => handle_app(&session, &state, &frame.payload),
                TYPE_RELAY_BROWSER => {
                    if let Ok(b) = RelayBrowser::decode(frame.payload.as_slice()) {
                        let (sid, url_type) = (b.session_id(), b.url_type());
                        let content = RelayContent::Browser {
                            url: b.url.unwrap_or_default(),
                            url_type,
                            package: b.package.unwrap_or_default(),
                            targets: b.target_packages,
                            session_id: sid,
                        };
                        store_content(&session, &state, &channel, content, sid).await;
                    }
                }
                TYPE_RELAY_OFFICE => {
                    if let Ok(o) = RelayOffice::decode(frame.payload.as_slice()) {
                        let (sid, office_type, size) =
                            (o.session_id(), o.office_type(), o.download_size());
                        let content = RelayContent::Office {
                            office_type,
                            url: o.download_url.unwrap_or_default(),
                            path: o.download_path.unwrap_or_default(),
                            size,
                            package: o.package.unwrap_or_default(),
                            session_id: sid,
                        };
                        store_content(&session, &state, &channel, content, sid).await;
                    }
                }
                TYPE_RELAY_APP_INTENT => {
                    if let Ok(i) = RelayAppIntent::decode(frame.payload.as_slice()) {
                        let sid = i.session_id();
                        let content = RelayContent::Intent {
                            uri: i.uri.unwrap_or_default(),
                            package: i.package.unwrap_or_default(),
                            targets: i.target_packages,
                            session_id: sid,
                        };
                        store_content(&session, &state, &channel, content, sid).await;
                    }
                }
                _ => {}
            }
        }
    }
    session.update_summary(|s| s.relay_enabled = false);
}

async fn handle_prepare(session: &Session, channel: &Channel, payload: &[u8]) {
    let Ok(ev) = SimpleEventMsg::decode(payload) else {
        return;
    };
    if ev.event() != 16 {
        return;
    }
    let sid = ev.session_id();
    let reason = ev.int_value();
    let _ = channel.send(&simple_event(sid, 17, 1)).await;
    if reason == 1 {
        let _ = channel.send(&open_mirror_from_send_app()).await;
    }
    if matches!(reason, 1 | 2) {
        session.emit(CoreEvent::RelayScreenRequested {
            session_id: session.id().to_owned(),
            mirror_session_id: sid,
            attach: reason == 1,
        });
    }
}

fn handle_app(session: &Session, state: &RwLock<RelaySnapshot>, payload: &[u8]) {
    let raw = match decode_relay_application(payload) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::debug!("relay application decode failed: {err:#}");
            return;
        }
    };
    let pkg = raw.process_name.clone().unwrap_or_default();
    let hide = raw.unregister_relay() || raw.is_hide_icon();
    let mut g = state.write().unwrap_or_else(|e| e.into_inner());
    if pkg == LAUNCHER_PACKAGE || hide {
        if pkg != LAUNCHER_PACKAGE
            && g.app.as_ref().is_none_or(|cur| cur.package != pkg)
            && g.content.as_ref().is_none_or(|cur| cur.package() != pkg)
        {
            return;
        }
        *g = RelaySnapshot::default();
        drop(g);
        session.emit(CoreEvent::RelayAppChanged {
            session_id: session.id().to_owned(),
            app: None,
        });
        return;
    }
    if pkg.is_empty()
        || (raw.app_name().is_empty()
            && raw.app_icon().is_empty()
            && !raw.is_relay()
            && !raw.support_sub_screen())
    {
        return;
    }
    let kind = match raw.kind() {
        1 => RelayKind::Browser,
        2 => RelayKind::Office,
        3 => RelayKind::Intent,
        _ => RelayKind::Mirror,
    };
    let is_relay = raw.is_relay();
    let support_sub_screen = raw.support_sub_screen();
    let support_handoff = raw.support_handoff();
    let support_pin = raw.support_pin();
    let app = RelayApp {
        kind,
        package: pkg,
        name: raw.app_name.unwrap_or_default(),
        description: raw.description.unwrap_or_default(),
        icon: raw.app_icon.unwrap_or_default(),
        is_relay,
        support_sub_screen,
        support_handoff,
        support_pin,
    };
    if g.app.as_ref().is_some_and(|p| p.package != app.package)
        || g.content.as_ref().is_some_and(|c| {
            let package = c.package();
            !package.is_empty() && package != app.package
        })
    {
        g.content = None;
    }
    g.app = Some(app.clone());
    drop(g);
    session.emit(CoreEvent::RelayAppChanged {
        session_id: session.id().to_owned(),
        app: Some(app),
    });
}

async fn store_content(
    session: &Session,
    state: &RwLock<RelaySnapshot>,
    channel: &Channel,
    content: RelayContent,
    mirror_sid: u64,
) {
    {
        let mut g = state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = g.app.as_ref()
            && !content.package().is_empty()
            && content.package() != cur.package
        {
            return;
        }
        g.content = Some(content.clone());
    }
    session.emit(CoreEvent::RelayContentReceived {
        session_id: session.id().to_owned(),
        content,
    });
    if mirror_sid != 0 {
        let _ = channel.send(&simple_event(mirror_sid, 15, 1)).await;
    }
}

pub(crate) async fn download_office_file(
    url: &str,
    download_path: &str,
    office_type: u32,
    session_id: u64,
    local_ip: std::net::Ipv4Addr,
    bind_target: &NetBindTarget,
) -> Result<PathBuf> {
    download_office_file_in(
        url,
        download_path,
        office_type,
        session_id,
        local_ip,
        bind_target,
        &paths::cache_dir().join("relay"),
    )
    .await
}

async fn download_office_file_in(
    url: &str,
    download_path: &str,
    office_type: u32,
    session_id: u64,
    local_ip: std::net::Ipv4Addr,
    bind_target: &NetBindTarget,
    dir: &std::path::Path,
) -> Result<PathBuf> {
    ensure!(
        url.starts_with("http://") || url.starts_with("https://"),
        "unsupported office download URL"
    );
    crate::sys::create_private_dir(dir).await?;
    let name = office_filename(download_path, office_type, session_id);
    let target = dir.join(&name);
    let tmp = dir.join(format!(".{name}.part-{}", uuid::Uuid::new_v4().simple()));
    let timeout = Duration::from_secs(120);
    let resp = net::http_get_pinned(url, local_ip, bind_target, timeout).await?;
    ensure!(
        resp.status().is_success(),
        "office download HTTP {}",
        resp.status()
    );
    if let Some(len) = resp
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
    {
        ensure!(len <= MAX_OFFICE_BYTES, "office file exceeds size limit");
    }
    let mut body = resp.into_body();
    let mut file = create_private_file(&tmp).await?;
    let mut total = 0u64;
    let res: Result<()> = tokio::time::timeout(timeout, async {
        while let Some(frame) = body.frame().await {
            let frame = frame?;
            if let Some(chunk) = frame.data_ref() {
                total = total
                    .checked_add(chunk.len() as u64)
                    .filter(|&n| n <= MAX_OFFICE_BYTES)
                    .context("office file exceeds size limit")?;
                file.write_all(chunk).await?;
            }
        }
        file.flush().await?;
        Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("office download timed out"))?;
    drop(file);
    if let Err(err) = res {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(err);
    }
    if let Err(err) = tokio::fs::rename(&tmp, &target).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(err.into());
    }
    Ok(target)
}

fn office_filename(path: &str, office_type: u32, session_id: u64) -> String {
    let default_ext = match office_type {
        1 => "docx",
        2 => "xlsx",
        3 => "pptx",
        4 => "pdf",
        _ => "docx",
    };
    let clean = safe_filename(path, &format!("document-{session_id}.{default_ext}"));
    let ext_ok = std::path::Path::new(&clean)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| OFFICE_EXTS.contains(&e.to_ascii_lowercase().as_str()));
    if ext_ok {
        clean
    } else {
        format!("{clean}.{default_ext}")
    }
}

#[cfg(test)]
use hyperclix_proto::messages::mirror::RelayApplication;

#[cfg(test)]
#[tokio::test]
async fn relay_decodes_both_varint_and_message_track_time() -> Result<()> {
    let (session, _peer) = crate::session::tests::ready_lan_pair().await;
    let state = RwLock::new(RelaySnapshot::default());
    let mut app = RelayApplication {
        process_name: Some("test.app".into()),
        is_relay: Some(true),
        ..Default::default()
    };
    let mut varint_track = app.encode_to_vec();
    varint_track.extend_from_slice(&[0x40, 0x01]); // Field 8 encoded as a varint (HyperOS 3).
    handle_app(&session, &state, &varint_track);
    assert_eq!(
        state.read().unwrap().app.as_ref().unwrap().package,
        "test.app"
    );

    *state.write().unwrap() = RelaySnapshot::default();
    app.track_time = Some(Default::default());
    handle_app(&session, &state, &app.encode_to_vec());
    assert_eq!(
        state.read().unwrap().app.as_ref().unwrap().package,
        "test.app"
    );
    session.close().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncReadExt as _, net::TcpListener};

    async fn test_server(
        status: &str,
        body: &[u8],
        declared_len: usize,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_owned();
        let body = body.to_vec();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).await;
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                declared_len
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        });
        (format!("http://{addr}/document"), task)
    }

    fn test_target() -> NetBindTarget {
        NetBindTarget::from_name(crate::sys::net::loopback_adapter())
    }

    #[tokio::test]
    async fn office_download_uses_cast_binding_and_exclusive_cache_file() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("hc-office-{}", uuid::Uuid::new_v4().simple()));
        let (url, server) = test_server("200 OK", b"office contents", 15).await;
        let path = download_office_file_in(
            &url,
            "report.docx",
            1,
            7,
            std::net::Ipv4Addr::LOCALHOST,
            &test_target(),
            &dir,
        )
        .await?;
        assert_eq!(tokio::fs::read(&path).await?, b"office contents");
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("report.docx")
        );
        server.await.unwrap();
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn office_download_rejects_redirect_and_missing_adapter_without_partial_file()
    -> Result<()> {
        let redirect_dir =
            std::env::temp_dir().join(format!("hc-office-{}", uuid::Uuid::new_v4().simple()));
        let (redirect_url, redirect_server) =
            test_server("302 Found\r\nLocation: /other", b"", 0).await;
        let redirect = download_office_file_in(
            &redirect_url,
            "report.docx",
            1,
            8,
            std::net::Ipv4Addr::LOCALHOST,
            &test_target(),
            &redirect_dir,
        )
        .await;
        assert!(redirect.unwrap_err().to_string().contains("302"));
        redirect_server.await.unwrap();
        assert!(!tokio::fs::try_exists(redirect_dir.join("report.docx")).await?);
        tokio::fs::remove_dir_all(redirect_dir).await?;

        let missing_dir =
            std::env::temp_dir().join(format!("hc-office-{}", uuid::Uuid::new_v4().simple()));
        let (url, server) = test_server("200 OK", b"short", 8).await;
        for target in [
            NetBindTarget::default(),
            NetBindTarget::from_name("hc-no-such-if"),
            test_target(),
        ] {
            assert!(
                download_office_file_in(
                    &url,
                    "missing.docx",
                    1,
                    9,
                    std::net::Ipv4Addr::LOCALHOST,
                    &target,
                    &missing_dir,
                )
                .await
                .is_err()
            );
        }
        server.await?;
        assert!(
            tokio::fs::read_dir(&missing_dir)
                .await?
                .next_entry()
                .await?
                .is_none()
        );
        tokio::fs::remove_dir_all(missing_dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn foreground_app_change_clears_content_from_an_earlier_package() -> Result<()> {
        let (session, _peer) = crate::session::tests::ready_lan_pair().await;
        let (ch, _peer_ch) = crate::session::channel::loopback_pair().await?;
        let state = RwLock::new(RelaySnapshot::default());
        let content = RelayContent::Intent {
            uri: "https://example.invalid".into(),
            package: "app.a".into(),
            targets: Vec::new(),
            session_id: 0,
        };
        let foreground = |package: &str| {
            handle_app(
                &session,
                &state,
                &RelayApplication {
                    process_name: Some(package.into()),
                    is_relay: Some(true),
                    ..Default::default()
                }
                .encode_to_vec(),
            )
        };
        store_content(&session, &state, &ch, content.clone(), 0).await;
        foreground("app.b");
        assert!(state.read().unwrap().content.is_none());
        store_content(&session, &state, &ch, content.clone(), 0).await;
        assert!(state.read().unwrap().content.is_none());
        foreground(LAUNCHER_PACKAGE);
        store_content(&session, &state, &ch, content.clone(), 0).await;
        foreground("app.a");
        assert_eq!(state.read().unwrap().content.as_ref(), Some(&content));
        handle_app(
            &session,
            &state,
            &RelayApplication {
                process_name: Some("app.a".into()),
                unregister_relay: Some(true),
                ..Default::default()
            }
            .encode_to_vec(),
        );
        assert!(state.read().unwrap().content.is_none());
        session.close().await
    }
}

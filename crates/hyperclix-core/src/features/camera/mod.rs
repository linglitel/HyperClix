//! Distributed phone camera hardware association, JSON-RPC 2.0 control, and stream metadata.
use crate::{
    LinkKind,
    account::LOCAL_DEVICE_TYPE,
    net::NetBindTarget,
    session::{Channel, ChannelEvent, Session},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hyperclix_proto::{
    messages::camera::{
        BIND_REPLY, BIND_REQUEST, CameraEnvelope, HardwareInfo, METADATA_CATEGORY, QUERY_REPLY,
        RESET_DEFAULT_REPLY, RESET_DEFAULT_REQUEST, UNBIND_REPLY, UNBIND_REQUEST,
        hardware_from_envelope, hardware_message, metadata_request,
    },
    service,
};
use prost::Message as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::{
    net::Ipv4Addr,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::{
    sync::{Mutex, broadcast, watch},
    task::JoinHandle,
};
use zeroize::Zeroizing;

const ERR_NO_CAMERA: i64 = -20001;
const ERR_CONFIGURE_FAIL: i64 = -20002;
const QUERY_RETRY: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraCodec {
    H264,
    H265,
}

#[derive(Clone, Debug)]
pub struct CameraOptions {
    pub camera_id: u32,
    pub width: u32,
    pub height: u32,
    pub hardware_index: usize,
    pub timeout: Duration,
}

impl Default for CameraOptions {
    fn default() -> Self {
        Self {
            camera_id: 0,
            width: 1280,
            height: 720,
            hardware_index: 0,
            timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CameraStream {
    #[serde(rename = "type")]
    pub kind: u32,
    pub width: u32,
    pub height: u32,
    pub origin_width: u32,
    pub origin_height: u32,
}

impl CameraStream {
    pub fn preview(width: u32, height: u32) -> Self {
        Self {
            kind: 1,
            width,
            height,
            origin_width: width,
            origin_height: height,
        }
    }
}

/// Pure-data media stream descriptor handed to the Phase 3 media decoder.
#[derive(Clone)]
pub struct CameraFeed {
    pub ip: Ipv4Addr,
    pub port: u16,
    pub key: Zeroizing<[u8; 16]>,
    pub codec: CameraCodec,
    pub width: u32,
    pub height: u32,
    pub local_ip: Ipv4Addr,
    pub bind_target: NetBindTarget,
}

impl std::fmt::Debug for CameraFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraFeed")
            .field("ip", &self.ip)
            .field("port", &self.port)
            .field("codec", &self.codec)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Active remote phone camera preview session (signaling only; zero media deps).
pub struct CameraPreview {
    meta_ch: Channel,
    cmd_ch: Channel,
    cmd_rx: Mutex<broadcast::Receiver<ChannelEvent>>,
    p2p_ch: Option<Channel>,
    seq: AtomicU64,
    options: CameraOptions,
    feed: CameraFeed,
    closed: watch::Sender<bool>,
    monitor: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl CameraPreview {
    pub async fn open(session: &Session, options: CameraOptions) -> Result<Self> {
        let own_id = session.account().short_id();
        let dev_type = u64::from(LOCAL_DEVICE_TYPE);

        // 1. Associate phone camera hardware via distributedHardware metadata channel.
        let meta_ch = session
            .open_channel(service::CAMERA_METADATA, service::TRUST_PAIR, "")
            .await?;
        let mut meta_rx = MetadataRx {
            local: meta_ch.subscribe(),
            reverse: session.hardware().subscribe(),
        };
        let hw = match associate_hardware(&meta_ch, &mut meta_rx, &own_id, dev_type, &options).await
        {
            Ok(hw) => hw,
            Err(err) => {
                meta_ch.close();
                return Err(err);
            }
        };

        // 2. Open cameraCommand channel and listen for phone's optional cameraP2P channel.
        let cmd_ch = match session
            .open_channel(
                service::CAMERA_COMMAND,
                service::TRUST_PAIR,
                r#"{"serviceVersion":""}"#,
            )
            .await
        {
            Ok(ch) => ch,
            Err(err) => {
                meta_ch.close();
                return Err(err);
            }
        };
        let mut cmd_rx = cmd_ch.subscribe();

        // 3. Execute JSON-RPC open -> configure -> startPreview (retry once after reassociate).
        let seq = AtomicU64::new(0);
        let streams = [CameraStream::preview(options.width, options.height)];
        let (mut opened, mut res) =
            open_rpc_sequence(&seq, &cmd_ch, &mut cmd_rx, &options, hw.id(), &streams).await;
        if res.as_ref().is_err_and(is_retryable_rpc) {
            if opened {
                let _ = close_rpc(&seq, &cmd_ch, &mut cmd_rx, &options).await;
                opened = false;
            }
            let rebind_pkt = hardware_message(&own_id, &hw, dev_type, BIND_REQUEST);
            if metadata_exchange(
                &meta_ch,
                &mut meta_rx,
                &rebind_pkt,
                BIND_REPLY,
                options.timeout.min(Duration::from_secs(10)),
            )
            .await
            .is_ok()
            {
                let (o2, r2) =
                    open_rpc_sequence(&seq, &cmd_ch, &mut cmd_rx, &options, hw.id(), &streams)
                        .await;
                opened = o2;
                res = r2;
            }
        }
        let stream = async {
            let cfg = res?;
            let direct = stream_channel(session, cmd_ch.peer_ip(), cfg.ip, options.timeout).await?;
            Ok((cfg, direct))
        }
        .await;
        let (cfg, p2p_ch) = match stream {
            Ok(stream) => stream,
            Err(err) => {
                if opened {
                    let _ = close_rpc(&seq, &cmd_ch, &mut cmd_rx, &options).await;
                }
                cmd_ch.close();
                meta_ch.close();
                return Err(err);
            }
        };

        let stream_channel = p2p_ch.as_ref().unwrap_or(&cmd_ch);
        let local_ip = stream_channel.local_ip();
        let bind_target = stream_channel.bind_target().clone();

        let (closed, _) = watch::channel(false);
        let monitor = spawn_disconnect_monitor(
            hw.id().to_owned(),
            cmd_ch.subscribe(),
            meta_ch.subscribe(),
            session.hardware().subscribe(),
            p2p_ch.as_ref().map(Channel::subscribe),
            closed.clone(),
        );

        Ok(Self {
            meta_ch,
            cmd_ch,
            cmd_rx: Mutex::new(cmd_rx),
            p2p_ch,
            seq,
            options,
            feed: CameraFeed {
                ip: cfg.ip,
                port: cfg.port,
                key: cfg.key,
                codec: cfg.codec,
                width: cfg.width,
                height: cfg.height,
                local_ip,
                bind_target,
            },
            closed,
            monitor: std::sync::Mutex::new(Some(monitor)),
        })
    }

    pub fn feed(&self) -> &CameraFeed {
        &self.feed
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    pub fn subscribe_closed(&self) -> watch::Receiver<bool> {
        self.closed.subscribe()
    }

    pub async fn close(&self) -> Result<()> {
        let first_close = self.closed.send_if_modified(|c| {
            if *c {
                false
            } else {
                *c = true;
                true
            }
        });
        self.abort_monitor();
        if !first_close {
            self.close_channels();
            return Ok(());
        }
        let res = if self.cmd_ch.is_closed() {
            Ok(Json::Null)
        } else {
            let mut rx = self.cmd_rx.lock().await;
            close_rpc(&self.seq, &self.cmd_ch, &mut rx, &self.options).await
        };
        self.close_channels();
        res.map(|_| ())
    }

    fn abort_monitor(&self) {
        if let Some(handle) = self
            .monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
    }

    fn close_channels(&self) {
        if let Some(ch) = &self.p2p_ch {
            ch.close();
        }
        self.cmd_ch.close();
        self.meta_ch.close();
    }
}

impl Drop for CameraPreview {
    fn drop(&mut self) {
        self.closed.send_replace(true);
        self.abort_monitor();
        self.close_channels();
    }
}

/// Watch phone-side camera disconnect signals across command, hardware metadata, and Direct channels.
fn spawn_disconnect_monitor(
    hardware_id: String,
    mut cmd_rx: broadcast::Receiver<ChannelEvent>,
    mut meta_rx: broadcast::Receiver<ChannelEvent>,
    mut reverse_meta_rx: broadcast::Receiver<CameraEnvelope>,
    mut p2p_rx: Option<broadcast::Receiver<ChannelEvent>>,
    closed: watch::Sender<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let p2p_active = p2p_rx.is_some();
        loop {
            if *closed.borrow() {
                break;
            }
            tokio::select! {
                ev = cmd_rx.recv() => match ev {
                    Ok(ChannelEvent::Data(data)) => {
                        if is_remote_camera_close_rpc(&data) {
                            tracing::info!("phone sent camera disconnect notification on command channel");
                            break;
                        }
                    }
                    Ok(ChannelEvent::Closed(reason)) => {
                        tracing::info!(reason = %reason, "phone closed camera command channel");
                        break;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                ev = meta_rx.recv() => match ev {
                    Ok(ChannelEvent::Data(data)) => {
                        if let Ok(env) = CameraEnvelope::decode(data.as_slice())
                            && is_remote_hardware_release(&env, &hardware_id)
                        {
                            tracing::info!("phone released camera hardware on metadata channel");
                            break;
                        }
                    }
                    Ok(ChannelEvent::Closed(reason)) => {
                        tracing::info!(reason = %reason, "phone closed camera metadata channel");
                        break;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                ev = reverse_meta_rx.recv() => match ev {
                    Ok(env) => {
                        if is_remote_hardware_release(&env, &hardware_id) {
                            tracing::info!("phone released camera hardware on reverse metadata channel");
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                ev = async {
                    match p2p_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                }, if p2p_active => match ev {
                    Ok(ChannelEvent::Data(_)) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Ok(ChannelEvent::Closed(reason)) => {
                        tracing::info!(reason = %reason, "phone closed camera Direct channel");
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
        closed.send_replace(true);
    })
}

fn is_remote_camera_close_rpc(data: &[u8]) -> bool {
    let Ok(msg) = serde_json::from_slice::<Json>(data) else {
        return false;
    };
    let Some(method) = msg.get("method").and_then(Json::as_str) else {
        return false;
    };
    let lower = method.to_ascii_lowercase();
    lower.contains("close")
        || lower.contains("disconnect")
        || lower.contains("stop")
        || lower.contains("release")
        || lower.contains("error")
}

fn is_remote_hardware_release(env: &CameraEnvelope, hardware_id: &str) -> bool {
    if env.category() != METADATA_CATEGORY {
        return false;
    }
    let Some(body) = env.body.as_ref() else {
        return false;
    };
    if !matches!(
        body.action(),
        UNBIND_REQUEST | UNBIND_REPLY | RESET_DEFAULT_REQUEST | RESET_DEFAULT_REPLY
    ) {
        return false;
    }
    body.hardware.is_empty()
        || hardware_id.is_empty()
        || body
            .hardware
            .iter()
            .any(|h| h.id().is_empty() || h.id() == hardware_id)
}

/// Inbound channels are queued by the session even before configure returns.
/// The negotiated IP identifies a peer endpoint, never a local interface.
async fn stream_channel(
    session: &Session,
    command_peer: Ipv4Addr,
    stream_peer: Ipv4Addr,
    timeout: Duration,
) -> Result<Option<Channel>> {
    if stream_peer == command_peer {
        return Ok(None);
    }
    let direct = tokio::time::timeout(
        timeout.min(Duration::from_secs(10)),
        session.accept_channel(service::CAMERA_P2P),
    )
    .await
    .context("camera Direct channel timed out")??;
    if direct.link_kind() != LinkKind::Direct || direct.peer_ip() != stream_peer {
        direct.close();
        bail!("camera Direct channel does not match the configured stream");
    }
    Ok(Some(direct))
}

struct ParsedConfig {
    ip: Ipv4Addr,
    port: u16,
    key: Zeroizing<[u8; 16]>,
    codec: CameraCodec,
    width: u32,
    height: u32,
}

fn parse_configure_result(val: &Json, opts: &CameraOptions) -> Result<ParsedConfig> {
    let raw_key = STANDARD.decode(
        val["encryptKey"]
            .as_str()
            .context("camera configure missing encryptKey")?,
    )?;
    let key: [u8; 16] = raw_key
        .try_into()
        .map_err(|_| anyhow!("camera encryptKey must be 16 bytes"))?;
    let port = u16::try_from(
        val["port"]
            .as_u64()
            .context("camera configure missing port")?,
    )?;
    ensure!(port != 0, "camera configure returned port 0");
    let ip: Ipv4Addr = val["ip"]
        .as_str()
        .context("camera configure missing ip")?
        .parse()?;
    let fmt = val["videoFormat"]
        .as_str()
        .unwrap_or("video/avc")
        .to_ascii_lowercase();
    let codec = if fmt.contains("hevc") || fmt.contains("h265") {
        CameraCodec::H265
    } else {
        CameraCodec::H264
    };
    let streams: Vec<CameraStream> = serde_json::from_value(
        val.get("outputStreams")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )?;
    let (width, height) = streams
        .first()
        .map(|s| (s.width, s.height))
        .unwrap_or((opts.width, opts.height));
    Ok(ParsedConfig {
        ip,
        port,
        key: Zeroizing::new(key),
        codec,
        width,
        height,
    })
}

struct MetadataRx {
    local: broadcast::Receiver<ChannelEvent>,
    reverse: broadcast::Receiver<CameraEnvelope>,
}

impl MetadataRx {
    async fn recv(&mut self) -> Result<CameraEnvelope> {
        tokio::select! {
            ev = self.local.recv() => match ev? {
                ChannelEvent::Data(data) => Ok(CameraEnvelope::decode(data.as_slice())?),
                ChannelEvent::Closed(r) => bail!("camera metadata channel closed: {r}"),
            },
            env = self.reverse.recv() => Ok(env?),
        }
    }
}

async fn associate_hardware(
    ch: &Channel,
    rx: &mut MetadataRx,
    own_id: &str,
    dev_type: u64,
    opts: &CameraOptions,
) -> Result<HardwareInfo> {
    let query = metadata_request(own_id, dev_type);
    let env = metadata_exchange(ch, rx, &query, QUERY_REPLY, opts.timeout).await?;
    let hw = hardware_from_envelope(&env, opts.hardware_index)?;
    let bind = hardware_message(own_id, &hw, dev_type, BIND_REQUEST);
    metadata_exchange(ch, rx, &bind, BIND_REPLY, opts.timeout).await?;
    Ok(hw)
}

async fn metadata_exchange(
    ch: &Channel,
    rx: &mut MetadataRx,
    pkt: &[u8],
    expect_action: u64,
    timeout: Duration,
) -> Result<CameraEnvelope> {
    ch.send(pkt).await?;
    let mut retry = (expect_action == QUERY_REPLY)
        .then(|| tokio::time::interval_at(tokio::time::Instant::now() + QUERY_RETRY, QUERY_RETRY));
    tokio::time::timeout(timeout, async {
        loop {
            let env = if let Some(timer) = &mut retry {
                tokio::select! {
                    _ = timer.tick() => {
                        ch.send(pkt).await?;
                        continue;
                    }
                    ev = rx.recv() => ev?,
                }
            } else {
                rx.recv().await?
            };
            let Some(body) = env.body.as_ref() else {
                continue;
            };
            tracing::debug!(
                action = body.action(),
                status = body.status(),
                "camera metadata received"
            );
            if env.category() != METADATA_CATEGORY || body.action() != expect_action {
                continue;
            }
            if expect_action == QUERY_REPLY {
                ensure!(
                    env.response_code() == 1,
                    "camera query rejected: {}",
                    env.response_code()
                );
            } else {
                ensure!(
                    matches!(body.status(), 4 | 5),
                    "camera hardware binding rejected: {}",
                    body.status()
                );
            }
            return Ok(env);
        }
    })
    .await
    .with_context(|| format!("camera hardware action {expect_action} timed out"))?
}

async fn open_rpc_sequence(
    seq: &AtomicU64,
    ch: &Channel,
    rx: &mut broadcast::Receiver<ChannelEvent>,
    opts: &CameraOptions,
    hw_id: &str,
    streams: &[CameraStream],
) -> (bool, Result<ParsedConfig>) {
    let mut opened = false;
    let res = async {
        rpc_call(
            seq,
            ch,
            rx,
            "querySupportedVersions",
            None,
            opts.timeout.min(Duration::from_secs(5)),
        )
        .await?;
        rpc_call(
            seq,
            ch,
            rx,
            "open",
            Some(json!([1, opts.camera_id, hw_id, 1, null, {"isComposing": false, "isSwitchingCamera": false}])),
            opts.timeout,
        )
        .await?;
        opened = true;
        let configured = rpc_call(
            seq,
            ch,
            rx,
            "configure",
            Some(json!([1, opts.camera_id, 0, 0, streams, {"rotation": 0, "mirrorMode": 0, "disableCropRotateScale": false}])),
            opts.timeout,
        )
        .await?;
        let cfg = parse_configure_result(&configured, opts)?;
        rpc_call(
            seq,
            ch,
            rx,
            "startPreview",
            Some(json!([1, opts.camera_id, streams])),
            opts.timeout,
        )
        .await?;
        Ok(cfg)
    }
    .await;
    (opened, res)
}

async fn close_rpc(
    seq: &AtomicU64,
    ch: &Channel,
    rx: &mut broadcast::Receiver<ChannelEvent>,
    opts: &CameraOptions,
) -> Result<Json> {
    rpc_call(
        seq,
        ch,
        rx,
        "close",
        Some(json!([1, opts.camera_id, {"isComposing": false}])),
        opts.timeout.min(Duration::from_secs(5)),
    )
    .await
}

#[derive(Debug)]
struct RpcRejection(String, i64, String);

impl std::fmt::Display for RpcRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "camera RPC {} rejected: {} ({})", self.0, self.1, self.2)
    }
}
impl std::error::Error for RpcRejection {}

fn is_retryable_rpc(err: &anyhow::Error) -> bool {
    err.chain()
        .find_map(|c| c.downcast_ref::<RpcRejection>())
        .is_some_and(|r| matches!(r.1, ERR_NO_CAMERA | ERR_CONFIGURE_FAIL))
}

async fn rpc_call(
    seq: &AtomicU64,
    ch: &Channel,
    rx: &mut broadcast::Receiver<ChannelEvent>,
    method: &str,
    params: Option<Json>,
    timeout: Duration,
) -> Result<Json> {
    let id = seq.fetch_add(1, Ordering::Relaxed) + 1;
    let mut req = json!({ "jsonrpc": "2.0", "id": id, "method": format!("rpcCamera.{method}") });
    if let Some(p) = params {
        req["params"] = p;
    }
    ch.send(&serde_json::to_vec(&req)?).await?;
    let cleanup = method == "close";
    tokio::time::timeout(timeout, async {
        loop {
            let data = match rx.recv().await? {
                ChannelEvent::Data(b) => b,
                ChannelEvent::Closed(r) => bail!("camera command channel closed: {r}"),
            };
            let reply: Json = serde_json::from_slice(&data)?;
            if reply["id"].as_u64() != Some(id) {
                continue;
            }
            if let Some(e) = reply.get("error") {
                let code = e["code"].as_i64().unwrap_or(0);
                if cleanup && code == ERR_NO_CAMERA {
                    return Ok(Json::Null);
                }
                return Err(RpcRejection(
                    method.to_owned(),
                    code,
                    e["message"].as_str().unwrap_or_default().to_owned(),
                )
                .into());
            }
            let result = reply.get("result").context("camera RPC missing result")?;
            let code = result["code"].as_i64().unwrap_or(0);
            if code != 0 && !(cleanup && code == ERR_NO_CAMERA) {
                return Err(RpcRejection(
                    method.to_owned(),
                    code,
                    result["message"].as_str().unwrap_or_default().to_owned(),
                )
                .into());
            }
            tracing::debug!(method, "camera RPC succeeded");
            return Ok(result.clone());
        }
    })
    .await
    .with_context(|| format!("camera RPC {method} timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperclix_proto::messages::camera::{hardware_association_reply, metadata_response};

    #[tokio::test]
    async fn stream_uses_command_or_waits_for_the_matching_direct_endpoint() -> Result<()> {
        use crate::session::tests::{queue_inbound, ready_lan_pair};
        let (session, _peer) = ready_lan_pair().await;
        let cmd = Ipv4Addr::LOCALHOST;
        let stream = Ipv4Addr::new(127, 0, 0, 2);
        let wait = Duration::from_secs(1);
        assert!(
            stream_channel(&session, cmd, cmd, Duration::ZERO)
                .await?
                .is_none()
        );
        for early in [true, false] {
            let mut select = std::pin::pin!(stream_channel(&session, cmd, stream, wait));
            if !early {
                assert!(futures_util::poll!(&mut select).is_pending());
            }
            let incoming =
                queue_inbound(&session, service::CAMERA_P2P, LinkKind::Direct, stream).await?;
            let ch = select.await?.unwrap();
            assert_eq!(ch.id(), incoming.id());
            assert_eq!(ch.bind_target(), incoming.bind_target());
            ch.close();
        }
        let wrong = queue_inbound(&session, service::CAMERA_P2P, LinkKind::Lan, stream).await?;
        assert!(stream_channel(&session, cmd, stream, wait).await.is_err());
        assert!(wrong.is_closed());
        assert!(
            stream_channel(&session, cmd, stream, Duration::ZERO)
                .await
                .is_err()
        );
        session.close().await
    }

    #[tokio::test]
    async fn only_the_metadata_query_repeats() -> Result<()> {
        let (client, peer) = crate::session::channel::loopback_pair().await?;
        let (replies, reverse) = broadcast::channel(1);
        let mut rx = MetadataRx {
            local: client.subscribe(),
            reverse,
        };
        let mut incoming = peer.subscribe();
        let opts = CameraOptions {
            timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let hardware = associate_hardware(&client, &mut rx, "pc", 4, &opts);
        let respond = async {
            let first = incoming.recv().await?;
            let retry = incoming.recv().await?;
            assert!(
                matches!((first, retry), (ChannelEvent::Data(a), ChannelEvent::Data(b)) if a == b)
            );
            let data =
                metadata_response("phone", 1, 1, QUERY_REPLY, 0, vec![HardwareInfo::default()]);
            // The phone can answer the query on its own channel, then bind on ours.
            replies.send(CameraEnvelope::decode(data.as_slice())?)?;
            let ChannelEvent::Data(bind) = incoming.recv().await? else {
                bail!("missing bind request")
            };
            assert_eq!(
                CameraEnvelope::decode(&*bind)?.body.unwrap().action(),
                BIND_REQUEST
            );
            assert!(
                tokio::time::timeout(QUERY_RETRY + Duration::from_millis(200), incoming.recv())
                    .await
                    .is_err()
            );
            peer.send(&hardware_association_reply(
                "phone",
                1,
                BIND_REPLY,
                vec![],
                5,
            ))
            .await
        };
        tokio::try_join!(hardware, respond)?;
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_monitor_signals_closed_on_remote_channel_or_unbind() -> Result<()> {
        assert!(is_remote_camera_close_rpc(
            br#"{"jsonrpc":"2.0","method":"rpcCamera.onDisconnected"}"#
        ));
        assert!(!is_remote_camera_close_rpc(
            br#"{"jsonrpc":"2.0","id":1,"result":{"code":0}}"#
        ));

        let (cmd_tx, _) = broadcast::channel::<ChannelEvent>(4);
        let (meta_tx, _) = broadcast::channel::<ChannelEvent>(4);
        let (rev_tx, _) = broadcast::channel::<CameraEnvelope>(4);
        let (closed_tx, mut closed_rx) = watch::channel(false);
        let task = spawn_disconnect_monitor(
            "cam-0".into(),
            cmd_tx.subscribe(),
            meta_tx.subscribe(),
            rev_tx.subscribe(),
            None,
            closed_tx.clone(),
        );
        let unbind = CameraEnvelope::decode(
            hardware_association_reply(
                "phone",
                1,
                UNBIND_REQUEST,
                vec![HardwareInfo {
                    id: Some("cam-0".into()),
                    ..Default::default()
                }],
                0,
            )
            .as_slice(),
        )?;
        assert!(is_remote_hardware_release(&unbind, "cam-0"));
        assert!(!is_remote_hardware_release(&unbind, "cam-1"));
        rev_tx.send(unbind)?;
        tokio::time::timeout(Duration::from_secs(1), closed_rx.wait_for(|&c| c)).await??;
        assert!(*closed_tx.borrow());
        task.await?;
        Ok(())
    }
}

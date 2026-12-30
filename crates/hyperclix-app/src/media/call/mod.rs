//! Bidirectional 16 kHz mono WFD RTSP/RTP + AES-128-ECB call audio wired to `sys::audio`.
mod codec;

use self::codec::{AudioTsDemuxer, AudioTsMuxer, aes_ecb_decrypt, aes_ecb_encrypt};
use crate::{
    media::{
        CALL_AUDIO_FRAME_BYTES, CALL_AUDIO_RATE,
        wfd::{
            rtsp::{self, RtspMessage, WfdRtspSink, parse_rtsp},
            stream::rtp_payload,
        },
    },
    sys::audio::{CallAudioIn, CallAudioOut},
};
use anyhow::{Context, Result, ensure};
use hyperclix_core::{
    CallAudioRequest, MicEndpoint,
    net::{self, NetBindTarget},
};
use rand::RngCore;
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    task::JoinHandle,
};
use zeroize::Zeroizing;

const SOURCE_SESSION_ID: &str = "10001";
const RTSP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RTP_RECV_BUF_BYTES: usize = 256 * 1024;

struct TaskGuard(Option<JoinHandle<()>>);

impl TaskGuard {
    fn stop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Owns the per-session voice call audio manager handling `CallAudioRequest` messages from Core.
pub struct CallAudio {
    task: TaskGuard,
}

impl CallAudio {
    pub fn start() -> (Self, mpsc::Sender<CallAudioRequest>) {
        let (tx, rx) = mpsc::channel(16);
        let task = tokio::spawn(run_manager(rx));
        (
            Self {
                task: TaskGuard(Some(task)),
            },
            tx,
        )
    }

    pub fn stop(&mut self) {
        self.task.stop();
    }
}

async fn run_manager(mut rx: mpsc::Receiver<CallAudioRequest>) {
    let mut speaker = TaskGuard(None);
    let mut mic = TaskGuard(None);
    let mic_muted = Arc::new(AtomicBool::new(false));

    while let Some(req) = rx.recv().await {
        match req {
            CallAudioRequest::OpenSpeaker {
                local_ip,
                bind_target,
                peer_ip,
                port,
                key,
                reply,
                ..
            } => {
                speaker.stop();
                match start_sink(local_ip, &bind_target, peer_ip, port, key).await {
                    Ok(handle) => {
                        speaker = TaskGuard(Some(handle));
                        let _ = reply.send(Ok(()));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            CallAudioRequest::CloseSpeaker => speaker.stop(),
            CallAudioRequest::OpenMicrophone {
                local_ip,
                bind_target,
                reply,
            } => {
                mic.stop();
                match start_source(local_ip, &bind_target, Arc::clone(&mic_muted)).await {
                    Ok((endpoint, handle)) => {
                        mic = TaskGuard(Some(handle));
                        let _ = reply.send(Ok(endpoint));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            CallAudioRequest::CloseMicrophone => mic.stop(),
            CallAudioRequest::SetMicMuted(muted) => {
                mic_muted.store(muted, Ordering::Release);
            }
            CallAudioRequest::StopAll => {
                speaker.stop();
                mic.stop();
                mic_muted.store(false, Ordering::Release);
            }
        }
    }
    speaker.stop();
    mic.stop();
}

async fn start_sink(
    local_ip: Ipv4Addr,
    bind_target: &NetBindTarget,
    peer_ip: Ipv4Addr,
    peer_port: u16,
    key: Zeroizing<[u8; 16]>,
) -> Result<JoinHandle<()>> {
    let rtsp = net::connect_tcp_timeout(
        local_ip,
        peer_ip,
        peer_port,
        Some(bind_target),
        RTSP_CONNECT_TIMEOUT,
    )
    .await?;
    let (rtp, rtcp, _) =
        net::bind_udp_pair(local_ip, Some(bind_target), false, Some(RTP_RECV_BUF_BYTES)).await?;
    Ok(tokio::spawn(async move {
        if let Err(err) = run_sink(rtsp, rtp, rtcp, peer_ip, key).await {
            tracing::warn!("call audio speaker sink ended: {err:#}");
        }
    }))
}

async fn start_source(
    local_ip: Ipv4Addr,
    bind_target: &NetBindTarget,
    mic_muted: Arc<AtomicBool>,
) -> Result<(MicEndpoint, JoinHandle<()>)> {
    let listener = net::bind_tcp_listener(local_ip, 0, Some(bind_target))
        .context("bind WFD call audio source listener")?;
    let port = listener.local_addr()?.port();
    let mut raw_key = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut raw_key);
    let key = Zeroizing::new(raw_key);
    let task_key = key.clone();
    let target = bind_target.clone();
    let handle = tokio::spawn(async move {
        if let Err(err) = run_source(listener, local_ip, target, task_key, mic_muted).await {
            tracing::warn!("call audio mic source ended: {err:#}");
        }
    });
    Ok((MicEndpoint { port, key }, handle))
}

async fn run_sink(
    mut socket: TcpStream,
    rtp: UdpSocket,
    rtcp: UdpSocket,
    peer: Ipv4Addr,
    key: Zeroizing<[u8; 16]>,
) -> Result<()> {
    let rtp_port = rtp.local_addr()?.port();
    let rtcp_port = rtcp.local_addr()?.port();
    let output = CallAudioOut::start(CALL_AUDIO_RATE, CALL_AUDIO_FRAME_BYTES).await?;
    let mut demuxer = AudioTsDemuxer::default();
    let url = format!(
        "rtsp://{peer}:{}/wfd1.0/streamid=0",
        socket.peer_addr()?.port()
    );
    let mut rtsp_sink = WfdRtspSink::call_audio(rtp_port, rtcp_port, url);
    let mut buf = Vec::new();
    let mut tcp_chunk = [0u8; 4096];
    let mut udp_chunk = [0u8; 4096];
    let mut decrypt_errs = 0u32;

    loop {
        tokio::select! {
            n = socket.read(&mut tcp_chunk) => {
                let n = n?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tcp_chunk[..n]);
                let mut teardown = false;
                while let Some(msg) = parse_rtsp(&mut buf)? {
                    if rtsp_sink.handle(&mut socket, &msg, || {}).await? {
                        teardown = true;
                        break;
                    }
                }
                if teardown {
                    break;
                }
            }
            pkt = rtp.recv_from(&mut udp_chunk) => {
                let (n, from) = pkt?;
                if from.ip() != IpAddr::V4(peer) || n < 12 {
                    continue;
                }
                let Ok(payload) = rtp_payload(&udp_chunk[..n]) else {
                    continue;
                };
                for enc_frame in demuxer.feed_rtp_payload(payload) {
                    match aes_ecb_decrypt(&enc_frame, &key) {
                        Ok(pcm) => output.push_pcm(&pcm),
                        Err(err) => {
                            decrypt_errs += 1;
                            if decrypt_errs <= 3 {
                                tracing::warn!("call speaker frame decrypt failed: {err:#}");
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

async fn run_source(
    listener: TcpListener,
    local_ip: Ipv4Addr,
    bind_target: NetBindTarget,
    key: Zeroizing<[u8; 16]>,
    mic_muted: Arc<AtomicBool>,
) -> Result<()> {
    let (mut socket, peer_addr) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
        .await
        .context("timed out waiting for peer call audio RTSP client")??;
    let IpAddr::V4(peer_ip) = peer_addr.ip() else {
        return Ok(());
    };
    let (udp, _rtcp, server_rtp_port) =
        net::bind_udp_pair(local_ip, Some(&bind_target), true, None).await?;
    let mut state = SourceRtspState::new(local_ip, server_rtp_port);
    let mut buf = Vec::new();
    let Some(client_rtp_port) = negotiate_source_rtsp(&mut socket, &mut state, &mut buf).await?
    else {
        return Ok(());
    };
    let dst = SocketAddr::from((peer_ip, client_rtp_port));
    stream_mic_audio(
        &mut socket,
        &udp,
        dst,
        &key,
        mic_muted,
        &mut state.seq,
        &mut buf,
    )
    .await
}

struct SourceRtspState {
    pres_url: String,
    server_rtp_port: u16,
    client_rtp_port: u16,
    seq: u32,
    sent: BTreeMap<u32, String>,
}

enum SourceStep {
    Continue,
    Playing,
    Teardown,
}

impl SourceRtspState {
    fn new(local_ip: Ipv4Addr, server_rtp_port: u16) -> Self {
        Self {
            pres_url: format!("rtsp://{local_ip}/wfd1.0/streamid=0"),
            server_rtp_port,
            client_rtp_port: 0,
            seq: 0,
            sent: BTreeMap::new(),
        }
    }

    async fn handle(&mut self, socket: &mut TcpStream, msg: &RtspMessage) -> Result<SourceStep> {
        if msg.start.starts_with("RTSP/") {
            let cseq: u32 = msg
                .headers
                .get("cseq")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            match self.sent.remove(&cseq).as_deref() {
                Some("OPTIONS") => {
                    self.send_param(
                        socket,
                        "GET_PARAMETER",
                        "GET_PARAMETER",
                        "wfd_audio_codecs\r\nwfd_audio_codecs_v2\r\nwfd_client_rtp_ports\r\n",
                    )
                    .await?;
                }
                Some("GET_PARAMETER") => {
                    parse_m3_rtp_ports(&msg.body, &mut self.client_rtp_port);
                    let audio_v2 = pick_source_audio_v2(&msg.body);
                    let body = format!(
                        "wfd_audio_codecs_v2: {audio_v2}\r\n\
                         wfd_presentation_URL: {} none\r\n\
                         wfd_client_rtp_ports: RTP/AVP/UDP;unicast {} 0 mode=play\r\n",
                        self.pres_url, self.client_rtp_port
                    );
                    self.send_param(socket, "SET_PARAMETER", "SET_PARAMETER_CAPS", &body)
                        .await?;
                }
                Some("SET_PARAMETER_CAPS") => {
                    self.send_param(
                        socket,
                        "SET_PARAMETER",
                        "SET_PARAMETER_TRIGGER",
                        "wfd_trigger_method: SETUP\r\n",
                    )
                    .await?;
                }
                _ => {}
            }
            return Ok(SourceStep::Continue);
        }

        let method = msg.start.split_whitespace().next().unwrap_or("");
        let cseq = msg
            .headers
            .get("cseq")
            .cloned()
            .unwrap_or_else(|| "1".into());
        match method {
            "OPTIONS" => {
                rtsp::send_ok(
                    socket,
                    cseq,
                    &[(
                        "Public",
                        "org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER"
                            .into(),
                    )],
                    "",
                )
                .await?;
            }
            "SETUP" => {
                if let Some(transport) = msg.headers.get("transport")
                    && let Some(p) = parse_client_port(transport)
                {
                    self.client_rtp_port = p;
                }
                rtsp::send_ok(
                    socket,
                    cseq,
                    &[
                        ("Session", SOURCE_SESSION_ID.into()),
                        (
                            "Transport",
                            format!(
                                "RTP/AVP/UDP;unicast;client_port={}-{};server_port={}-{}",
                                self.client_rtp_port,
                                self.client_rtp_port.saturating_add(1),
                                self.server_rtp_port,
                                self.server_rtp_port + 1
                            ),
                        ),
                    ],
                    "",
                )
                .await?;
            }
            "PLAY" => {
                rtsp::send_ok(socket, cseq, &[("Session", SOURCE_SESSION_ID.into())], "").await?;
                return Ok(SourceStep::Playing);
            }
            "TEARDOWN" => {
                let _ = rtsp::send_ok(socket, cseq, &[], "").await;
                return Ok(SourceStep::Teardown);
            }
            _ => rtsp::send_ok(socket, cseq, &[], "").await?,
        }
        Ok(SourceStep::Continue)
    }

    async fn send_param(
        &mut self,
        socket: &mut TcpStream,
        method: &str,
        tag: &str,
        body: &str,
    ) -> Result<()> {
        self.seq += 1;
        self.sent.insert(self.seq, tag.into());
        rtsp::send(
            socket,
            &format!("{method} rtsp://localhost/wfd1.0 RTSP/1.0"),
            &[("CSeq", self.seq.to_string())],
            body,
        )
        .await
    }
}

async fn negotiate_source_rtsp(
    socket: &mut TcpStream,
    state: &mut SourceRtspState,
    buf: &mut Vec<u8>,
) -> Result<Option<u16>> {
    rtsp::send_request(
        socket,
        &mut state.seq,
        &mut state.sent,
        "OPTIONS",
        "*",
        vec![("Require", "org.wfa.wfd1.0".into())],
    )
    .await?;

    let mut tcp_chunk = [0u8; 4096];
    loop {
        let n = socket.read(&mut tcp_chunk).await?;
        ensure!(n > 0, "peer closed call source RTSP before PLAY");
        buf.extend_from_slice(&tcp_chunk[..n]);
        while let Some(msg) = parse_rtsp(buf)? {
            match state.handle(socket, &msg).await? {
                SourceStep::Continue => {}
                SourceStep::Teardown => return Ok(None),
                SourceStep::Playing => {
                    ensure!(
                        state.client_rtp_port != 0,
                        "peer did not negotiate client RTP port"
                    );
                    return Ok(Some(state.client_rtp_port));
                }
            }
        }
    }
}

async fn stream_mic_audio(
    socket: &mut TcpStream,
    udp: &UdpSocket,
    dst: SocketAddr,
    key: &[u8; 16],
    mic_muted: Arc<AtomicBool>,
    seq: &mut u32,
    buf: &mut Vec<u8>,
) -> Result<()> {
    let (_input, mut pcm_rx) =
        CallAudioIn::start(CALL_AUDIO_RATE, CALL_AUDIO_FRAME_BYTES, mic_muted).await?;
    let mut muxer = AudioTsMuxer::new(rand::random());
    let started_at = Instant::now();
    let mut logged_send_err = false;
    let mut tcp_chunk = [0u8; 4096];
    let mut keepalive = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(10),
        Duration::from_secs(10),
    );
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                *seq += 1;
                let _ = rtsp::send(
                    socket,
                    "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0",
                    &[("CSeq", seq.to_string()), ("Session", SOURCE_SESSION_ID.into())],
                    "",
                ).await;
            }
            n = socket.read(&mut tcp_chunk) => {
                let n = n?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tcp_chunk[..n]);
                while let Some(msg) = parse_rtsp(buf)? {
                    if msg.start.starts_with("TEARDOWN") {
                        let cseq = msg.headers.get("cseq").cloned().unwrap_or_else(|| "1".into());
                        let _ = rtsp::send_ok(socket, cseq, &[], "").await;
                        return Ok(());
                    }
                }
            }
            maybe_pcm = pcm_rx.recv() => {
                let Some(pcm) = maybe_pcm else { break };
                let encrypted = aes_ecb_encrypt(&pcm, key);
                let pts_us = started_at.elapsed().as_micros() as u64;
                for pkt in muxer.packetize(&encrypted, pts_us) {
                    if let Err(err) = udp.send_to(&pkt, dst).await
                        && !logged_send_err
                    {
                        logged_send_err = true;
                        tracing::warn!("call mic RTP send failed: {err}");
                    }
                }
            }
        }
    }
    Ok(())
}

fn parse_m3_rtp_ports(body: &str, client_rtp_port: &mut u16) {
    for line in body.lines() {
        if let Some(rest) = line.trim().strip_prefix("wfd_client_rtp_ports:")
            && let Some(p) = rest
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
        {
            *client_rtp_port = p;
            return;
        }
    }
}

fn pick_source_audio_v2(m3_body: &str) -> &'static str {
    for line in m3_body.lines() {
        if let Some(rest) = line.trim().strip_prefix("wfd_audio_codecs_v2:") {
            let masks: Vec<u32> = rest
                .split_whitespace()
                .filter_map(|t| t.parse::<u32>().ok())
                .collect();
            if masks.get(4).is_some_and(|m| m & 16 != 0) {
                return "4 4";
            }
            if masks.first().is_some_and(|m| m & 16 != 0) {
                return "0 4";
            }
        }
    }
    "4 4"
}

fn parse_client_port(transport: &str) -> Option<u16> {
    for part in transport.split(';') {
        if let Some(val) = part.trim().strip_prefix("client_port=") {
            return val.split('-').next()?.trim().parse().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[test]
    fn picks_raw_or_lpcm_16khz_mono_from_m3_bitmasks() {
        assert_eq!(
            pick_source_audio_v2("wfd_audio_codecs_v2: 0 0 0 0 16\r\n"),
            "4 4"
        );
        assert_eq!(
            pick_source_audio_v2("wfd_audio_codecs_v2: 16 0 0 0 0\r\n"),
            "0 4"
        );
        assert_eq!(
            pick_source_audio_v2("wfd_audio_codecs_v2: 63 2 0 0 63\r\n"),
            "4 4"
        );
    }

    #[test]
    fn parses_transport_client_port() {
        assert_eq!(
            parse_client_port("RTP/AVP/UDP;unicast;client_port=50000-50001"),
            Some(50000)
        );
        assert_eq!(parse_client_port("RTP/AVP/UDP;unicast"), None);
    }

    #[tokio::test]
    async fn call_audio_manager_opens_mic_and_completes_source_rtsp_handshake() {
        let (mut manager, tx) = CallAudio::start();
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(CallAudioRequest::OpenMicrophone {
            local_ip: Ipv4Addr::LOCALHOST,
            bind_target: NetBindTarget::default(),
            reply: reply_tx,
        })
        .await
        .unwrap();
        let endpoint = reply_rx.await.unwrap().unwrap();
        assert_ne!(endpoint.port, 0);
        assert!(endpoint.key.iter().any(|&b| b != 0));

        // Drive our shared WfdRtspSink against the live CallAudio source listener over loopback.
        let mut client = net::connect_tcp_timeout(
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::LOCALHOST,
            endpoint.port,
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let mut sink = WfdRtspSink::call_audio(
            51200,
            51201,
            format!("rtsp://127.0.0.1:{}/wfd1.0/streamid=0", endpoint.port),
        );
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut playing = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !playing {
                let n = client.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
                while let Some(msg) = parse_rtsp(&mut buf).unwrap() {
                    sink.handle(&mut client, &msg, || playing = true)
                        .await
                        .unwrap();
                }
            }
        })
        .await
        .expect("call audio source M1..M7 handshake must reach PLAY");
        assert!(sink.has_session());

        sink.teardown(&mut client).await;
        tx.send(CallAudioRequest::StopAll).await.unwrap();
        manager.stop();
    }
}

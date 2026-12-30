//! RTSP/1.0 framing and shared WFD M1..M7 Sink state machine (screen, camera, and call speaker).
use super::stream::CAMERA_WFD_PROTECTION;
use anyhow::{Context, Result, ensure};
use hyperclix_core::CameraFeed;
use std::collections::BTreeMap;
use tokio::{io::AsyncWriteExt, net::TcpStream};

const MAX_RTSP_HEADER_BYTES: usize = 64 * 1024;
const MAX_RTSP_BODY_BYTES: usize = 1024 * 1024;

pub(crate) struct RtspMessage {
    pub(crate) start: String,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: String,
}

pub(crate) fn parse_rtsp(buffer: &mut Vec<u8>) -> Result<Option<RtspMessage>> {
    let Some(head) = buffer.windows(4).position(|b| b == b"\r\n\r\n") else {
        ensure!(
            buffer.len() <= MAX_RTSP_HEADER_BYTES,
            "RTSP header exceeds 64 KiB safety limit without terminator: {} bytes",
            buffer.len()
        );
        return Ok(None);
    };
    ensure!(
        head <= MAX_RTSP_HEADER_BYTES,
        "RTSP header exceeds 64 KiB safety limit: {head} bytes"
    );
    let text = std::str::from_utf8(&buffer[..head])?;
    let mut lines = text.split("\r\n");
    let start = lines.next().unwrap_or("").to_owned();
    let headers: BTreeMap<_, _> = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
        })
        .collect();
    let length = headers
        .get("content-length")
        .map(|v| v.parse::<usize>())
        .transpose()?
        .unwrap_or(0);
    ensure!(
        length <= MAX_RTSP_BODY_BYTES,
        "RTSP Content-Length exceeds safety limit: {length}"
    );
    let end = head.saturating_add(4).saturating_add(length);
    if buffer.len() < end {
        return Ok(None);
    }
    let body = String::from_utf8_lossy(&buffer[head + 4..end]).into_owned();
    buffer.drain(..end);
    Ok(Some(RtspMessage {
        start,
        headers,
        body,
    }))
}

pub(crate) async fn send(
    socket: &mut TcpStream,
    start: &str,
    headers: &[(&str, String)],
    body: &str,
) -> Result<()> {
    let mut message = format!("{start}\r\n");
    for (key, value) in headers {
        message.push_str(&format!("{key}: {value}\r\n"));
    }
    if !body.is_empty() {
        message.push_str("Content-Type: text/parameters\r\n");
    }
    message.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    socket.write_all(message.as_bytes()).await?;
    Ok(())
}

pub(crate) async fn send_ok(
    socket: &mut TcpStream,
    cseq: String,
    extra: &[(&str, String)],
    body: &str,
) -> Result<()> {
    let mut headers = Vec::with_capacity(extra.len() + 1);
    headers.push(("CSeq", cseq));
    headers.extend_from_slice(extra);
    send(socket, "RTSP/1.0 200 OK", &headers, body).await
}

pub(crate) async fn send_request(
    socket: &mut TcpStream,
    sequence: &mut u32,
    sent: &mut BTreeMap<u32, String>,
    method: &str,
    url: &str,
    extra: Vec<(&str, String)>,
) -> Result<()> {
    *sequence += 1;
    sent.insert(*sequence, method.to_owned());
    let mut headers = vec![("CSeq", sequence.to_string())];
    headers.extend(extra);
    send(socket, &format!("{method} {url} RTSP/1.0"), &headers, "").await
}

fn camera_wfd_video_formats(width: u32, height: u32) -> &'static str {
    // Match the negotiated camera preview resolution strictly so the peer encoder
    // does not pick a higher WFD mode than the configured camera surface.
    match (width, height) {
        (1280, 720) => "28 00 03 1f 00000060 00000000 00000000 00 0000 0000 00 none none",
        (1920, 1080) => "40 00 03 1f 00000180 00000000 00000000 00 0000 0000 00 none none",
        (640, 480) => "00 00 03 1f 00000001 00000000 00000000 00 0000 0000 00 none none",
        _ => "40 00 03 1f 0001ffff 1fffffff 00000fff 00 0000 0000 00 none none",
    }
}

fn media_capabilities(port: u16, camera: Option<&CameraFeed>) -> BTreeMap<&'static str, String> {
    let video_formats = match camera {
        Some(feed) => camera_wfd_video_formats(feed.width, feed.height),
        // CEA bits 5..=8: 720p30/60 and 1080p30/60, native 1080p60 (0x40), H.264 level up to 4.2 (0x1f).
        None => "40 00 03 1f 000001e0 00000000 00000000 00 0000 0000 00 none none",
    };
    let mut caps = BTreeMap::from([
        ("wfd_audio_codecs", "AAC 00000001 00".to_owned()),
        ("wfd_audio_codecs_v2", "0 2 0 0".into()),
        ("wfd_video_formats", video_formats.into()),
        (
            "wfd_client_rtp_ports",
            format!("RTP/AVP/UDP;unicast {port} 0 mode=play"),
        ),
        ("wfd_content_protection", "none".into()),
        ("wfd_display_edid", "none".into()),
        ("wfd_coupled_sink", "00 none".into()),
        ("wfd_connector_type", "05".into()),
        ("wfd_uibc_capability", "none".into()),
        ("wfd_uibc_setting", "disable".into()),
        ("wfd_standby_resume_capability", "none".into()),
        ("wfd_3d_video_formats", "none".into()),
    ]);
    if camera.is_some() {
        caps.insert("wfd_content_SP_protection", CAMERA_WFD_PROTECTION.into());
    }
    caps
}

fn call_audio_capabilities(port: u16) -> BTreeMap<&'static str, String> {
    BTreeMap::from([
        ("wfd_audio_codecs", "LPCM 00000002 00".to_owned()),
        // Bit 4 (16) selects 16 kHz / 16-bit mono PCM for LPCM (index 0) and RAW (index 4).
        ("wfd_audio_codecs_v2", "16 0 0 0 16".into()),
        ("wfd_video_formats", "none".into()),
        (
            "wfd_client_rtp_ports",
            format!("RTP/AVP/UDP;unicast {port} 0 mode=play"),
        ),
        ("wfd_content_protection", "none".into()),
        ("wfd_content_SP_protection", "0 0 0 0 0 0 0 0".into()),
        ("wfd_coupled_sink", "00 none".into()),
        ("wfd_connector_type", "05".into()),
    ])
}

/// Shared WFD M1..M7 RTSP Sink state machine used by both video/camera and voice-call sinks.
pub(crate) struct WfdRtspSink {
    caps: BTreeMap<&'static str, String>,
    public_methods: &'static str,
    play_range: Option<&'static str>,
    rtp_port: u16,
    rtcp_port: u16,
    url: String,
    sequence: u32,
    sent: BTreeMap<u32, String>,
    session: Option<String>,
    options_sent: bool,
    setup_sent: bool,
}

impl WfdRtspSink {
    pub(crate) fn media(
        rtp_port: u16,
        rtcp_port: u16,
        url: String,
        camera: Option<&CameraFeed>,
    ) -> Self {
        Self {
            caps: media_capabilities(rtp_port, camera),
            public_methods: "org.wfa.wfd1.0, OPTIONS, GET_PARAMETER, SET_PARAMETER",
            play_range: None,
            rtp_port,
            rtcp_port,
            url,
            sequence: 0,
            sent: BTreeMap::new(),
            session: None,
            options_sent: false,
            setup_sent: false,
        }
    }

    pub(crate) fn call_audio(rtp_port: u16, rtcp_port: u16, url: String) -> Self {
        Self {
            caps: call_audio_capabilities(rtp_port),
            public_methods: "org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER",
            play_range: Some("npt=now-"),
            rtp_port,
            rtcp_port,
            url,
            sequence: 0,
            sent: BTreeMap::new(),
            session: None,
            options_sent: false,
            setup_sent: false,
        }
    }

    pub(crate) fn has_session(&self) -> bool {
        self.session.is_some()
    }

    pub(crate) async fn send_idr_request(&mut self, socket: &mut TcpStream) -> Result<()> {
        let Some(session) = self.session.clone() else {
            return Ok(());
        };
        self.sequence += 1;
        self.sent.insert(self.sequence, "SET_PARAMETER".into());
        send(
            socket,
            &format!("SET_PARAMETER {} RTSP/1.0", self.url),
            &[("CSeq", self.sequence.to_string()), ("Session", session)],
            "wfd_idr_request\r\n",
        )
        .await?;
        tracing::debug!(cseq = self.sequence, "sent WFD IDR keyframe request");
        Ok(())
    }

    pub(crate) async fn teardown(&mut self, socket: &mut TcpStream) {
        let Some(session) = self.session.take() else {
            return;
        };
        let _ = send_request(
            socket,
            &mut self.sequence,
            &mut self.sent,
            "TEARDOWN",
            &self.url,
            vec![("Session", session)],
        )
        .await;
    }

    /// Handle an incoming RTSP message. Returns `Ok(true)` if the peer ended the session.
    pub(crate) async fn handle(
        &mut self,
        socket: &mut TcpStream,
        message: &RtspMessage,
        on_play_started: impl FnOnce(),
    ) -> Result<bool> {
        if message.start.starts_with("RTSP/") {
            let status = message.start.split_whitespace().nth(1).unwrap_or("");
            let cseq = message
                .headers
                .get("cseq")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            let method = self.sent.remove(&cseq);
            if method.as_deref() == Some("SET_PARAMETER") {
                tracing::debug!(cseq, status, "WFD keyframe request response");
                return Ok(false);
            }
            if method.as_deref() == Some("TEARDOWN") {
                return Ok(true);
            }
            ensure!(status == "200", "RTSP rejected: {}", message.start);
            match method.as_deref() {
                Some("SETUP") => {
                    let session = message
                        .headers
                        .get("session")
                        .context("RTSP SETUP omitted Session")?
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    ensure!(!session.is_empty(), "RTSP SETUP returned empty Session");
                    let transport = message
                        .headers
                        .get("transport")
                        .map(String::as_str)
                        .unwrap_or("");
                    tracing::info!(
                        session = %session,
                        transport,
                        "WFD RTSP SETUP accepted"
                    );
                    self.session = Some(session.clone());
                    let mut extra = Vec::with_capacity(2);
                    if let Some(range) = self.play_range {
                        extra.push(("Range", range.to_owned()));
                    }
                    extra.push(("Session", session));
                    send_request(
                        socket,
                        &mut self.sequence,
                        &mut self.sent,
                        "PLAY",
                        &self.url,
                        extra,
                    )
                    .await?;
                }
                Some("PLAY") => {
                    tracing::info!(
                        rtp_port = self.rtp_port,
                        rtcp_port = self.rtcp_port,
                        "WFD RTSP PLAY started"
                    );
                    on_play_started();
                }
                _ => {}
            }
            return Ok(false);
        }

        let method = message.start.split_whitespace().next().unwrap_or("");
        let cseq = message
            .headers
            .get("cseq")
            .cloned()
            .unwrap_or_else(|| "0".into());
        match method {
            "OPTIONS" => {
                send_ok(
                    socket,
                    cseq,
                    &[("Public", self.public_methods.to_owned())],
                    "",
                )
                .await?;
                if !self.options_sent {
                    send_request(
                        socket,
                        &mut self.sequence,
                        &mut self.sent,
                        "OPTIONS",
                        "*",
                        vec![("Require", "org.wfa.wfd1.0".into())],
                    )
                    .await?;
                    self.options_sent = true;
                }
            }
            "GET_PARAMETER" => {
                let mut body = String::new();
                for line in message.body.lines() {
                    let name = line.split(':').next().unwrap_or("").trim();
                    if let Some(value) = self.caps.get(name) {
                        body.push_str(&format!("{name}: {value}\r\n"));
                    }
                }
                send_ok(socket, cseq, &[], &body).await?;
            }
            "SET_PARAMETER" => {
                let values: BTreeMap<_, _> = message
                    .body
                    .lines()
                    .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim(), v.trim())))
                    .collect();
                if let Some(fmt) = values.get("wfd_video_formats") {
                    tracing::info!(wfd_video_formats = *fmt, "WFD peer selected video format");
                }
                if let Some(value) = values.get("wfd_presentation_URL")
                    && let Some(url) = value.split_whitespace().next()
                    && url.starts_with("rtsp://")
                {
                    self.url = url.to_owned();
                }
                send_ok(socket, cseq, &[], "").await?;
                if let Some(trigger) = values.get("wfd_trigger_method") {
                    if trigger.eq_ignore_ascii_case("SETUP") && !self.setup_sent {
                        send_request(
                            socket,
                            &mut self.sequence,
                            &mut self.sent,
                            "SETUP",
                            &self.url,
                            vec![(
                                "Transport",
                                format!(
                                    "RTP/AVP/UDP;unicast;client_port={}-{}",
                                    self.rtp_port, self.rtcp_port
                                ),
                            )],
                        )
                        .await?;
                        self.setup_sent = true;
                    } else if trigger.eq_ignore_ascii_case("TEARDOWN") {
                        tracing::info!("peer triggered WFD RTSP TEARDOWN");
                        self.teardown(socket).await;
                        return Ok(true);
                    }
                }
            }
            "TEARDOWN" => {
                tracing::info!("peer sent WFD RTSP TEARDOWN");
                let _ = send_ok(socket, cseq, &[], "").await;
                self.session = None;
                return Ok(true);
            }
            _ => send_ok(socket, cseq, &[], "").await?,
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rtsp_handles_partial_complete_and_oversized_messages() {
        let mut buf = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nContent-Length: 5\r\n\r\nhel".to_vec();
        assert!(parse_rtsp(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"lo");
        let msg = parse_rtsp(&mut buf).unwrap().unwrap();
        assert_eq!(msg.start, "RTSP/1.0 200 OK");
        assert_eq!(msg.headers.get("cseq").map(String::as_str), Some("3"));
        assert_eq!(msg.body, "hello");
        assert!(buf.is_empty());

        let mut bad = b"RTSP/1.0 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\n".to_vec();
        assert!(parse_rtsp(&mut bad).is_err());

        let mut huge_header = vec![b'A'; MAX_RTSP_HEADER_BYTES + 1];
        assert!(parse_rtsp(&mut huge_header).is_err());
    }

    #[test]
    fn camera_wfd_formats_match_requested_resolution() {
        assert!(camera_wfd_video_formats(1280, 720).starts_with("28 00 03 1f 00000060 "));
        assert!(camera_wfd_video_formats(1920, 1080).starts_with("40 00 03 1f 00000180 "));
        assert!(camera_wfd_video_formats(640, 480).starts_with("00 00 03 1f 00000001 "));
        let mirror = media_capabilities(5000, None);
        assert!(
            mirror
                .get("wfd_video_formats")
                .is_some_and(|v| v.starts_with("40 00 03 1f 000001e0 "))
        );
    }

    #[tokio::test]
    async fn rtsp_handle_signals_teardown_on_peer_trigger_and_request() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (mut client, (mut _server, _)) =
            tokio::try_join!(TcpStream::connect(addr), listener.accept()).unwrap();

        let mut sink = WfdRtspSink::media(5000, 5001, "rtsp://127.0.0.1/wfd1.0".into(), None);
        sink.session = Some("42".into());
        let mut raw = b"SET_PARAMETER rtsp://127.0.0.1/wfd1.0 RTSP/1.0\r\nCSeq: 9\r\nContent-Length: 29\r\n\r\nwfd_trigger_method: TEARDOWN\n".to_vec();
        let msg = parse_rtsp(&mut raw).unwrap().unwrap();
        assert!(sink.handle(&mut client, &msg, || {}).await.unwrap());

        let mut raw_td = b"TEARDOWN rtsp://127.0.0.1/wfd1.0 RTSP/1.0\r\nCSeq: 10\r\n\r\n".to_vec();
        let msg_td = parse_rtsp(&mut raw_td).unwrap().unwrap();
        assert!(sink.handle(&mut client, &msg_td, || {}).await.unwrap());
    }
}

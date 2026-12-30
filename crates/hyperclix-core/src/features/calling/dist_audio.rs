//! `DistAudioService` JSON-RPC 2.0 server.
use crate::{
    net::NetBindTarget,
    session::{Channel, ChannelEvent, Session},
};
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hyperclix_proto::{
    messages::calling::{DistAudioObject, DistAudioParams, parse_dist_audio_param},
    service,
};
use serde_json::{Value as Json, json};
use std::net::Ipv4Addr;
use tokio::sync::{broadcast, mpsc, oneshot};
use zeroize::Zeroizing;

const CALL_SAMPLE_RATE: u32 = 16_000;
const CALL_CHANNELS: u32 = 1;
const CALL_BITS: u32 = 16;

/// Local RTSP/RTP microphone endpoint allocated by the Phase 3 media engine.
pub struct MicEndpoint {
    pub port: u16,
    pub key: Zeroizing<[u8; 16]>,
}

/// Signaling requests emitted by `DistAudioService` to the Phase 3 in-process media layer.
pub enum CallAudioRequest {
    OpenSpeaker {
        local_ip: Ipv4Addr,
        bind_target: NetBindTarget,
        peer_ip: Ipv4Addr,
        port: u16,
        key: Zeroizing<[u8; 16]>,
        sample_rate: u32,
        channels: u32,
        bit_depth: u32,
        reply: oneshot::Sender<Result<()>>,
    },
    CloseSpeaker,
    OpenMicrophone {
        local_ip: Ipv4Addr,
        bind_target: NetBindTarget,
        reply: oneshot::Sender<Result<MicEndpoint>>,
    },
    CloseMicrophone,
    SetMicMuted(bool),
    StopAll,
}

pub(super) async fn run_dist_audio(
    session: Session,
    audio_tx: Option<mpsc::Sender<CallAudioRequest>>,
) {
    while let Ok(ch) = session.accept_channel(service::DIST_AUDIO).await {
        serve_rpc(&ch, audio_tx.as_ref()).await;
        ch.close();
        if let Some(tx) = &audio_tx {
            let _ = tx.send(CallAudioRequest::StopAll).await;
        }
    }
}

async fn serve_rpc(ch: &Channel, audio_tx: Option<&mpsc::Sender<CallAudioRequest>>) {
    let mut rx = ch.subscribe();
    loop {
        let data = match rx.recv().await {
            Ok(ChannelEvent::Data(b)) => b,
            Ok(ChannelEvent::Closed(_)) | Err(broadcast::error::RecvError::Closed) => break,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
        };
        let Ok(req) = serde_json::from_slice::<Json>(&data) else {
            continue;
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Json::as_str).unwrap_or("");
        let params = req.get("params").unwrap_or(&Json::Null);
        let reply = dispatch_rpc(ch, method, params, audio_tx).await;
        if let Some(id) = id {
            let env = match reply {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err(err) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32000, "message": format!("{err:#}") }
                }),
            };
            if let Ok(bytes) = serde_json::to_vec(&env)
                && ch.send(&bytes).await.is_err()
            {
                break;
            }
        }
    }
}

async fn dispatch_rpc(
    ch: &Channel,
    method: &str,
    params: &Json,
    audio_tx: Option<&mpsc::Sender<CallAudioRequest>>,
) -> Result<Json> {
    let short = method.rsplit('.').next().unwrap_or(method);
    match short {
        "openSpeaker" => {
            let obj = parse_dist_audio_param(params)?;
            open_speaker(ch, obj, audio_tx).await?;
            Ok(Json::Bool(true))
        }
        "startSpeakerStream" | "startMicrophoneStream" => Ok(Json::Bool(true)),
        "stopSpeakerStream" | "closeSpeaker" => {
            if let Some(tx) = audio_tx {
                let _ = tx.send(CallAudioRequest::CloseSpeaker).await;
            }
            Ok(Json::Bool(true))
        }
        "openMicrophone" => {
            let p = open_mic(ch, audio_tx).await?;
            Ok(serde_json::to_value(p)?)
        }
        "stopMicrophoneStream" | "closeMicrophone" => {
            if let Some(tx) = audio_tx {
                let _ = tx.send(CallAudioRequest::CloseMicrophone).await;
            }
            Ok(Json::Bool(true))
        }
        _ => Ok(Json::Bool(false)),
    }
}

async fn open_speaker(
    ch: &Channel,
    obj: DistAudioObject,
    audio_tx: Option<&mpsc::Sender<CallAudioRequest>>,
) -> Result<()> {
    let p = obj.params.context("openSpeaker missing params")?;
    let peer_ip: Ipv4Addr = p.ip.as_deref().context("openSpeaker missing ip")?.parse()?;
    ensure!(p.port != 0, "openSpeaker port is zero");
    let raw = STANDARD.decode(
        p.encrypt_key
            .as_deref()
            .context("openSpeaker missing encryptKey")?,
    )?;
    let key: [u8; 16] = raw
        .try_into()
        .map_err(|_| anyhow!("openSpeaker encryptKey must be 16 bytes"))?;
    let tx = audio_tx.context("call audio backend not attached")?;
    let (reply, rx) = oneshot::channel();
    tx.send(CallAudioRequest::OpenSpeaker {
        local_ip: ch.local_ip(),
        bind_target: ch.bind_target().clone(),
        peer_ip,
        port: p.port,
        key: Zeroizing::new(key),
        sample_rate: p.sample_rate,
        channels: p.channels,
        bit_depth: p.bit_depth,
        reply,
    })
    .await
    .map_err(|_| anyhow!("call audio backend closed"))?;
    rx.await
        .map_err(|_| anyhow!("call audio backend dropped"))?
}

async fn open_mic(
    ch: &Channel,
    audio_tx: Option<&mpsc::Sender<CallAudioRequest>>,
) -> Result<DistAudioParams> {
    let tx = audio_tx.context("call audio backend not attached")?;
    let (reply, rx) = oneshot::channel();
    let local_ip = ch.local_ip();
    tx.send(CallAudioRequest::OpenMicrophone {
        local_ip,
        bind_target: ch.bind_target().clone(),
        reply,
    })
    .await
    .map_err(|_| anyhow!("call audio backend closed"))?;
    let ep = rx
        .await
        .map_err(|_| anyhow!("call audio backend dropped"))??;
    Ok(DistAudioParams {
        bit_depth: CALL_BITS,
        channels: CALL_CHANNELS,
        dynamic_change: false,
        encrypt_key: Some(STANDARD.encode(*ep.key)),
        ip: Some(local_ip.to_string()),
        port: ep.port,
        sample_rate: CALL_SAMPLE_RATE,
    })
}

//! Cross-device calling control state (`relayCall`) & distributed audio signaling.
mod dist_audio;

pub use dist_audio::{CallAudioRequest, MicEndpoint};

use crate::{
    account::LOCAL_DEVICE_TYPE,
    session::{Channel, ChannelEvent, CoreEvent, Session},
};
use anyhow::{Context, Result, bail, ensure};
use hyperclix_proto::{
    epoch_ms,
    messages::calling::{
        CallOperate, RELAY_SERVICE_VERSION, RelayCallInfoRequest, RelayCallStateIdleRequest,
        RelayCallStateRequest, RelayFrame, RelayOperateRequest, RelayReleaseRequest, RelayResponse,
        RelayRingRequest, RelayTransferRequest, dist_audio_hardware, release_reason, telecom_state,
    },
    service,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallPhase {
    Ringing,
    Active,
    Holding,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallDirection {
    Incoming,
    Transferred,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallSnapshot {
    pub number: String,
    pub contact_name: Option<String>,
    pub host_device_name: String,
    pub phase: CallPhase,
    pub direction: CallDirection,
    pub connected_at_ms: Option<u64>,
    pub mic_muted: bool,
}

/// Active calling signaling controller (`relayCall` + `DistAudioService` + virtual audio metadata).
#[derive(Clone)]
pub struct CallController {
    inner: Arc<CallInner>,
}

struct CallInner {
    session: Session,
    state: watch::Sender<Option<CallSnapshot>>,
    relay_ch: Mutex<Option<Channel>>,
    pending: Mutex<HashMap<u32, oneshot::Sender<RelayResponse>>>,
    audio_tx: Option<mpsc::Sender<CallAudioRequest>>,
    mic_muted: AtomicBool,
    next_id: AtomicU32,
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for CallInner {
    fn drop(&mut self) {
        if let Some(ch) = self.relay_ch.get_mut().take() {
            ch.close();
        }
        let tasks = self.tasks.get_mut().unwrap_or_else(|e| e.into_inner());
        if !tasks.is_empty() {
            for t in tasks.drain(..) {
                t.abort();
            }
            publish_audio(&self.session, false);
        }
    }
}

impl CallController {
    /// Publish calling services and start relay + distributed audio signaling loops.
    pub async fn start(
        session: &Session,
        audio_tx: Option<mpsc::Sender<CallAudioRequest>>,
    ) -> Result<Self> {
        set_calling_services(session, true).await?;
        publish_audio(session, true);
        let (state, _) = watch::channel(None);
        let inner = Arc::new(CallInner {
            session: session.clone(),
            state,
            relay_ch: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            audio_tx: audio_tx.clone(),
            mic_muted: AtomicBool::new(false),
            next_id: AtomicU32::new(10_000),
            tasks: std::sync::Mutex::new(Vec::new()),
        });
        let relay_task = tokio::spawn(relay_loop(session.clone(), Arc::downgrade(&inner)));
        let audio_task = tokio::spawn(dist_audio::run_dist_audio(session.clone(), audio_tx));
        inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend([relay_task, audio_task]);
        Ok(Self { inner })
    }

    pub fn current(&self) -> Option<CallSnapshot> {
        self.inner.state.borrow().clone()
    }

    pub async fn answer(&self) -> Result<()> {
        self.operate(CallOperate::Answer).await
    }

    pub async fn reject(&self) -> Result<()> {
        let res = self.operate(CallOperate::Reject).await;
        clear_call(&self.inner).await;
        res
    }

    pub async fn hangup(&self) -> Result<()> {
        let res = self.operate(CallOperate::Disconnect).await;
        clear_call(&self.inner).await;
        res
    }

    pub async fn hold(&self) -> Result<()> {
        self.operate(CallOperate::Hold).await
    }

    pub async fn unhold(&self) -> Result<()> {
        self.operate(CallOperate::Unhold).await
    }

    pub async fn silence(&self) -> Result<()> {
        self.operate(CallOperate::Silence).await
    }

    pub async fn transfer_to_phone(&self) -> Result<()> {
        let number = self.current().map(|c| c.number).context("no active call")?;
        let req = RelayReleaseRequest {
            address: number,
            request_device_id: self.inner.session.account().short_id(),
            release_type: release_reason::RELAY_END,
        };
        let id = self.inner.next_method_id();
        let frame = RelayFrame::request("release", id, &req)?;
        let res = self.send_req(id, &frame.encode()).await.map(|_| ());
        clear_call(&self.inner).await;
        res
    }

    pub fn set_mic_muted(&self, muted: bool) {
        self.inner.mic_muted.store(muted, Ordering::Release);
        if let Some(tx) = &self.inner.audio_tx {
            let _ = tx.try_send(CallAudioRequest::SetMicMuted(muted));
        }
        update_call(&self.inner, |slot| {
            if let Some(c) = slot.as_mut() {
                c.mic_muted = muted;
            }
        });
    }

    pub async fn stop(&self) {
        let tasks: Vec<_> = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        if tasks.is_empty() {
            return;
        }
        for t in tasks {
            t.abort();
            let _ = t.await;
        }
        self.inner.pending.lock().await.clear();
        clear_call(&self.inner).await;
        if let Some(ch) = self.inner.relay_ch.lock().await.take() {
            ch.close();
        }
        publish_audio(&self.inner.session, false);
        let _ = set_calling_services(&self.inner.session, false).await;
    }

    async fn operate(&self, op: CallOperate) -> Result<()> {
        let number = self.current().map(|c| c.number).context("no active call")?;
        let req = RelayOperateRequest {
            address: number,
            request_device_id: self.inner.session.account().short_id(),
            operate_type: op as i32,
        };
        let id = self.inner.next_method_id();
        let frame = RelayFrame::request("operate", id, &req)?;
        self.send_req(id, &frame.encode()).await.map(|_| ())
    }

    async fn send_req(&self, id: u32, text: &str) -> Result<RelayResponse> {
        let ch = self
            .inner
            .relay_ch
            .lock()
            .await
            .clone()
            .filter(|c| !c.is_closed())
            .context("relayCall channel is not open")?;
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);
        if let Err(err) = ch.send(text.as_bytes()).await {
            self.inner.pending.lock().await.remove(&id);
            return Err(err);
        }
        let resp = match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => bail!("relayCall channel closed before reply"),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                bail!("relayCall reply timed out");
            }
        };
        ensure!(resp.code == 200, "peer rejected relayCall: {}", resp.msg);
        Ok(resp)
    }
}

impl CallInner {
    fn next_method_id(&self) -> u32 {
        10_000 + (self.next_id.fetch_add(1, Ordering::Relaxed) % 45_000)
    }
}

fn publish_audio(session: &Session, enabled: bool) {
    let hardware = session.hardware();
    let devices = if enabled {
        dist_audio_hardware(
            &session.account().short_id(),
            hardware.local_name(),
            u64::from(LOCAL_DEVICE_TYPE),
        )
    } else {
        Vec::new()
    };
    hardware.set_local_devices(devices);
    session.update_summary(|s| s.calling_enabled = enabled);
}

async fn set_calling_services(session: &Session, enabled: bool) -> Result<()> {
    let relay = enabled.then(|| RELAY_SERVICE_VERSION.to_vec());
    let empty = enabled.then(Vec::new);
    let meta_ver = if enabled { vec![1, 0] } else { vec![0, 0] };
    for (id, data) in [
        (service::CALL_RELAY_PC, relay),
        (service::DIST_AUDIO, empty),
        (service::PUBLIC_METADATA_VERSION, Some(meta_ver)),
    ] {
        let (app, name) = service::parts(id);
        session.set_service(app, name, data).await?;
    }
    Ok(())
}

fn set_call(inner: &CallInner, next: Option<CallSnapshot>) {
    inner.state.send_replace(next.clone());
    inner.session.emit(CoreEvent::CallUpdated {
        session_id: inner.session.id().to_owned(),
        call: next,
    });
}

fn update_call(inner: &CallInner, f: impl FnOnce(&mut Option<CallSnapshot>)) {
    inner.state.send_modify(f);
    let snap = inner.state.borrow().clone();
    inner.session.emit(CoreEvent::CallUpdated {
        session_id: inner.session.id().to_owned(),
        call: snap,
    });
}

async fn clear_call(inner: &CallInner) {
    if let Some(tx) = &inner.audio_tx {
        let _ = tx.send(CallAudioRequest::StopAll).await;
    }
    inner.mic_muted.store(false, Ordering::Release);
    set_call(inner, None);
}

async fn relay_loop(session: Session, weak: Weak<CallInner>) {
    let mut active: Option<(Channel, broadcast::Receiver<ChannelEvent>)> = None;
    loop {
        // Only the session may be held while waiting for the next inbound event.
        let accepted = tokio::select! {
            result = session.accept_channel(service::CALL_RELAY_PC) => result,
            event = async { active.as_mut().unwrap().1.recv().await }, if active.is_some() => {
                let Some(inner) = weak.upgrade() else { break };
                let (ch, _) = active.as_ref().unwrap();
                match event {
                    Ok(ChannelEvent::Data(data)) if handle_frame(&inner, ch, &data).await => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    _ => {}
                }
                let id = ch.id();
                active = None;
                on_closed(&inner, id).await;
                continue;
            }
        };
        let Ok(ch) = accepted else { break };
        let Some(inner) = weak.upgrade() else {
            ch.close();
            break;
        };
        let rx = ch.subscribe();
        inner.pending.lock().await.clear();
        if let Some(old) = inner.relay_ch.lock().await.replace(ch.clone())
            && old.id() != ch.id()
        {
            old.close();
        }
        active = Some((ch, rx));
    }
}

async fn on_closed(inner: &CallInner, closed_id: u32) {
    let mut g = inner.relay_ch.lock().await;
    if g.as_ref().is_some_and(|c| c.id() == closed_id) {
        *g = None;
        drop(g);
        inner.pending.lock().await.clear();
        clear_call(inner).await;
    }
}

async fn handle_frame(inner: &CallInner, ch: &Channel, data: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(data) else {
        return true;
    };
    let Ok(frame) = RelayFrame::decode(text) else {
        return true;
    };
    if frame.is_response {
        if let Some(tx) = inner.pending.lock().await.remove(&frame.method_id)
            && let Ok(resp) = serde_json::from_str::<RelayResponse>(&frame.payload_json)
        {
            let _ = tx.send(resp);
        }
        return true;
    }
    let addr = dispatch_request(inner, &frame).await;
    let resp = RelayResponse::ok(addr, inner.session.account().short_id());
    if let Ok(rep) = RelayFrame::response(&frame.method, frame.method_id, &resp)
        && ch.send(rep.encode().as_bytes()).await.is_err()
    {
        return false;
    }
    true
}

async fn dispatch_request(inner: &CallInner, frame: &RelayFrame) -> String {
    match frame.method.as_str() {
        "ring" => {
            if let Ok(req) = serde_json::from_str::<RelayRingRequest>(&frame.payload_json) {
                let addr = req.address.clone();
                inner.mic_muted.store(false, Ordering::Release);
                set_call(
                    inner,
                    Some(CallSnapshot {
                        number: req.address,
                        contact_name: None,
                        host_device_name: req.host_device_name,
                        phase: CallPhase::Ringing,
                        direction: CallDirection::Incoming,
                        connected_at_ms: None,
                        mic_muted: false,
                    }),
                );
                return addr;
            }
        }
        "transfer" => {
            if let Ok(req) = serde_json::from_str::<RelayTransferRequest>(&frame.payload_json) {
                let addr = req.address.clone();
                let connected = epoch_ms().saturating_sub(req.connect_duration.max(0) as u64);
                inner.mic_muted.store(false, Ordering::Release);
                set_call(
                    inner,
                    Some(CallSnapshot {
                        number: req.address,
                        contact_name: None,
                        host_device_name: req.host_device_name,
                        phase: CallPhase::Active,
                        direction: CallDirection::Transferred,
                        connected_at_ms: Some(connected),
                        mic_muted: false,
                    }),
                );
                return addr;
            }
        }
        "update_call_info" => {
            if let Ok(req) = serde_json::from_str::<RelayCallInfoRequest>(&frame.payload_json) {
                let addr = req.address.clone();
                let name = (!req.contact_name.is_empty()).then_some(req.contact_name);
                update_call(inner, |slot| {
                    if let Some(c) = slot.as_mut()
                        && (c.number == req.address || c.number.is_empty())
                    {
                        c.contact_name = name;
                    }
                });
                return addr;
            }
        }
        "update_call_state" => {
            if let Ok(req) = serde_json::from_str::<RelayCallStateRequest>(&frame.payload_json) {
                let addr = req.address.clone();
                apply_telecom_state(inner, req).await;
                return addr;
            }
        }
        "release" => {
            if let Ok(req) = serde_json::from_str::<RelayReleaseRequest>(&frame.payload_json) {
                clear_call(inner).await;
                return req.address;
            }
        }
        "call_state_idle" => {
            if let Ok(req) = serde_json::from_str::<RelayCallStateIdleRequest>(&frame.payload_json)
            {
                clear_call(inner).await;
                return req.address;
            }
        }
        _ => {}
    }
    String::new()
}

fn next_phase(cur: Option<CallPhase>, state: i32) -> Option<CallPhase> {
    match state {
        telecom_state::INITIALIZING | telecom_state::NEW => cur,
        telecom_state::RINGING => Some(CallPhase::Ringing),
        telecom_state::ACTIVE => Some(CallPhase::Active),
        telecom_state::HOLDING => Some(CallPhase::Holding),
        _ => None,
    }
}

async fn apply_telecom_state(inner: &CallInner, req: RelayCallStateRequest) {
    if req.call_state == telecom_state::DISCONNECTED {
        clear_call(inner).await;
        return;
    }
    let cur = inner.state.borrow().as_ref().map(|c| c.phase);
    let Some(phase) = next_phase(cur, req.call_state) else {
        return;
    };
    update_call(inner, |slot| {
        if let Some(c) = slot.as_mut() {
            c.phase = phase;
            if phase == CallPhase::Active && c.connected_at_ms.is_none() {
                c.connected_at_ms = Some(epoch_ms());
            }
        } else if phase == CallPhase::Ringing {
            *slot = Some(CallSnapshot {
                number: req.address,
                contact_name: None,
                host_device_name: inner.session.summary().display_name,
                phase: CallPhase::Ringing,
                direction: CallDirection::Incoming,
                connected_at_ms: None,
                mic_muted: inner.mic_muted.load(Ordering::Acquire),
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_telecom_call_states() {
        assert_eq!(next_phase(None, telecom_state::INITIALIZING), None);
        assert_eq!(
            next_phase(Some(CallPhase::Ringing), telecom_state::NEW),
            Some(CallPhase::Ringing)
        );
        assert_eq!(
            next_phase(None, telecom_state::RINGING),
            Some(CallPhase::Ringing)
        );
        assert_eq!(
            next_phase(Some(CallPhase::Ringing), telecom_state::ACTIVE),
            Some(CallPhase::Active)
        );
        assert_eq!(
            next_phase(Some(CallPhase::Active), telecom_state::HOLDING),
            Some(CallPhase::Holding)
        );
    }
}

#[cfg(test)]
#[tokio::test]
async fn incoming_listeners_do_not_keep_the_controller_alive() -> Result<()> {
    let (session, _peer) = crate::session::tests::ready_lan_pair().await;
    let controller = CallController::start(&session, None).await?;
    let weak = Arc::downgrade(&controller.inner);
    let tasks: Vec<_> = controller
        .inner
        .tasks
        .lock()
        .unwrap()
        .iter()
        .map(JoinHandle::abort_handle)
        .collect();
    tokio::task::yield_now().await;
    drop(controller);
    assert!(weak.upgrade().is_none());
    assert!(!session.summary().calling_enabled);
    tokio::time::timeout(Duration::from_secs(1), async {
        while tasks.iter().any(|t| !t.is_finished()) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let controller = CallController::start(&session, None).await?;
    controller.stop().await;
    assert!(!session.summary().calling_enabled);
    session.close().await
}

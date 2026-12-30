//! Shared hardware discovery for remote camera binding and local audio endpoints.
use crate::{
    account::LOCAL_DEVICE_TYPE,
    session::{Channel, ChannelEvent},
};
use hyperclix_proto::{
    messages::camera::{
        BIND_REPLY, BIND_REQUEST, CameraEnvelope, HardwareInfo, METADATA_CATEGORY, QUERY_REPLY,
        QUERY_REQUEST, RESET_DEFAULT_REPLY, RESET_DEFAULT_REQUEST, UNBIND_REPLY, UNBIND_REQUEST,
        hardware_association_reply, metadata_response,
    },
    service,
};
use prost::Message as _;
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;

pub(crate) struct HardwareService {
    id: String,
    name: String,
    local_devices: RwLock<Vec<HardwareInfo>>,
    replies: broadcast::Sender<CameraEnvelope>,
}

impl HardwareService {
    pub(crate) fn new(id: String, name: String) -> Arc<Self> {
        Arc::new(Self {
            id,
            name,
            local_devices: RwLock::new(Vec::new()),
            replies: broadcast::channel(16).0,
        })
    }

    pub(super) fn local_name(&self) -> &str {
        &self.name
    }

    pub(super) fn set_local_devices(&self, devices: Vec<HardwareInfo>) {
        *self
            .local_devices
            .write()
            .unwrap_or_else(|e| e.into_inner()) = devices;
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<CameraEnvelope> {
        self.replies.subscribe()
    }

    /// Subscribe before the port response is flushed. The peer can send a query immediately.
    pub(crate) fn accept(self: &Arc<Self>, channel: &Channel) -> bool {
        if channel.service() != service::CAMERA_METADATA {
            return false;
        }
        let rx = channel.subscribe();
        tokio::spawn(self.clone().serve(channel.clone(), rx));
        true
    }

    async fn serve(self: Arc<Self>, channel: Channel, mut rx: broadcast::Receiver<ChannelEvent>) {
        loop {
            let data = match rx.recv().await {
                Ok(ChannelEvent::Data(bytes)) => bytes,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                _ => break,
            };
            let Ok(env) = CameraEnvelope::decode(data.as_slice()) else {
                continue;
            };
            if let Some(reply) = self.handle(env)
                && channel.send(&reply).await.is_err()
            {
                break;
            }
        }
    }

    fn handle(&self, env: CameraEnvelope) -> Option<Vec<u8>> {
        if env.category() != METADATA_CATEGORY {
            return None;
        }
        let body = env.body.as_ref()?;
        let device_type = u64::from(LOCAL_DEVICE_TYPE);
        match body.action() {
            QUERY_REPLY | BIND_REPLY | UNBIND_REPLY | RESET_DEFAULT_REPLY => {
                let _ = self.replies.send(env);
                None
            }
            QUERY_REQUEST => {
                let devices = self
                    .local_devices
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                Some(metadata_response(
                    &self.id,
                    env.seq_id(),
                    device_type,
                    QUERY_REPLY,
                    0,
                    devices,
                ))
            }
            action @ (BIND_REQUEST | UNBIND_REQUEST | RESET_DEFAULT_REQUEST) => {
                if matches!(action, UNBIND_REQUEST | RESET_DEFAULT_REQUEST) {
                    let _ = self.replies.send(env.clone());
                }
                if self
                    .local_devices
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty()
                {
                    return None;
                }
                Some(hardware_association_reply(
                    &self.id,
                    device_type,
                    action + 1,
                    body.hardware.clone(),
                    4,
                ))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        features::calling::CallController,
        session::{channel::loopback_pair, tests::ready_lan_pair},
    };
    use hyperclix_proto::messages::camera::metadata_request;

    #[tokio::test]
    async fn hardware_channel_handles_queries_and_camera_replies_without_calling()
    -> anyhow::Result<()> {
        let (session, _peer) = ready_lan_pair().await;
        let hardware = session.hardware();
        let (pc, phone) = loopback_pair().await?;
        let mut replies = hardware.subscribe();
        let mut incoming = phone.subscribe();
        let task = tokio::spawn(hardware.clone().serve(pc.clone(), pc.subscribe()));
        let mut controller = None;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            for enabled in [false, true, false] {
                if enabled {
                    controller = Some(CallController::start(&session, None).await?);
                } else if let Some(c) = controller.take() {
                    c.stop().await;
                }
                phone.send(&metadata_request("phone", 1)).await?;
                let ChannelEvent::Data(data) = incoming.recv().await? else {
                    anyhow::bail!("hardware channel closed")
                };
                let result = CameraEnvelope::decode(data.as_slice())?;
                assert_eq!(result.seq_id(), 1);
                let body = result.body.unwrap();
                assert_eq!(body.action(), QUERY_REPLY);
                assert_eq!(body.hardware.len(), if enabled { 2 } else { 0 });
                assert!(
                    body.hardware
                        .iter()
                        .all(|h| h.device_name() == hardware.local_name())
                );
            }
            for data in [
                metadata_response("phone", 1, 1, QUERY_REPLY, 0, vec![]),
                hardware_association_reply("phone", 1, BIND_REPLY, vec![], 4),
            ] {
                phone.send(&data).await?;
                assert_eq!(
                    replies.recv().await?,
                    CameraEnvelope::decode(data.as_slice())?
                );
            }
            pc.close();
            task.await?;
            session.close().await
        })
        .await?
    }
}

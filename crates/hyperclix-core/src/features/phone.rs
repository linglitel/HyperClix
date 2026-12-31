//! Phone status and ringer control share one same-account SDK channel.
use crate::{Channel, ChannelEvent, LinkKind, Session, SessionState};
use anyhow::{Context, Result, bail, ensure};
use hyperclix_proto::{
    messages::phone::{self, PhoneReply, QUERY_BATTERY, QUERY_RING},
    service,
};
use std::time::Duration;
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    task::JoinHandle,
    time::{self, MissedTickBehavior},
};

const REFRESH: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(5);

struct RingCommand {
    enabled: bool,
    reply: oneshot::Sender<Result<()>>,
}

pub struct PhoneControl {
    commands: mpsc::Sender<RingCommand>,
    task: JoinHandle<()>,
}

impl PhoneControl {
    pub fn start(session: &Session, local_name: String) -> Option<Self> {
        let summary = session.summary();
        if summary.link_kind == LinkKind::Ble
            || !summary.services.iter().any(|s| s == service::PHONE_CONTROL)
        {
            return None;
        }
        let (commands, rx) = mpsc::channel(1);
        let task = tokio::spawn(monitor(session.clone(), local_name, rx));
        Some(Self { commands, task })
    }

    pub async fn set_ringing(&self, enabled: bool) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.commands
            .try_send(RingCommand { enabled, reply })
            .context("phone control unavailable")?;
        result.await.context("phone control stopped")?
    }
}

impl Drop for PhoneControl {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct ControlLink {
    channel: Channel,
    events: broadcast::Receiver<ChannelEvent>,
}

impl ControlLink {
    async fn open(session: &Session) -> Result<Self> {
        let channel = time::timeout(
            TIMEOUT,
            session.open_channel(service::PHONE_CONTROL, service::TRUST_PAIR, ""),
        )
        .await
        .context("phone control channel timed out")??;
        let events = channel.subscribe();
        Ok(Self { channel, events })
    }

    async fn receive(&mut self, session: &Session) -> Result<Option<PhoneReply>> {
        let data = match self.events.recv().await? {
            ChannelEvent::Data(data) => data,
            ChannelEvent::Closed(reason) => bail!("phone control closed: {reason}"),
        };
        let reply = match phone::decode(&data) {
            Ok(reply) => reply,
            Err(err) => {
                tracing::debug!("ignored invalid phone reply: {err}");
                return Ok(None);
            }
        };
        match reply {
            Some(PhoneReply::Battery(value)) => session.update_summary(|s| s.battery = Some(value)),
            Some(PhoneReply::RingStatus(active)) => {
                session.update_summary(|s| s.ringing = Some(active))
            }
            _ => {}
        }
        Ok(reply)
    }

    async fn ring(&mut self, session: &Session, name: &str, enabled: bool) -> Result<()> {
        ensure!(session.summary().ringing.is_some(), "ringer status unknown");
        self.channel
            .send(&phone::ring_request(enabled, name))
            .await?;
        time::timeout(TIMEOUT, async {
            loop {
                match self.receive(session).await? {
                    Some(PhoneReply::RingAck {
                        enabled: requested,
                        code,
                    }) if requested == enabled => {
                        ensure!(code == 0, "phone rejected ringer command ({code})");
                        session.update_summary(|s| s.ringing = Some(enabled));
                        return Ok(());
                    }
                    Some(PhoneReply::RingStatus(active)) if active == enabled => return Ok(()),
                    _ => {}
                }
            }
        })
        .await
        .context("ringer command timed out")?
    }
}

async fn monitor(session: Session, local_name: String, mut commands: mpsc::Receiver<RingCommand>) {
    let mut refresh = time::interval(REFRESH);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut link: Option<ControlLink> = None;
    loop {
        let command = tokio::select! {
            _ = refresh.tick() => None,
            cmd = commands.recv() => match cmd {
                Some(cmd) => Some(cmd),
                None => break,
            },
            event = async {
                match &mut link {
                    Some(active) => active.receive(&session).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Err(err) = event {
                    tracing::debug!("phone status stream ended: {err}");
                    link = None;
                }
                continue;
            }
        };
        let summary = session.summary();
        if summary.state == SessionState::Disconnected {
            break;
        }
        if link.as_ref().is_none_or(|l| l.channel.is_closed()) {
            match ControlLink::open(&session).await {
                Ok(active) => link = Some(active),
                Err(err) => {
                    if let Some(cmd) = command {
                        let _ = cmd.reply.send(Err(err));
                    } else {
                        tracing::debug!("phone status unavailable: {err}");
                    }
                    continue;
                }
            }
        }
        let Some(active) = link.as_mut() else {
            continue;
        };
        if let Some(cmd) = command {
            let result = active.ring(&session, &local_name, cmd.enabled).await;
            let _ = cmd.reply.send(result);
        } else {
            if summary.services.iter().any(|s| s == service::FIND_DEVICE) {
                let _ = active.channel.send(&QUERY_RING).await;
            }
            let _ = active.channel.send(&QUERY_BATTERY).await;
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn ringer_and_battery_share_a_channel_and_follow_phone_stop() -> Result<()> {
    let (session, _peer) = crate::session::tests::ready_lan_pair().await;
    let (channel, phone) = crate::session::channel::loopback_pair().await?;
    let mut requests = phone.subscribe();
    let mut link = ControlLink {
        events: channel.subscribe(),
        channel,
    };
    time::timeout(TIMEOUT, async {
        phone.send(&[6, 1, 3, 101]).await?;
        link.receive(&session).await?;
        let peer = async {
            let ChannelEvent::Data(bytes) = requests.recv().await? else {
                bail!("expected ringer command");
            };
            assert_eq!(bytes, phone::ring_request(true, "PC"));
            phone.send(&[5, 1, 128, 62, 1]).await?;
            phone.send(&[6, 1, 1, 0]).await?;
            phone.send(&[6, 1, 4, 101]).await
        };
        tokio::try_join!(link.ring(&session, "PC", true), peer)?;
        let summary = session.summary();
        assert_eq!(summary.ringing, Some(true));
        assert_eq!(
            summary.battery,
            Some(phone::Battery {
                percent: 62,
                charging: true
            })
        );
        link.receive(&session).await?;
        assert_eq!(session.summary().ringing, Some(false));
        session.close().await
    })
    .await?
}

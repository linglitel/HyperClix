//! Drag-and-drop file injection into a mirrored Android screen over CAST + HTTPS resource server.
use super::{Screen, resource::ResourceServer};
use crate::session::{Channel, ChannelEvent};
use anyhow::{Context, Result, bail, ensure};
use hyperclix_proto::messages::mirror::{
    DragMsg, FrameDecoder, ScreenUpdate, TYPE_DRAG, TYPE_SCREEN, frame_msg,
};
use prost::Message as _;
use std::{collections::VecDeque, path::PathBuf, time::Duration};
use tokio::sync::broadcast;

const ACT_START: u64 = 0;
const ACT_ENTER: u64 = 1;
const ACT_MOVE: u64 = 3;
const ACT_DROP: u64 = 4;
const ACT_CANCEL: u64 = 5;
const ACT_FINISH: u64 = 6;
const ACT_ACCEPTABLE: u64 = 8;
const ACT_CLEAN: u64 = 9;
const DROP_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug)]
pub struct DropReceipt {
    pub files: usize,
    pub bytes_sent: u64,
}

impl Screen {
    pub async fn drop_files(&self, paths: Vec<PathBuf>, x: i32, y: i32) -> Result<DropReceipt> {
        ensure!(!paths.is_empty(), "no files selected to drop");
        let cfg = self.config();
        ensure!(
            cfg.port != 0 && cfg.configuration != 3,
            "target screen has ended"
        );
        let channel = self.inner.session.open_cast().await?;
        let server = ResourceServer::start(&self.inner.session, &channel, paths).await?;
        let clip = server.clip_data();
        let drag_sid = rand::random::<u64>();
        let mut rx = DragFeed {
            incoming: channel.subscribe(),
            decoder: FrameDecoder::default(),
            queue: VecDeque::new(),
            drag_sid,
            screen_id: cfg.screen_id,
        };
        let res = tokio::time::timeout(DROP_TIMEOUT, async {
            send_drag(
                &channel,
                drag_sid,
                cfg.screen_id,
                ACT_START,
                x,
                y,
                Some(&clip),
            )
            .await?;
            send_drag(
                &channel,
                drag_sid,
                cfg.screen_id,
                ACT_ENTER,
                x,
                y,
                Some(&clip),
            )
            .await?;
            send_drag(&channel, drag_sid, cfg.screen_id, ACT_MOVE, x, y, None).await?;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match rx.next_action().await? {
                        ACT_ACCEPTABLE => return Ok::<(), anyhow::Error>(()),
                        ACT_CANCEL | ACT_CLEAN => bail!("phone cancelled file drop"),
                        _ => {}
                    }
                }
            })
            .await
            .context("target app did not accept file drop")??;
            send_drag(
                &channel,
                drag_sid,
                cfg.screen_id,
                ACT_DROP,
                x,
                y,
                Some(&clip),
            )
            .await?;
            let mut finished = false;
            loop {
                match rx.next_action().await? {
                    ACT_CANCEL => bail!("target app cancelled file drop"),
                    ACT_FINISH => finished = true,
                    ACT_CLEAN => {
                        ensure!(finished, "phone cleaned drop without FINISH");
                        return Ok(());
                    }
                    _ => {}
                }
            }
        })
        .await
        .context("timed out waiting for file drop completion")
        .and_then(|r| r);

        if res.is_err() {
            let _ = send_drag(&channel, drag_sid, cfg.screen_id, ACT_CANCEL, 0, 0, None).await;
            let _ = send_drag(&channel, drag_sid, cfg.screen_id, ACT_CLEAN, 0, 0, None).await;
        }
        let stats = server.close().await;
        res?;
        let (files, completed, bytes_sent) = stats?;
        ensure!(
            completed == files,
            "phone read only {completed}/{files} dropped files"
        );
        Ok(DropReceipt { files, bytes_sent })
    }
}

async fn send_drag(
    ch: &Channel,
    drag_sid: u64,
    screen_id: u32,
    action: u64,
    x: i32,
    y: i32,
    data: Option<&[u8]>,
) -> Result<()> {
    ch.send(&frame_msg(
        TYPE_DRAG,
        &DragMsg {
            session_id: Some(drag_sid),
            screen_id: Some(screen_id),
            action: Some(action),
            x: Some(x),
            y: Some(y),
            data: data.map(Vec::from),
        },
    ))
    .await
}

struct DragFeed {
    incoming: broadcast::Receiver<ChannelEvent>,
    decoder: FrameDecoder,
    queue: VecDeque<u64>,
    drag_sid: u64,
    screen_id: u32,
}

impl DragFeed {
    async fn next_action(&mut self) -> Result<u64> {
        loop {
            if let Some(act) = self.queue.pop_front() {
                return Ok(act);
            }
            let bytes = match self.incoming.recv().await {
                Ok(ChannelEvent::Data(b)) => b,
                Ok(ChannelEvent::Closed(r)) => bail!("drag channel closed: {r}"),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => bail!("drag channel ended"),
            };
            for frame in self.decoder.feed(&bytes)? {
                if frame.message_type == TYPE_SCREEN {
                    let u = ScreenUpdate::decode(frame.payload.as_slice())?;
                    if u.screen_id() == self.screen_id && u.configuration() == 3 {
                        bail!("target screen closed during drop");
                    }
                } else if frame.message_type == TYPE_DRAG {
                    let d = DragMsg::decode(frame.payload.as_slice())?;
                    if d.session_id() == self.drag_sid {
                        self.queue.push_back(d.action());
                    }
                }
            }
        }
    }
}

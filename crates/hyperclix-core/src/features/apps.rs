//! Phone recent app list and icon fetcher over `com.xiaomi.mirror:RecentApps`.
use crate::session::{ChannelEvent, Session};
use anyhow::{Context, Result, bail};
use hyperclix_proto::{
    messages::mirror::{FrameDecoder, TYPE_RECENT_APPS, decode_recent_apps, recent_apps_request},
    service,
};
use std::time::Duration;

const APPS_TIMEOUT: Duration = Duration::from_secs(10);

pub use hyperclix_proto::messages::mirror::RecentApp as PhoneApp;

/// Query the connected phone's recent apps and their raw icon bytes.
pub async fn fetch_recent_apps(session: &Session) -> Result<Vec<PhoneApp>> {
    let channel = tokio::time::timeout(
        APPS_TIMEOUT,
        session.open_channel(service::RECENT_APPS, service::TRUST_PAIR, ""),
    )
    .await
    .context("timed out opening recent-apps channel")??;
    let mut rx = channel.subscribe();
    let res = async {
        channel.send(&recent_apps_request()).await?;
        let mut decoder = FrameDecoder::default();
        loop {
            match rx.recv().await.context("recent-apps event stream ended")? {
                ChannelEvent::Data(bytes) => {
                    for frame in decoder.feed(&bytes)? {
                        if frame.message_type == TYPE_RECENT_APPS {
                            return decode_recent_apps(&frame.payload);
                        }
                    }
                }
                ChannelEvent::Closed(reason) => bail!("recent-apps channel closed: {reason}"),
            }
        }
    };
    let out = tokio::time::timeout(APPS_TIMEOUT, res).await;
    channel.close();
    out.context("timed out waiting for recent apps")?
}

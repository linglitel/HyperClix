//! Logical slots, channel state and pending open requests owned by one session.
use super::{
    channel::{Channel, ChannelCloser, InboundSdk},
    handshake::PeerAuth,
};
use crate::sys::p2p::P2pAdapterInfo;
use anyhow::{Context, Result, anyhow, bail};
use hyperclix_proto::{
    aes_encrypt,
    messages::lyra::{LogicalBody, LogicalEnvelope},
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PhysicalSlot {
    Primary,
    Secondary,
}

pub(super) enum LogicalPhase {
    Syncing,
    Authing(Box<PeerAuth>),
    Active,
}

pub(super) enum LogicalWaiter {
    Channel(oneshot::Sender<Result<Channel>>),
    Upgrade(oneshot::Sender<Result<()>>),
}

impl LogicalWaiter {
    fn fail(self, reason: &str) {
        match self {
            Self::Channel(tx) => drop(tx.send(Err(anyhow!("{reason}")))),
            Self::Upgrade(tx) => drop(tx.send(Err(anyhow!("{reason}")))),
        }
    }

    fn is_closed(&self) -> bool {
        match self {
            Self::Channel(tx) => tx.is_closed(),
            Self::Upgrade(tx) => tx.is_closed(),
        }
    }
}

pub(super) struct LogicalChannel {
    pub(super) physical: PhysicalSlot,
    pub(super) local: u8,
    pub(super) remote: u8,
    pub(super) full: u32,
    pub(super) service: String,
    pub(super) trust: u32,
    pub(super) outbound: bool,
    pub(super) phase: LogicalPhase,
    pub(super) key: Option<Zeroizing<[u8; 32]>>,
    pub(super) pending_request: Option<(Vec<u8>, Option<Vec<u8>>)>,
    pub(super) quick_request: Option<Vec<u8>>,
    pub(super) upgrade_ctx: Option<P2pAdapterInfo>,
    pub(super) sdk_key: Option<Zeroizing<[u8; 32]>>,
    pub(super) pending_port: Option<u64>,
    pub(super) inbound_sdk: Option<InboundSdk>,
    outbound_sdk: Option<ChannelCloser>,
    waiter: Option<LogicalWaiter>,
    opened: Instant,
}

impl LogicalChannel {
    pub(super) fn new(
        physical: PhysicalSlot,
        local: u8,
        remote: u8,
        full: u32,
        service: String,
        trust: u32,
        outbound: bool,
    ) -> Self {
        Self {
            physical,
            local,
            remote,
            full,
            service,
            trust,
            outbound,
            phase: LogicalPhase::Syncing,
            key: None,
            pending_request: None,
            quick_request: None,
            upgrade_ctx: None,
            sdk_key: None,
            pending_port: None,
            inbound_sdk: None,
            outbound_sdk: None,
            waiter: None,
            opened: Instant::now(),
        }
    }

    pub(super) fn key(&self) -> Result<&[u8; 32]> {
        self.key
            .as_deref()
            .context("logical channel missing session key")
    }

    pub(super) fn encode(&self, body: &LogicalBody, encrypted: bool) -> Result<Vec<u8>> {
        let plain = body.encode_inner();
        Ok(LogicalEnvelope {
            local: self.local,
            remote: self.remote,
            full: self.full,
            encrypted,
            body: if encrypted {
                aes_encrypt(self.key()?, &plain)?
            } else {
                plain
            },
        }
        .encode())
    }

    fn fail(&mut self, reason: &str) {
        if let Some(sdk) = self.inbound_sdk.take() {
            sdk.channel.close();
        }
        if let Some(sdk) = &self.outbound_sdk {
            sdk.close();
        }
        if let Some(waiter) = self.waiter.take() {
            waiter.fail(reason);
        }
    }
}

pub(super) struct ChannelTable {
    entries: HashMap<u32, LogicalChannel>,
    next_local_slot: u8,
    timeout: Duration,
}

impl ChannelTable {
    pub(super) fn new(timeout: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            next_local_slot: 1,
            timeout,
        }
    }

    pub(super) fn get(&self, full: u32) -> Result<&LogicalChannel> {
        self.entries.get(&full).context("unknown logical channel")
    }

    pub(super) fn get_mut(&mut self, full: u32) -> Result<&mut LogicalChannel> {
        self.entries
            .get_mut(&full)
            .context("unknown logical channel")
    }

    pub(super) fn by_slot(&self, physical: PhysicalSlot, slot: u8) -> Result<&LogicalChannel> {
        self.entries
            .values()
            .find(|ch| ch.physical == physical && ch.local == slot)
            .with_context(|| format!("data frame for unknown local slot {slot}"))
    }

    pub(super) fn find_networking(&self) -> Option<u32> {
        self.entries
            .values()
            .find(|ch| {
                ch.service == hyperclix_proto::service::NETWORKING
                    && matches!(ch.phase, LogicalPhase::Active)
            })
            .or_else(|| {
                self.entries
                    .values()
                    .find(|ch| ch.service == hyperclix_proto::service::NETWORKING)
            })
            .map(|ch| ch.full)
    }

    pub(super) fn retire_physical(&mut self, physical: PhysicalSlot, reason: &str) -> usize {
        let doomed: Vec<u32> = self
            .entries
            .values()
            .filter(|ch| ch.physical == physical)
            .map(|ch| ch.full)
            .collect();
        for full in &doomed {
            self.fail(*full, reason);
        }
        doomed.len()
    }

    pub(super) fn promote_secondary(&mut self) {
        for ch in self.entries.values_mut() {
            if ch.physical == PhysicalSlot::Secondary {
                ch.physical = PhysicalSlot::Primary;
            }
        }
    }

    pub(super) fn upgrading(&self) -> bool {
        self.entries.values().any(|ch| ch.upgrade_ctx.is_some())
    }

    pub(super) fn insert(&mut self, ch: LogicalChannel) {
        self.entries.insert(ch.full, ch);
    }

    pub(super) fn outbound(
        &mut self,
        service: String,
        trust: u32,
        user_data: Vec<u8>,
        upgrade_query: Option<Vec<u8>>,
        upgrade_ctx: Option<P2pAdapterInfo>,
        waiter: Option<LogicalWaiter>,
    ) -> Result<u32> {
        let local = match self.alloc_outbound_slot() {
            Ok(local) => local,
            Err(err) => {
                if let Some(waiter) = waiter {
                    waiter.fail(&err.to_string());
                }
                return Err(err);
            }
        };
        let full = self.alloc_full_id();
        let mut ch =
            LogicalChannel::new(PhysicalSlot::Primary, local, 0, full, service, trust, true);
        ch.pending_request = Some((user_data, upgrade_query));
        ch.upgrade_ctx = upgrade_ctx;
        ch.waiter = waiter;
        self.insert(ch);
        Ok(full)
    }

    pub(super) fn finish_sdk(&mut self, full: u32, result: Result<Channel>) {
        if let Some(ch) = self.entries.get_mut(&full)
            && let Some(LogicalWaiter::Channel(tx)) = ch.waiter.take()
        {
            ch.outbound_sdk = result.as_ref().ok().map(Channel::closer);
            let failed = result.is_err();
            if tx.send(result).is_err() || failed {
                self.entries.remove(&full);
            }
        }
    }

    pub(super) fn finish_upgrade(&mut self, full: u32, result: Result<()>) {
        if let Some(LogicalWaiter::Upgrade(tx)) =
            self.entries.get_mut(&full).and_then(|ch| ch.waiter.take())
        {
            let _ = tx.send(result);
        }
    }

    pub(super) fn fail(&mut self, full: u32, reason: &str) {
        if let Some(mut ch) = self.entries.remove(&full) {
            ch.fail(reason);
        }
    }

    pub(super) fn close_all(&mut self, reason: &str) {
        for (_, mut ch) in self.entries.drain() {
            ch.fail(reason);
        }
    }

    /// Ordinary inbound listeners and the established networking channel never expire.
    pub(super) fn abandoned(&self, now: Instant) -> Vec<(u32, &'static str)> {
        self.entries
            .values()
            .filter_map(|ch| {
                if ch
                    .outbound_sdk
                    .as_ref()
                    .is_some_and(ChannelCloser::is_closed)
                {
                    Some((ch.full, "outbound SDK channel closed"))
                } else if ch.waiter.as_ref().is_some_and(LogicalWaiter::is_closed) {
                    Some((ch.full, "logical channel request cancelled"))
                } else if (ch.waiter.is_some() || ch.upgrade_ctx.is_some())
                    && now.duration_since(ch.opened) >= self.timeout
                {
                    Some((ch.full, "logical channel request timed out"))
                } else {
                    None
                }
            })
            .collect()
    }

    fn alloc_outbound_slot(&mut self) -> Result<u8> {
        for _ in 0..127 {
            let id = self.next_local_slot;
            self.next_local_slot = if id >= 127 { 1 } else { id + 1 };
            if !self.entries.values().any(|c| c.local == id) {
                return Ok(id);
            }
        }
        bail!("no free outbound logical channel slots")
    }

    pub(super) fn alloc_inbound_slot(&self) -> Result<u8> {
        (128u8..=255)
            .find(|id| !self.entries.values().any(|c| c.local == *id))
            .context("no free inbound logical channel slots")
    }

    fn alloc_full_id(&self) -> u32 {
        loop {
            let id = rand::random::<u32>();
            if id != 0 && !self.entries.contains_key(&id) {
                return id;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperclix_proto::service;

    #[tokio::test]
    async fn peer_release_invalidates_the_delivered_cast_channel() -> Result<()> {
        let mut table = ChannelTable::new(Duration::from_secs(1));
        let (tx, rx) = oneshot::channel();
        let full = table.outbound(
            service::CAST.into(),
            service::TRUST_PAIR,
            vec![],
            None,
            None,
            Some(LogicalWaiter::Channel(tx)),
        )?;
        let (client, _peer) = crate::session::channel::loopback_pair().await?;
        table.finish_sdk(full, Ok(client));
        let cached = rx.await??;
        assert!(!cached.is_closed());
        table.fail(full, "peer closed logical channel");
        assert!(cached.is_closed());
        Ok(())
    }

    #[tokio::test]
    async fn pending_deadline_does_not_reap_listeners_or_networking() -> Result<()> {
        let mut table = ChannelTable::new(Duration::from_secs(1));
        let network = table.outbound("network".into(), 1, vec![], None, None, None)?;
        let listener = LogicalChannel::new(
            PhysicalSlot::Primary,
            128,
            1,
            0,
            "listener".into(),
            1,
            false,
        );
        table.insert(listener);
        let (tx, rx) = oneshot::channel();
        let open = table.outbound(
            "test".into(),
            1,
            vec![],
            None,
            None,
            Some(LogicalWaiter::Channel(tx)),
        )?;
        assert!(table.abandoned(Instant::now()).is_empty());
        let pending = table.abandoned(Instant::now() + Duration::from_secs(2));
        assert_eq!(pending, [(open, "logical channel request timed out")]);
        for (id, reason) in pending {
            table.fail(id, reason);
        }
        assert!(
            rx.await?
                .is_err_and(|e| e.to_string().contains("timed out"))
        );
        assert!(table.get(open).is_err());
        assert!(table.get(network).is_ok());
        assert_eq!(
            table.by_slot(PhysicalSlot::Primary, 128)?.service,
            "listener"
        );
        Ok(())
    }
}

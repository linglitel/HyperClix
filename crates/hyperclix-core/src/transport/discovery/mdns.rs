//! Short-lived DNS-SD browse on the selected IPv4 interface.
use super::{LanAdapter, LanEndpoint, ParsedAppData, parse_app_data};
use crate::net;
use anyhow::Result;
use hickory_proto::{
    op::{Message, MessageType, OpCode, Query},
    rr::{Name, RData, RecordType},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    time::Duration,
};

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
const APP_DATA_PREFIX: &[u8] = b"AppData=";
const SERVICE: &str = "_lyra-mdns._udp.local.";

pub(super) async fn browse(
    adapter: &LanAdapter,
    duration: Duration,
    account_filter: Option<[u8; 2]>,
) -> Result<Vec<LanEndpoint>> {
    let socket = net::bind_multicast(adapter, GROUP, PORT)?;
    let service = Name::from_ascii(SERVICE)?;
    let mut records = Records::default();
    let mut packet = vec![0; u16::MAX as usize];
    let mut retry = tokio::time::interval(Duration::from_secs(1));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let deadline = tokio::time::sleep(duration);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = retry.tick() => {
                socket.send_to(&records.query(&service).to_vec()?, (GROUP, PORT)).await?;
            }
            received = socket.recv_from(&mut packet) => {
                let (len, from) = received?;
                if from.port() == PORT && let Ok(msg) = Message::from_vec(&packet[..len]) {
                    records.apply(&service, msg, adapter.address, account_filter);
                }
            }
        }
    }
    Ok(records.endpoints())
}

// PTR, SRV, TXT and A records can arrive in separate responses and in any order.
#[derive(Default)]
struct Records {
    instances: BTreeSet<Name>,
    targets: BTreeMap<Name, Name>,
    app_data: BTreeMap<Name, ParsedAppData>,
    addresses: BTreeMap<Name, BTreeSet<Ipv4Addr>>,
}

impl Records {
    fn query(&self, service: &Name) -> Message {
        let mut msg = Message::new(0, MessageType::Query, OpCode::Query);
        msg.add_query(Query::query(service.clone(), RecordType::PTR));
        for instance in &self.instances {
            if !self.app_data.contains_key(instance) {
                msg.add_query(Query::query(instance.clone(), RecordType::TXT));
            }
            match self.targets.get(instance) {
                None => {
                    msg.add_query(Query::query(instance.clone(), RecordType::SRV));
                }
                Some(host) if self.addresses.get(host).is_none_or(BTreeSet::is_empty) => {
                    msg.add_query(Query::query(host.clone(), RecordType::A));
                }
                _ => {}
            }
        }
        msg
    }

    fn apply(
        &mut self,
        service: &Name,
        msg: Message,
        local: Ipv4Addr,
        account_filter: Option<[u8; 2]>,
    ) {
        if msg.metadata.message_type != MessageType::Response {
            return;
        }
        for record in msg.answers.into_iter().chain(msg.additionals) {
            let name = record.name;
            let goodbye = record.ttl == 0;
            match record.data {
                RData::PTR(ptr) if name == *service && ptr.0.base_name() == *service => {
                    if goodbye {
                        self.instances.remove(&ptr.0);
                    } else {
                        self.instances.insert(ptr.0);
                    }
                }
                RData::SRV(srv) if name.base_name() == *service => {
                    if goodbye {
                        self.targets.remove(&name);
                    } else {
                        self.targets.insert(name, srv.target);
                    }
                }
                RData::TXT(txt) if name.base_name() == *service => {
                    let mut raw = Vec::new();
                    for part in &txt.txt_data {
                        if let Some((key, data)) = part.split_at_checked(APP_DATA_PREFIX.len())
                            && key.eq_ignore_ascii_case(APP_DATA_PREFIX)
                        {
                            raw.extend_from_slice(data);
                        }
                    }
                    if !goodbye && let Some(data) = parse_app_data(&raw, account_filter) {
                        self.app_data.insert(name, data);
                    } else {
                        self.app_data.remove(&name);
                    }
                }
                RData::A(a) => {
                    let ip = a.0;
                    if ip == local
                        || ip.is_loopback()
                        || ip.is_unspecified()
                        || ip.is_multicast()
                        || ip.is_broadcast()
                    {
                        continue;
                    }
                    let ips = self.addresses.entry(name).or_default();
                    if goodbye {
                        ips.remove(&ip);
                    } else {
                        ips.insert(ip);
                    }
                }
                _ => {}
            }
        }
    }

    fn endpoints(&self) -> Vec<LanEndpoint> {
        let mut by_addr: BTreeMap<(Ipv4Addr, u16), LanEndpoint> = BTreeMap::new();
        for instance in &self.instances {
            let Some(data) = self.app_data.get(instance) else {
                continue;
            };
            let Some(ip) = self
                .targets
                .get(instance)
                .and_then(|host| self.addresses.get(host))
                .and_then(BTreeSet::first)
            else {
                continue;
            };
            let candidate = LanEndpoint {
                ip: *ip,
                port: data.port,
                name: data.name.clone(),
                device_type: data.device_type,
                instance: instance.to_lowercase().to_utf8(),
                advertising_id: data.advertising_id.clone(),
                same_account: data.same_account,
            };
            by_addr
                .entry((*ip, data.port))
                .and_modify(|existing| {
                    if candidate.name.len() > existing.name.len()
                        || (existing.advertising_id.is_none() && candidate.advertising_id.is_some())
                    {
                        *existing = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
        let mut by_adv: BTreeMap<String, LanEndpoint> = BTreeMap::new();
        let mut out = Vec::new();
        for ep in by_addr.into_values() {
            if let Some(adv) = &ep.advertising_id {
                by_adv
                    .entry(adv.clone())
                    .and_modify(|existing| {
                        if ep.name.len() > existing.name.len() {
                            *existing = ep.clone();
                        }
                    })
                    .or_insert(ep);
            } else {
                out.push(ep);
            }
        }
        out.extend(by_adv.into_values());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{sys::net::loopback_adapter, transport::discovery::discover_lan};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use hickory_proto::rr::{
        Record,
        rdata::{A, PTR, SRV, TXT},
    };

    fn responses() -> Result<(Message, Message)> {
        let service = Name::from_ascii(SERVICE)?;
        let instance = Name::from_ascii(format!("Phone.{SERVICE}"))?;
        let host = Name::from_ascii("phone.local.")?;
        let mut ptr = Message::response(0, OpCode::Query);
        ptr.add_answer(Record::from_rdata(
            service,
            120,
            RData::PTR(PTR(instance.clone())),
        ));
        let mut info = Message::response(0, OpCode::Query);
        let wire = STANDARD.encode([0, 0, 3, 0, 0, 0, 0, 2, 1, b'P', 10, 3, 1, 0x88, 0x46]);
        let txt = TXT::try_new(
            [
                format!("appDATA={}", &wire[..8]).into_bytes(),
                format!("AppData={}", &wire[8..]).into_bytes(),
            ]
            .into_iter(),
        )?;
        info.add_answer(Record::from_rdata(instance.clone(), 120, RData::TXT(txt)));
        info.add_additional(Record::from_rdata(
            instance,
            120,
            RData::SRV(SRV::new(0, 0, 1, host.clone())),
        ));
        info.add_additional(Record::from_rdata(
            host.clone(),
            120,
            RData::A(A(Ipv4Addr::LOCALHOST)),
        ));
        info.add_additional(Record::from_rdata(
            host,
            120,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 2))),
        ));
        Ok((ptr, info))
    }

    #[test]
    fn split_records_resolve_in_both_orders_and_goodbye_removes_service() -> Result<()> {
        let service = Name::from_ascii(SERVICE)?;
        let (mut ptr, info) = responses()?;
        let mut records = Records::default();
        records.apply(&service, ptr.clone(), Ipv4Addr::LOCALHOST, None);
        assert!(records.endpoints().is_empty());
        assert_eq!(records.query(&service).queries.len(), 3);
        records.apply(&service, info.clone(), Ipv4Addr::LOCALHOST, None);
        let endpoints = records.endpoints();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].port, 34886);
        assert_eq!(endpoints[0].ip, Ipv4Addr::new(192, 0, 2, 2));
        assert_eq!(records.query(&service).queries.len(), 1);
        let mut early = Records::default();
        early.apply(&service, info, Ipv4Addr::LOCALHOST, None);
        early.apply(&service, ptr.clone(), Ipv4Addr::LOCALHOST, None);
        assert_eq!(early.endpoints(), endpoints);
        ptr.answers[0].ttl = 0;
        early.apply(&service, ptr, Ipv4Addr::LOCALHOST, None);
        assert!(early.endpoints().is_empty());
        Ok(())
    }

    #[test]
    fn duplicate_instances_for_same_endpoint_collapse_into_one() -> Result<()> {
        let service = Name::from_ascii(SERVICE)?;
        let (ptr1, info1) = responses()?;
        let mut records = Records::default();
        records.apply(&service, ptr1, Ipv4Addr::LOCALHOST, None);
        records.apply(&service, info1, Ipv4Addr::LOCALHOST, None);

        let instance2 = Name::from_ascii(format!("Phone2.{SERVICE}"))?;
        let host = Name::from_ascii("phone.local.")?;
        let mut dup = Message::response(0, OpCode::Query);
        dup.add_answer(Record::from_rdata(
            service.clone(),
            120,
            RData::PTR(PTR(instance2.clone())),
        ));
        let wire = STANDARD.encode([
            0, 0, 3, 0, 0, 0, 0, 2, 5, b'P', b'h', b'o', b'n', b'e', 10, 3, 1, 0x88, 0x46,
        ]);
        let txt = TXT::try_new([format!("AppData={wire}").into_bytes()].into_iter())?;
        dup.add_answer(Record::from_rdata(instance2.clone(), 120, RData::TXT(txt)));
        dup.add_additional(Record::from_rdata(
            instance2,
            120,
            RData::SRV(SRV::new(0, 0, 1, host)),
        ));
        records.apply(&service, dup, Ipv4Addr::LOCALHOST, None);

        let endpoints = records.endpoints();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].name, "Phone");
        Ok(())
    }

    #[tokio::test]
    async fn browse_pins_queries_and_receives_multicast_replies() -> Result<()> {
        for invalid in ["", "hc-no-such-if"] {
            assert!(discover_lan(invalid, Duration::ZERO, None).await.is_err());
        }
        let loopback = loopback_adapter();
        let adapter = LanAdapter::resolve(&loopback).await?;
        let peer = net::bind_multicast(&adapter, GROUP, PORT)?;
        let answer = async {
            let mut buf = [0; 1024];
            let (len, from) = peer.recv_from(&mut buf).await?;
            assert_eq!(from.ip(), adapter.address);
            let query = Message::from_vec(&buf[..len])?;
            assert_eq!(query.queries[0].query_type(), RecordType::PTR);
            let (ptr, info) = responses()?;
            for msg in [ptr, info] {
                peer.send_to(&msg.to_vec()?, (GROUP, PORT)).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (endpoints, _) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(
                discover_lan(&loopback, Duration::from_millis(250), None),
                answer
            )
        })
        .await??;
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].name, "P");
        Ok(())
    }
}

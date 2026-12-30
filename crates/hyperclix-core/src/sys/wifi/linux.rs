//! Linux `nl80211` Generic Netlink query for `NL80211_ATTR_INTERFACE_COMBINATIONS`.
use super::WifiConcurrencyInfo;
use netlink_packet_core::{
    DecodeError, DefaultNla, Emitable, NLM_F_DUMP, NLM_F_REQUEST, NLMSG_ALIGNTO,
    NetlinkDeserializable, NetlinkHeader, NetlinkMessage, NetlinkPayload, NetlinkSerializable,
    NlasIterator, parse_u16, parse_u32,
};
use netlink_sys::{Socket, SocketAddr, protocols::NETLINK_GENERIC};
use std::{io, path::Path};

const GENL_ID_CTRL: u16 = 16;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const NL80211_CMD_GET_WIPHY: u8 = 1;
const NL80211_ATTR_WIPHY: u16 = 1;
const NL80211_ATTR_INTERFACE_COMBINATIONS: u16 = 120;
const NL80211_ATTR_SPLIT_WIPHY_DUMP: u16 = 174;
const NL80211_IFTYPE_STATION: u16 = 2;
const NL80211_IFACE_LIMIT_MAX: u16 = 1;
const NL80211_IFACE_LIMIT_TYPES: u16 = 2;
const NL80211_IFACE_COMB_LIMITS: u16 = 1;
const NL80211_IFACE_COMB_MAXNUM: u16 = 2;
const NL80211_IFACE_COMB_NUM_CHANNELS: u16 = 4;

/// Reject ephemeral group devices and addresses before persisting user selections.
pub fn validate_station(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.contains('/')
        || id.chars().any(char::is_control)
        || id.parse::<std::net::IpAddr>().is_ok()
        || id.starts_with("p2p-dev-")
        || id.starts_with("hcp2p")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid or temporary adapter ID",
        ));
    }
    Ok(())
}

pub(crate) fn is_station(id: &str) -> bool {
    Path::new("/sys/class/net")
        .join(id)
        .join("phy80211")
        .exists()
}

pub(super) fn probe_wifi_concurrency(adapter_id: &str) -> io::Result<WifiConcurrencyInfo> {
    validate_station(adapter_id)?;
    let index = Path::new("/sys/class/net")
        .join(adapter_id)
        .join("phy80211/index");
    let phy = std::fs::read_to_string(index)?
        .trim()
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let (max_m, max_c) = query_wiphy(phy)?;
    let ok = max_m >= 2;
    Ok(WifiConcurrencyInfo {
        max_managed_concurrent: max_m,
        max_channels: max_c,
        supports_concurrent_p2p: ok,
        detail: if ok {
            format!(
                "{adapter_id} · Supports {max_m} concurrent managed interfaces ({max_c} ch, P2P supported)"
            )
        } else {
            format!(
                "{adapter_id} · Hardware supports {max_m} managed interface(s); concurrent P2P unavailable"
            )
        },
    })
}

#[derive(Debug)]
struct GenlMsg {
    family: u16,
    cmd: u8,
    attrs: Vec<u8>,
}

impl NetlinkSerializable for GenlMsg {
    fn message_type(&self) -> u16 {
        self.family
    }
    fn buffer_len(&self) -> usize {
        4 + self.attrs.len()
    }
    fn serialize(&self, buf: &mut [u8]) {
        buf[..4].copy_from_slice(&[self.cmd, 1, 0, 0]);
        buf[4..].copy_from_slice(&self.attrs);
    }
}

impl NetlinkDeserializable for GenlMsg {
    type Error = DecodeError;
    fn deserialize(h: &NetlinkHeader, p: &[u8]) -> Result<Self, DecodeError> {
        if p.len() < 4 {
            return Err(DecodeError::from("truncated genl header"));
        }
        Ok(Self {
            family: h.message_type,
            cmd: p[0],
            attrs: p[4..].to_vec(),
        })
    }
}

fn emit_nlas(nlas: &[DefaultNla]) -> Vec<u8> {
    let mut buf = vec![0u8; nlas.buffer_len()];
    nlas.emit(&mut buf);
    buf
}

fn genl_call(
    sock: &Socket,
    flags: u16,
    seq: u32,
    family: u16,
    cmd: u8,
    attrs: &[DefaultNla],
    mut on_msg: impl FnMut(&GenlMsg) -> bool,
) -> io::Result<()> {
    let mut hdr = NetlinkHeader::default();
    hdr.flags = flags;
    hdr.sequence_number = seq;
    let mut req = NetlinkMessage::new(
        hdr,
        NetlinkPayload::InnerMessage(GenlMsg {
            family,
            cmd,
            attrs: emit_nlas(attrs),
        }),
    );
    req.finalize();
    let mut tx = vec![0u8; req.buffer_len()];
    req.serialize(&mut tx);
    sock.send(&tx, 0)?;
    for _ in 0..256 {
        let (rx, _) = sock.recv_from_full()?;
        let mut off = 0;
        while off < rx.len() {
            let msg = NetlinkMessage::<GenlMsg>::deserialize(&rx[off..])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let step = (msg.header.length as usize).next_multiple_of(NLMSG_ALIGNTO as usize);
            if step == 0 {
                break;
            }
            off += step;
            match msg.payload {
                NetlinkPayload::Done(_) => return Ok(()),
                NetlinkPayload::Error(e) => {
                    return e
                        .code
                        .map_or(Ok(()), |c| Err(io::Error::from_raw_os_error(-c.get())));
                }
                NetlinkPayload::InnerMessage(ref g) if on_msg(g) => return Ok(()),
                _ => {}
            }
        }
        if flags & NLM_F_DUMP == 0 {
            break;
        }
    }
    Ok(())
}

fn query_wiphy(phy: u32) -> io::Result<(u32, u32)> {
    let mut sock = Socket::new(NETLINK_GENERIC)?;
    sock.bind_auto()?;
    sock.connect(&SocketAddr::new(0, 0))?;
    let mut fam = None;
    genl_call(
        &sock,
        NLM_F_REQUEST,
        1,
        GENL_ID_CTRL,
        CTRL_CMD_GETFAMILY,
        &[DefaultNla::new(
            CTRL_ATTR_FAMILY_NAME,
            b"nl80211\0".to_vec(),
        )],
        |g| {
            fam = NlasIterator::new(&g.attrs)
                .flatten()
                .find(|n| n.kind() == CTRL_ATTR_FAMILY_ID)
                .and_then(|n| parse_u16(n.value()).ok());
            fam.is_some()
        },
    )?;
    let fam = fam.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "nl80211 not found"))?;
    let mut selected = None;
    genl_call(
        &sock,
        NLM_F_REQUEST | NLM_F_DUMP,
        2,
        fam,
        NL80211_CMD_GET_WIPHY,
        &[
            DefaultNla::new(NL80211_ATTR_WIPHY, phy.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_ATTR_SPLIT_WIPHY_DUMP, Vec::new()),
        ],
        |g| {
            if g.family != fam {
                return false;
            }
            let (mut idx, mut comb) = (None, None);
            for n in NlasIterator::new(&g.attrs).flatten() {
                if n.kind() == NL80211_ATTR_WIPHY {
                    idx = parse_u32(n.value()).ok();
                } else if n.kind() == NL80211_ATTR_INTERFACE_COMBINATIONS {
                    comb = Some(n);
                }
            }
            if idx == Some(phy) {
                let entry = selected.get_or_insert((1u32, 1u32));
                if let Some(c) = comb {
                    *entry = (*entry).max(parse_combinations(c.value()));
                }
            }
            false
        },
    )?;
    selected
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "selected Wi-Fi adapter not found"))
}

fn parse_combinations(bytes: &[u8]) -> (u32, u32) {
    let mut best = (1u32, 1u32);
    for comb in NlasIterator::new(bytes).flatten() {
        let (mut max_total, mut ch, mut managed) = (0u32, 1u32, 0u32);
        for f in NlasIterator::new(comb.value()).flatten() {
            match f.kind() {
                NL80211_IFACE_COMB_MAXNUM => {
                    max_total = parse_u32(f.value()).unwrap_or(max_total);
                }
                NL80211_IFACE_COMB_NUM_CHANNELS => {
                    ch = parse_u32(f.value()).unwrap_or(ch);
                }
                NL80211_IFACE_COMB_LIMITS => {
                    for lim in NlasIterator::new(f.value()).flatten() {
                        let (mut lmax, mut sta) = (0u32, false);
                        for lf in NlasIterator::new(lim.value()).flatten() {
                            if lf.kind() == NL80211_IFACE_LIMIT_MAX {
                                lmax = parse_u32(lf.value()).unwrap_or(0);
                            } else if lf.kind() == NL80211_IFACE_LIMIT_TYPES {
                                sta = NlasIterator::new(lf.value())
                                    .flatten()
                                    .any(|t| t.kind() == NL80211_IFTYPE_STATION);
                            }
                        }
                        if sta {
                            managed = managed.saturating_add(lmax);
                        }
                    }
                }
                _ => {}
            }
        }
        let m = if max_total > 0 {
            managed.min(max_total)
        } else {
            managed
        };
        best = best.max((m, ch.max(1)));
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_and_temporary_wifi_interfaces() {
        for id in ["", "p2p-dev-wlan0", "hcp2p0", "invalid/id"] {
            assert!(validate_station(id).is_err());
        }
        assert!(validate_station("wlan1").is_ok());
    }

    #[test]
    fn parses_nl80211_combinations() {
        let types = emit_nlas(&[DefaultNla::new(NL80211_IFTYPE_STATION, vec![])]);
        let lim = emit_nlas(&[
            DefaultNla::new(NL80211_IFACE_LIMIT_MAX, 2u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_LIMIT_TYPES, types),
        ]);
        let comb = emit_nlas(&[
            DefaultNla::new(
                NL80211_IFACE_COMB_LIMITS,
                emit_nlas(&[DefaultNla::new(1, lim)]),
            ),
            DefaultNla::new(NL80211_IFACE_COMB_MAXNUM, 3u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_COMB_NUM_CHANNELS, 2u32.to_ne_bytes().to_vec()),
        ]);
        assert_eq!(
            parse_combinations(&emit_nlas(&[DefaultNla::new(1, comb)])),
            (2, 2)
        );
    }
}

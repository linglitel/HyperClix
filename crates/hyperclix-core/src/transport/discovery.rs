//! Unified LAN (adapter-bound mDNS) and BLE (`sys::ble` + TLV) peer discovery.
use crate::net::LanAdapter;
use anyhow::{Context, Result, ensure};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use std::{net::Ipv4Addr, time::Duration};

mod mdns;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanEndpoint {
    pub ip: Ipv4Addr,
    pub port: u16,
    pub name: String,
    pub device_type: u32,
    pub instance: String,
    pub advertising_id: Option<String>,
    pub same_account: Option<bool>,
}

impl LanEndpoint {
    pub fn manual(ip: Ipv4Addr, port: u16) -> Self {
        Self {
            ip,
            port,
            name: ip.to_string(),
            device_type: 1,
            instance: String::new(),
            advertising_id: None,
            same_account: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Advertisement {
    pub device_type: u8,
    pub advertising_id: u32,
    pub same_account: Option<bool>,
    pub name: Option<String>,
}

impl Advertisement {
    pub fn parse(data: &[u8], account_filter: [u8; 2]) -> Result<Self> {
        ensure!(data.len() >= 7, "BLE advertisement header incomplete");
        let flags = u16::from_be_bytes([data[0], data[1]]);
        let mut pos = 7;
        let same_account = if flags & 1 != 0 {
            ensure!(data.len() >= pos + 2, "BLE account filter incomplete");
            let m = data[pos..pos + 2] == account_filter;
            pos += 2;
            Some(m)
        } else {
            None
        };
        if flags & 2 != 0 {
            pos += 2;
        }
        if flags & 4 != 0 {
            pos += 3;
        }
        ensure!(pos <= data.len(), "BLE filter fields incomplete");
        let mut name = None;
        while pos < data.len() {
            let head = data[pos];
            pos += 1;
            let (kind, len) = if head < 0xa0 {
                (head >> 4, usize::from(head & 15))
            } else {
                let raw = *data.get(pos).context("BLE TLV length missing")?;
                pos += 1;
                (
                    head,
                    usize::from(if flags & 0x100 != 0 { raw } else { raw >> 4 }),
                )
            };
            let val = data
                .get(pos..pos + len)
                .context("BLE TLV value incomplete")?;
            if kind == 2 {
                name = decode_truncated_utf8(val);
            }
            pos += len;
        }
        Ok(Self {
            device_type: data[2],
            advertising_id: u32::from_be_bytes(data[3..7].try_into().unwrap()),
            same_account,
            name,
        })
    }
}

#[derive(Clone, Debug)]
pub struct BleDevice {
    pub adapter_address: String,
    pub adapter_address_type: String,
    pub address: String,
    pub address_type: String,
    pub name: String,
    pub rssi: Option<i16>,
    pub paired: bool,
    pub same_account: Option<bool>,
    pub device_type: u8,
    pub advertising_id: Option<String>,
}

/// Browse only on the selected adapter. Endpoints contain peer data, never a cached local IP.
pub async fn discover_lan(
    adapter_id: &str,
    duration: Duration,
    account_filter: Option<[u8; 2]>,
) -> Result<Vec<LanEndpoint>> {
    let adapter = LanAdapter::resolve(adapter_id).await?;
    mdns::browse(&adapter, duration, account_filter).await
}

pub async fn scan_ble(duration: Duration, account_filter: [u8; 2]) -> Result<Vec<BleDevice>> {
    crate::sys::ble::scan(duration, account_filter).await
}

pub(crate) fn resolve_ble_device_name(
    adv: Option<&str>,
    os: Option<&str>,
    fallback: &str,
) -> String {
    let adv = adv.map(str::trim).filter(|s| !s.is_empty());
    let os = os.map(str::trim).filter(|s| {
        !s.is_empty()
            && !(s.split([':', '-']).count() == 6
                && s.split([':', '-'])
                    .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit())))
    });
    match (adv, os) {
        (Some(a), Some(b)) if b.starts_with(a) && b.len() > a.len() => b.to_owned(),
        (Some(a), _) => a.to_owned(),
        (None, Some(b)) => b.to_owned(),
        (None, None) => fallback.to_owned(),
    }
}

fn decode_truncated_utf8(bytes: &[u8]) -> Option<String> {
    let s = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedAppData {
    pub name: String,
    pub port: u16,
    pub device_type: u32,
    pub advertising_id: Option<String>,
    pub same_account: Option<bool>,
}

fn parse_app_data(encoded: &[u8], account_filter: Option<[u8; 2]>) -> Option<ParsedAppData> {
    let data = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))
        .ok()?;
    if data.len() < 7 {
        return None;
    }
    let flags = u16::from_be_bytes([data[0], data[1]]);
    let adv_raw = u32::from_be_bytes(data[3..7].try_into().ok()?);
    let advertising_id = (adv_raw != 0).then(|| format!("{adv_raw:08x}"));
    let mut off = 7;
    let same_account = if flags & 1 != 0 {
        let filter_bytes = data.get(off..off + 2)?;
        off += 2;
        account_filter.map(|f| filter_bytes == f)
    } else {
        None
    };
    if flags & 2 != 0 {
        off += 2;
    }
    if flags & 4 != 0 {
        off += 3;
    }
    if off > data.len() {
        return None;
    }
    let (mut name, mut port) = (String::new(), 0u16);
    while off + 2 <= data.len() {
        let (kind, len) = (data[off], data[off + 1] as usize);
        off += 2;
        let val = data.get(off..off + len)?;
        if kind == 2 {
            name = String::from_utf8_lossy(val).into_owned();
        } else if kind == 10 && len >= 3 && val[0] & 1 != 0 {
            port = u16::from_be_bytes([val[1], val[2]]);
        }
        off += len;
    }
    (port != 0).then_some(ParsedAppData {
        name,
        port,
        device_type: u32::from(data[2]),
        advertising_id,
        same_account,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mdns_app_data_and_ble_tlv() {
        let mut raw = vec![
            0, 1, 3, 0x11, 0x22, 0x33, 0x44, 0xAA, 0xBB, 2, 5, b'P', b'h', b'o', b'n', b'e', 10, 3,
            1,
        ];
        raw.extend_from_slice(&34886u16.to_be_bytes());
        assert_eq!(
            parse_app_data(STANDARD.encode(&raw).as_bytes(), Some([0xAA, 0xBB])),
            Some(ParsedAppData {
                name: "Phone".into(),
                port: 34886,
                device_type: 3,
                advertising_id: Some("11223344".into()),
                same_account: Some(true),
            })
        );
        let ble = [
            0, 1, 1, 0x11, 0x22, 0x33, 0x44, 0xAA, 0xBB, 0x24, b'M', b'i', b'1', b'4',
        ];
        let adv = Advertisement::parse(&ble, [0xAA, 0xBB]).unwrap();
        assert_eq!(
            (adv.same_account, adv.name.as_deref(), adv.advertising_id),
            (Some(true), Some("Mi14"), 0x1122_3344)
        );
    }
}

//! Linux BLE backend: `zbus` BlueZ LE scan + direct L2CAP ATT (`CID=4`) transport.
#[path = "linux_att.rs"]
mod att;

use crate::transport::discovery::{Advertisement, BleDevice, resolve_ble_device_name};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};
use zbus::{
    Connection, MatchRule, MessageStream, Proxy,
    message::Type,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

pub(super) use att::BleGattInner;

type Props = HashMap<String, OwnedValue>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, Props>>;

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const FCC0: &str = "0000fcc0-0000-1000-8000-00805f9b34fb";
const FC66: &str = "0000fc66-0000-1000-8000-00805f9b34fb";

async fn bluez_objects() -> Result<(Connection, Objects, String, String, String)> {
    let bus = Connection::system().await.context("connect BlueZ D-Bus")?;
    let mgr = Proxy::new(&bus, BLUEZ, "/", "org.freedesktop.DBus.ObjectManager").await?;
    let objs: Objects = mgr.call("GetManagedObjects", &()).await?;
    let (path, addr, ty) = objs
        .iter()
        .find_map(|(p, ifs)| {
            let props = ifs.get(ADAPTER)?;
            let on = props.get("Powered").and_then(|v| bool::try_from(v).ok())?;
            on.then(|| {
                (
                    p.to_string(),
                    pstr(props, "Address").unwrap_or_default(),
                    pstr(props, "AddressType").unwrap_or_else(|| "public".into()),
                )
            })
        })
        .context("no powered BlueZ adapter found")?;
    Ok((bus, objs, path, addr, ty))
}

pub(super) async fn probe_available() -> (bool, String) {
    match bluez_objects().await {
        Ok(_) => (true, String::new()),
        Err(e) => (false, format!("{e:#}")),
    }
}

pub(super) async fn scan(duration: Duration, filter: [u8; 2]) -> Result<Vec<BleDevice>> {
    let (bus, mut objs, adapter_path, a_addr, a_ty) = bluez_objects().await?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(BLUEZ)?
        .path_namespace("/")?
        .build();
    let mut signals = MessageStream::for_match_rule(rule, &bus, Some(64)).await?;
    let adapter = Proxy::new(&bus, BLUEZ, adapter_path.as_str(), ADAPTER).await?;
    let filt = HashMap::from([
        ("Transport", Value::from("le")),
        ("DuplicateData", Value::from(true)),
    ]);
    let _: () = adapter.call("SetDiscoveryFilter", &(filt,)).await?;
    let _: () = adapter
        .call("StartDiscovery", &())
        .await
        .context("StartDiscovery")?;

    let mut seen = BTreeSet::new();
    let dl = tokio::time::sleep(duration);
    tokio::pin!(dl);
    loop {
        let msg = tokio::select! {
            _ = &mut dl => break,
            m = signals.next() => match m { Some(Ok(m)) => m, _ => break },
        };
        let hdr = msg.header();
        match hdr.member().map(|m| m.as_str()) {
            Some("InterfacesAdded") => {
                if let Ok((path, ifs)) = msg
                    .body()
                    .deserialize::<(OwnedObjectPath, HashMap<String, Props>)>()
                {
                    if ifs.contains_key(DEVICE) {
                        seen.insert(path.to_string());
                    }
                    let entry = objs.entry(path).or_default();
                    for (k, v) in ifs {
                        entry.entry(k).or_default().extend(v);
                    }
                }
            }
            Some("PropertiesChanged") => {
                if let Ok((iface, chg, _)) =
                    msg.body().deserialize::<(String, Props, Vec<String>)>()
                    && iface == DEVICE
                    && let Some(path) = hdr.path()
                {
                    if chg.contains_key("ServiceData") || chg.contains_key("RSSI") {
                        seen.insert(path.to_string());
                    }
                    objs.entry(path.to_owned().into())
                        .or_default()
                        .entry(iface)
                        .or_default()
                        .extend(chg);
                }
            }
            _ => {}
        }
    }
    let _: zbus::Result<()> = adapter.call("StopDiscovery", &()).await;

    let mut map = BTreeMap::new();
    for (path, ifs) in &objs {
        let Some(p) = ifs.get(DEVICE) else { continue };
        let Some(adv) = parse_svc_data(p, filter) else {
            continue;
        };
        let Some(addr) = pstr(p, "Address") else {
            continue;
        };
        if seen.contains(path.as_str()) {
            map.insert(
                addr.to_ascii_uppercase(),
                build_dev(p, &a_addr, &a_ty, addr, adv),
            );
        }
    }
    Ok(super::dedup_ble_devices(map.into_values().collect()))
}

fn pstr(p: &Props, k: &str) -> Option<String> {
    p.get(k)
        .and_then(|v| <&str>::try_from(v).ok())
        .map(str::to_owned)
}

fn parse_svc_data(p: &Props, filter: [u8; 2]) -> Option<Advertisement> {
    let svcs =
        HashMap::<String, OwnedValue>::try_from(p.get("ServiceData")?.try_clone().ok()?).ok()?;
    svcs.into_iter().find_map(|(uuid, val)| {
        (uuid == FCC0 || uuid == FC66)
            .then(|| {
                Vec::<u8>::try_from(val)
                    .ok()
                    .and_then(|b| Advertisement::parse(&b, filter).ok())
            })
            .flatten()
    })
}

fn build_dev(p: &Props, a_addr: &str, a_ty: &str, addr: String, adv: Advertisement) -> BleDevice {
    BleDevice {
        adapter_address: a_addr.to_owned(),
        adapter_address_type: a_ty.to_owned(),
        address_type: pstr(p, "AddressType").unwrap_or_default(),
        name: resolve_ble_device_name(adv.name.as_deref(), pstr(p, "Name").as_deref(), &addr),
        address: addr,
        rssi: p.get("RSSI").and_then(|v| i16::try_from(v).ok()),
        paired: p
            .get("Paired")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false),
        same_account: adv.same_account,
        device_type: adv.device_type,
        advertising_id: (adv.advertising_id != 0).then(|| format!("{:08x}", adv.advertising_id)),
    }
}

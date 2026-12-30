//! Windows BLE backend via WinRT (`Devices_Bluetooth*`) isolated on a dedicated COM/MTA thread.
use super::BleUnreachableError;
use crate::transport::discovery::{Advertisement, BleDevice, resolve_ble_device_name};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use windows::{
    Devices::{
        Bluetooth::{
            Advertisement::{
                BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
                BluetoothLEScanningMode,
            },
            BluetoothAdapter, BluetoothAddressType, BluetoothCacheMode, BluetoothConnectionStatus,
            BluetoothLEDevice,
            GenericAttributeProfile::{
                GattCharacteristic, GattCharacteristicProperties,
                GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus,
                GattDeviceService, GattSession, GattValueChangedEventArgs, GattWriteOption,
            },
        },
        Radios::RadioState,
    },
    Foundation::TypedEventHandler,
    Storage::Streams::{DataReader, DataWriter},
    Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    core::{GUID, IInspectable},
};

const LYRA_SVC_BASE: GUID = GUID::from_u128(0x0000_fcc0_0000_1000_8000_0080_5f9b_34fb);
const LYRA_SVC_ALT: GUID = GUID::from_u128(0x0000_fcc0_36a2_11ea_8467_484d_7e99_a198);
const LYRA_WRITE: GUID = GUID::from_u128(0x0000_0001_09da_4bed_9652_f507_366f_cfc5);
const LYRA_NOTIFY: GUID = GUID::from_u128(0x0000_0002_09da_4bed_9652_f507_366f_cfc5);

struct ComGuard(bool);
impl ComGuard {
    fn enter() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn format_bt_addr(addr: u64) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        (addr >> 40) & 0xFF,
        (addr >> 32) & 0xFF,
        (addr >> 24) & 0xFF,
        (addr >> 16) & 0xFF,
        (addr >> 8) & 0xFF,
        addr & 0xFF
    )
}

fn address_type_str(ty: BluetoothAddressType) -> &'static str {
    match ty {
        BluetoothAddressType::Public => "public",
        BluetoothAddressType::Random => "random",
        _ => "random",
    }
}

fn parse_address_type(s: &str) -> Option<BluetoothAddressType> {
    match s.trim().to_ascii_lowercase().as_str() {
        "public" => Some(BluetoothAddressType::Public),
        "random" => Some(BluetoothAddressType::Random),
        _ => None,
    }
}

fn ready_ble_adapter() -> Result<String> {
    let adapter = BluetoothAdapter::GetDefaultAsync()
        .and_then(|op| op.join())
        .map_err(|e| anyhow::anyhow!("Windows Bluetooth adapter unavailable: {e}"))?;
    ensure!(
        adapter.IsLowEnergySupported().unwrap_or(false),
        "Windows Bluetooth adapter does not support BLE"
    );
    let radio = adapter
        .GetRadioAsync()
        .and_then(|op| op.join())
        .map_err(|e| anyhow::anyhow!("failed to query Bluetooth radio state: {e}"))?;
    match radio.State().unwrap_or(RadioState::Unknown) {
        RadioState::On => Ok(adapter
            .BluetoothAddress()
            .map(format_bt_addr)
            .unwrap_or_default()),
        RadioState::Off => anyhow::bail!("Bluetooth radio is turned off"),
        RadioState::Disabled => anyhow::bail!("Bluetooth radio is disabled"),
        _ => anyhow::bail!("Bluetooth radio is not ready"),
    }
}

pub(super) async fn probe_available() -> (bool, String) {
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let _c = ComGuard::enter();
        let r = match ready_ble_adapter() {
            Ok(_) => (true, String::new()),
            Err(e) => (false, format!("{e:#}")),
        };
        let _ = tx.send(r);
    });
    rx.await
        .unwrap_or_else(|_| (false, "Bluetooth probe failed".into()))
}

pub(super) async fn scan(duration: Duration, filter: [u8; 2]) -> Result<Vec<BleDevice>> {
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let _c = ComGuard::enter();
        let _ = tx.send(scan_sync(duration, filter));
    });
    rx.await.context("Windows BLE scan thread exited")?
}

#[derive(Default)]
struct ScanEntry {
    adv: Option<Advertisement>,
    local_name: Option<String>,
    address_type: &'static str,
    rssi: Option<i16>,
}

fn scan_sync(duration: Duration, filter: [u8; 2]) -> Result<Vec<BleDevice>> {
    let adapter_addr = ready_ble_adapter()?;
    let w = BluetoothLEAdvertisementWatcher::new()?;
    w.SetScanningMode(BluetoothLEScanningMode::Active)?;
    let seen: Arc<Mutex<BTreeMap<String, ScanEntry>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let cb = seen.clone();
    let tok = w.Received(&TypedEventHandler::<
        BluetoothLEAdvertisementWatcher,
        BluetoothLEAdvertisementReceivedEventArgs,
    >::new(move |_, args| {
        let Some(a) = args.as_ref() else {
            return Ok(());
        };
        let (Ok(addr_u64), Ok(adv)) = (a.BluetoothAddress(), a.Advertisement()) else {
            return Ok(());
        };
        let local_name = adv
            .LocalName()
            .ok()
            .map(|h| h.to_string())
            .filter(|s| !s.trim().is_empty());
        let mut parsed = None;
        if let Ok(secs) = adv.DataSections() {
            for s in secs {
                if s.DataType().unwrap_or(0) != 0x16 {
                    continue;
                }
                let Ok(r) = s.Data().and_then(|b| DataReader::FromBuffer(&b)) else {
                    continue;
                };
                let len = r.UnconsumedBufferLength().unwrap_or(0) as usize;
                if len < 2 {
                    continue;
                }
                let mut raw = vec![0u8; len];
                if r.ReadBytes(&mut raw).is_ok()
                    && matches!(u16::from_le_bytes([raw[0], raw[1]]), 0xFCC0 | 0xFC66)
                    && let Ok(p) = Advertisement::parse(&raw[2..], filter)
                {
                    parsed = Some(p);
                    break;
                }
            }
        }
        if parsed.is_none() && local_name.is_none() {
            return Ok(());
        }
        let address = format_bt_addr(addr_u64);
        let addr_type = a
            .BluetoothAddressType()
            .map(address_type_str)
            .unwrap_or("random");
        let rssi = a.RawSignalStrengthInDBm().ok();
        let mut map = cb.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(address).or_default();
        if entry.address_type.is_empty() {
            entry.address_type = addr_type;
        }
        if let Some(name) = local_name {
            entry.local_name = Some(name);
        }
        if let Some(r) = rssi
            && entry.rssi.is_none_or(|old| r > old)
        {
            entry.rssi = Some(r);
        }
        if let Some(p) = parsed {
            entry.address_type = addr_type;
            entry.adv = Some(p);
        }
        Ok(())
    }))?;
    w.Start()?;
    std::thread::sleep(duration);
    let _ = w.Stop();
    let _ = w.RemoveReceived(tok);
    let devices = seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|(address, entry)| {
            let p = entry.adv.as_ref()?;
            let name =
                resolve_ble_device_name(p.name.as_deref(), entry.local_name.as_deref(), address);
            Some(BleDevice {
                adapter_address: adapter_addr.clone(),
                adapter_address_type: "public".into(),
                address: address.clone(),
                address_type: if entry.address_type.is_empty() {
                    "random".into()
                } else {
                    entry.address_type.into()
                },
                name,
                rssi: entry.rssi,
                paired: false,
                same_account: p.same_account,
                device_type: p.device_type,
                advertising_id: (p.advertising_id != 0)
                    .then(|| format!("{:08x}", p.advertising_id)),
            })
        })
        .collect();
    Ok(super::dedup_ble_devices(devices))
}

enum Cmd {
    Write(Vec<u8>, oneshot::Sender<Result<()>>),
    Close,
}

struct GattHandles {
    max_packet: usize,
    write_char: GattCharacteristic,
    write_opt: GattWriteOption,
    notify_char: GattCharacteristic,
    notify_tok: i64,
    conn_tok: i64,
    session: Option<GattSession>,
    service: GattDeviceService,
    device: BluetoothLEDevice,
}

impl GattHandles {
    fn teardown(self) {
        let _ = self
            .notify_char
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::None,
            );
        let _ = self.notify_char.RemoveValueChanged(self.notify_tok);
        let _ = self.device.RemoveConnectionStatusChanged(self.conn_tok);
        if let Some(session) = self.session {
            let _ = session.Close();
        }
        let _ = self.service.Close();
        let _ = self.device.Close();
    }
}

pub(super) struct BleGattInner {
    max_packet: usize,
    cmds: mpsc::UnboundedSender<Cmd>,
    incoming: mpsc::UnboundedReceiver<Result<Vec<u8>>>,
    closed: Arc<AtomicBool>,
}

impl BleGattInner {
    pub(super) async fn open(device: &BleDevice, timeout: Duration) -> Result<Self> {
        let addr = parse_bt_addr(&device.address)
            .with_context(|| format!("invalid BLE MAC {:?}", device.address))?;
        let addr_type = parse_address_type(&device.address_type);
        let addr_s = device.address.clone();
        let (rtx, rrx) = oneshot::channel();
        let (cmds, mut crx) = mpsc::unbounded_channel::<Cmd>();
        let (itx, incoming) = mpsc::unbounded_channel();
        let closed = Arc::new(AtomicBool::new(false));
        let cw = closed.clone();
        std::thread::Builder::new()
            .name("hyperclix-winrt-ble".into())
            .spawn(move || {
                let _c = ComGuard::enter();
                match open_gatt_sync(addr, addr_type, &addr_s, itx, cw.clone()) {
                    Ok(handles) => {
                        if cw.load(Ordering::Acquire) || rtx.send(Ok(handles.max_packet)).is_err() {
                            handles.teardown();
                            return;
                        }
                        while let Some(cmd) = crx.blocking_recv() {
                            match cmd {
                                Cmd::Write(pkt, rep) => {
                                    let _ = rep.send(write_sync(
                                        &handles.write_char,
                                        handles.write_opt,
                                        &pkt,
                                    ));
                                }
                                Cmd::Close => break,
                            }
                        }
                        cw.store(true, Ordering::Release);
                        handles.teardown();
                    }
                    Err(e) => {
                        let _ = rtx.send(Err(e));
                    }
                }
            })
            .context("spawn Windows BLE thread")?;
        let max_packet = match tokio::time::timeout(timeout, rrx).await {
            Ok(Ok(Ok(max_p))) => max_p,
            Ok(Ok(Err(e))) => return Err(e),
            Ok(Err(_)) => return Err(anyhow::anyhow!("Windows BLE worker exited")),
            Err(_) => {
                closed.store(true, Ordering::Release);
                let _ = cmds.send(Cmd::Close);
                return Err(BleUnreachableError(format!(
                    "WinRT BLE connect to {} timed out",
                    device.address
                ))
                .into());
            }
        };
        Ok(Self {
            max_packet,
            cmds,
            incoming,
            closed,
        })
    }

    pub(super) fn max_packet_size(&self) -> usize {
        self.max_packet
    }

    pub(super) async fn send_packet(&self, packet: &[u8]) -> Result<()> {
        ensure!(!self.closed.load(Ordering::Acquire), "BLE closed");
        let (rep, wait) = oneshot::channel();
        self.cmds
            .send(Cmd::Write(packet.to_vec(), rep))
            .map_err(|_| anyhow::anyhow!("BLE closed"))?;
        wait.await.map_err(|_| anyhow::anyhow!("BLE closed"))?
    }

    pub(super) async fn recv_packet(&mut self) -> Result<Vec<u8>> {
        self.incoming
            .recv()
            .await
            .unwrap_or_else(|| Err(anyhow::anyhow!("WinRT BLE closed")))
    }

    pub(super) async fn close(&self) -> Result<()> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.cmds.send(Cmd::Close);
        }
        Ok(())
    }
}

impl Drop for BleGattInner {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.cmds.send(Cmd::Close);
        }
    }
}

fn find_service_chars(
    svc: &GattDeviceService,
) -> Result<Option<(GattCharacteristic, GattCharacteristic)>> {
    let wr = svc
        .GetCharacteristicsForUuidWithCacheModeAsync(LYRA_WRITE, BluetoothCacheMode::Uncached)?
        .join()?;
    if wr.Status()? != GattCommunicationStatus::Success || wr.Characteristics()?.Size()? == 0 {
        return Ok(None);
    }
    let nr = svc
        .GetCharacteristicsForUuidWithCacheModeAsync(LYRA_NOTIFY, BluetoothCacheMode::Uncached)?
        .join()?;
    if nr.Status()? != GattCommunicationStatus::Success || nr.Characteristics()?.Size()? == 0 {
        return Ok(None);
    }
    Ok(Some((
        wr.Characteristics()?.GetAt(0)?,
        nr.Characteristics()?.GetAt(0)?,
    )))
}

fn discover_lyra_service(
    dev: &BluetoothLEDevice,
) -> Result<(GattDeviceService, GattCharacteristic, GattCharacteristic)> {
    for uuid in [LYRA_SVC_BASE, LYRA_SVC_ALT] {
        let r = dev
            .GetGattServicesForUuidWithCacheModeAsync(uuid, BluetoothCacheMode::Uncached)?
            .join()?;
        if r.Status()? == GattCommunicationStatus::Success {
            let svcs = r.Services()?;
            for i in 0..svcs.Size()? {
                let svc = svcs.GetAt(i)?;
                if let Some((wch, nch)) = find_service_chars(&svc)? {
                    return Ok((svc, wch, nch));
                }
                let _ = svc.Close();
            }
        }
    }
    let all = dev
        .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached)?
        .join()?;
    if all.Status()? == GattCommunicationStatus::Success {
        let svcs = all.Services()?;
        for i in 0..svcs.Size()? {
            let svc = svcs.GetAt(i)?;
            if let Some((wch, nch)) = find_service_chars(&svc)? {
                return Ok((svc, wch, nch));
            }
            let _ = svc.Close();
        }
    }
    Err(anyhow::anyhow!(
        "phone missing Lyra BLE write/notify characteristics"
    ))
}

fn open_gatt_sync(
    addr: u64,
    addr_type: Option<BluetoothAddressType>,
    addr_s: &str,
    tx: mpsc::UnboundedSender<Result<Vec<u8>>>,
    closed: Arc<AtomicBool>,
) -> Result<GattHandles> {
    let op = match addr_type {
        Some(ty) => BluetoothLEDevice::FromBluetoothAddressWithBluetoothAddressTypeAsync(addr, ty)?,
        None => BluetoothLEDevice::FromBluetoothAddressAsync(addr)?,
    };
    let dev = op
        .join()
        .map_err(|e| BleUnreachableError(format!("WinRT connect to {addr_s} failed: {e}")))?;
    let (svc, wch, nch) = match discover_lyra_service(&dev) {
        Ok(found) => found,
        Err(e) => {
            let _ = dev.Close();
            return Err(e);
        }
    };
    let props = wch.CharacteristicProperties()?;
    let opt = if props.contains(GattCharacteristicProperties::Write) {
        GattWriteOption::WriteWithResponse
    } else if props.contains(GattCharacteristicProperties::WriteWithoutResponse) {
        GattWriteOption::WriteWithoutResponse
    } else {
        let _ = svc.Close();
        let _ = dev.Close();
        return Err(anyhow::anyhow!("unwritable Lyra BLE characteristic"));
    };
    let session = GattSession::FromDeviceIdAsync(&dev.BluetoothDeviceId()?)
        .and_then(|o| o.join())
        .ok();
    let mtu = session
        .as_ref()
        .and_then(|s| s.MaxPduSize().ok())
        .unwrap_or(23);
    let max_packet = usize::from(mtu.min(483)).saturating_sub(3).max(20);

    let tx_val = tx.clone();
    let notify_tok = nch.ValueChanged(&TypedEventHandler::<
        GattCharacteristic,
        GattValueChangedEventArgs,
    >::new(move |_, args| {
        if let Some(a) = args.as_ref()
            && let Ok(r) = a
                .CharacteristicValue()
                .and_then(|b| DataReader::FromBuffer(&b))
        {
            let mut bytes = vec![0u8; r.UnconsumedBufferLength().unwrap_or(0) as usize];
            if r.ReadBytes(&mut bytes).is_ok() {
                let _ = tx_val.send(Ok(bytes));
            }
        }
        Ok(())
    }))?;

    let conn_tok = dev.ConnectionStatusChanged(&TypedEventHandler::<
        BluetoothLEDevice,
        IInspectable,
    >::new(move |sender, _| {
        if let Some(d) = sender.as_ref()
            && d.ConnectionStatus().ok() == Some(BluetoothConnectionStatus::Disconnected)
            && !closed.swap(true, Ordering::AcqRel)
        {
            let _ = tx.send(Err(anyhow::anyhow!("WinRT BLE peer disconnected")));
        }
        Ok(())
    }))?;

    let cccd_res = nch
        .WriteClientCharacteristicConfigurationDescriptorAsync(
            GattClientCharacteristicConfigurationDescriptorValue::Notify,
        )
        .and_then(|op| op.join());
    if !matches!(cccd_res, Ok(GattCommunicationStatus::Success)) {
        let _ = nch.RemoveValueChanged(notify_tok);
        let _ = dev.RemoveConnectionStatusChanged(conn_tok);
        if let Some(s) = session {
            let _ = s.Close();
        }
        let _ = svc.Close();
        let _ = dev.Close();
        return Err(anyhow::anyhow!("enable CCCD failed: {cccd_res:?}"));
    }

    Ok(GattHandles {
        max_packet,
        write_char: wch,
        write_opt: opt,
        notify_char: nch,
        notify_tok,
        conn_tok,
        session,
        service: svc,
        device: dev,
    })
}

fn write_sync(ch: &GattCharacteristic, opt: GattWriteOption, pkt: &[u8]) -> Result<()> {
    let w = DataWriter::new()?;
    w.WriteBytes(pkt)?;
    let st = ch
        .WriteValueWithOptionAsync(&w.DetachBuffer()?, opt)?
        .join()?;
    ensure!(
        st == GattCommunicationStatus::Success,
        "WinRT GATT write failed: {st:?}"
    );
    Ok(())
}

fn parse_bt_addr(addr: &str) -> Option<u64> {
    let parts: Vec<&str> = addr.trim().split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    parts.into_iter().try_fold(0u64, |acc, p| {
        Some((acc << 8) | u64::from(u8::from_str_radix(p, 16).ok()?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_parses_bt_addresses() {
        let addr = parse_bt_addr("aa:bb:cc:dd:ee:ff").unwrap();
        assert_eq!(format_bt_addr(addr), "AA:BB:CC:DD:EE:FF");
        assert!(parse_bt_addr("not-a-mac").is_none());
    }
}

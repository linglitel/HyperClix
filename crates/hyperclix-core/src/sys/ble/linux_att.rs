//! Minimal unprivileged Linux L2CAP ATT (`CID=4`) raw packet transport.
use super::super::BleUnreachableError;
use crate::transport::discovery::BleDevice;
use anyhow::{Context, Result, bail, ensure};
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    sync::{mpsc, oneshot, watch},
};

const LYRA_SVC_BASE: [u8; 16] = uuid128_le(0x0000_fcc0_0000_1000, 0x8000_0080_5f9b_34fb);
const LYRA_SVC_ALT: [u8; 16] = uuid128_le(0x0000_fcc0_36a2_11ea, 0x8467_484d_7e99_a198);
const LYRA_WRITE_LE: [u8; 16] = uuid128_le(0x0000_0001_09da_4bed, 0x9652_f507_366f_cfc5);
const LYRA_NOTIFY_LE: [u8; 16] = uuid128_le(0x0000_0002_09da_4bed, 0x9652_f507_366f_cfc5);

const fn uuid128_le(hi: u64, lo: u64) -> [u8; 16] {
    let (h, l, mut out, mut i) = (hi.to_be_bytes(), lo.to_be_bytes(), [0u8; 16], 0);
    while i < 8 {
        out[i] = l[7 - i];
        out[8 + i] = h[7 - i];
        i += 1;
    }
    out
}

#[repr(C)]
struct SockAddrL2 {
    family: libc::sa_family_t,
    psm: u16,
    bdaddr: [u8; 6],
    cid: u16,
    bdaddr_type: u8,
}

struct WriteReq {
    packet: Vec<u8>,
    reply: oneshot::Sender<Result<()>>,
}

struct Handles {
    write: u16,
    write_rsp: bool,
    notify: u16,
    cccd: u16,
}

pub(in crate::sys::ble) struct BleGattInner {
    max_packet: usize,
    writes: mpsc::Sender<WriteReq>,
    incoming: mpsc::UnboundedReceiver<Result<Vec<u8>>>,
    stop: watch::Sender<bool>,
    closed: Arc<AtomicBool>,
}

impl BleGattInner {
    pub(in crate::sys::ble) async fn open(device: &BleDevice, timeout: Duration) -> Result<Self> {
        let dl = tokio::time::Instant::now() + timeout;
        let linked = AtomicBool::new(false);
        let fut = async {
            let att = AttSock::connect(device, dl).await?;
            linked.store(true, Ordering::Release);
            let [lo, hi] = 517u16.to_le_bytes();
            let mtu = match att.req(&[0x02, lo, hi], 0x03).await? {
                Ok(r) if r.len() >= 3 => u16::from_le_bytes([r[1], r[2]]).clamp(23, 517),
                _ => 23,
            };
            let handles = att.discover_lyra().await?;
            let [cl, ch] = handles.cccd.to_le_bytes();
            ensure!(
                att.req(&[0x12, cl, ch, 1, 0], 0x13).await?.is_ok(),
                "CCCD write failed"
            );
            let max_packet = usize::from(mtu.min(483)).saturating_sub(3);
            ensure!(max_packet > 8, "ATT MTU ({mtu}) too small");
            let (stop, stop_rx) = watch::channel(false);
            let (writes, wrx) = mpsc::channel(32);
            let (tx, incoming) = mpsc::unbounded_channel();
            tokio::spawn(att_pump(att, handles, wrx, tx, stop_rx));
            Ok(Self {
                max_packet,
                writes,
                incoming,
                stop,
                closed: Arc::new(AtomicBool::new(false)),
            })
        };
        match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            Err(_) if !linked.load(Ordering::Acquire) => Err(BleUnreachableError(format!(
                "L2CAP ATT connect to {} timed out",
                device.address
            ))
            .into()),
            Err(_) => bail!("BLE GATT setup timed out"),
        }
    }

    pub(in crate::sys::ble) fn max_packet_size(&self) -> usize {
        self.max_packet
    }

    pub(in crate::sys::ble) async fn send_packet(&self, packet: &[u8]) -> Result<()> {
        ensure!(!self.closed.load(Ordering::Acquire), "BLE closed");
        let (reply, wait) = oneshot::channel();
        self.writes
            .send(WriteReq {
                packet: packet.to_vec(),
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("BLE closed"))?;
        wait.await
            .map_err(|_| anyhow::anyhow!("BLE closed during write"))?
    }

    pub(in crate::sys::ble) async fn recv_packet(&mut self) -> Result<Vec<u8>> {
        self.incoming.recv().await.unwrap_or_else(|| {
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "BLE closed").into())
        })
    }

    pub(in crate::sys::ble) async fn close(&self) -> Result<()> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.stop.send_replace(true);
        }
        Ok(())
    }
}

impl Drop for BleGattInner {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

struct AttSock(AsyncFd<OwnedFd>);

impl AttSock {
    async fn connect(dev: &BleDevice, dl: tokio::time::Instant) -> Result<Self> {
        let peer = parse_mac_le(&dev.address).context("invalid BLE MAC")?;
        let local = parse_mac_le(&dev.adapter_address).unwrap_or([0; 6]);
        let p_ty = if dev.address_type == "public" { 1 } else { 2 };
        let l_ty = if dev.adapter_address_type == "random" {
            2
        } else {
            1
        };
        let rem = dl.saturating_duration_since(tokio::time::Instant::now());
        connect_l2cap(local, l_ty, peer, p_ty, rem)
            .await
            .map(Self)
            .map_err(|e| {
                let unreach = e.kind() == io::ErrorKind::TimedOut
                    || matches!(
                        e.raw_os_error(),
                        Some(
                            libc::ETIMEDOUT
                                | libc::EHOSTDOWN
                                | libc::EHOSTUNREACH
                                | libc::ENETUNREACH
                                | libc::ECONNREFUSED
                                | libc::ECONNABORTED
                        )
                    );
                if unreach {
                    BleUnreachableError(format!("L2CAP ATT {} failed: {e}", dev.address)).into()
                } else {
                    anyhow::Error::new(e).context("L2CAP ATT connect failed")
                }
            })
    }

    async fn send(&self, pdu: &[u8]) -> Result<()> {
        self.0
            .async_io(Interest::WRITABLE, |fd| {
                let n = unsafe { libc::send(fd.as_raw_fd(), pdu.as_ptr().cast(), pdu.len(), 0) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            })
            .await
            .context("send ATT PDU")
    }

    async fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        let n = self
            .0
            .async_io(Interest::READABLE, |fd| {
                let n =
                    unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            })
            .await
            .context("recv ATT PDU")?;
        ensure!(
            n > 0,
            io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed BLE")
        );
        Ok(n)
    }

    async fn answer_peer(&self, pdu: &[u8]) -> Result<bool> {
        match pdu.first().copied() {
            Some(0x02) => self.send(&[0x03, 0x05, 0x02]).await.map(|()| true),
            Some(0x1D) => self.send(&[0x1E]).await.map(|()| false),
            Some(op @ (0x04 | 0x06 | 0x08 | 0x0A | 0x0C | 0x0E | 0x10 | 0x12 | 0x16 | 0x18)) => {
                self.send(&[0x01, op, 0, 0, 0x06]).await.map(|()| true)
            }
            _ => Ok(false),
        }
    }

    async fn req(&self, pdu: &[u8], expect: u8) -> Result<std::result::Result<Vec<u8>, u8>> {
        self.send(pdu).await?;
        let mut buf = [0u8; 1024];
        loop {
            let n = self.recv(&mut buf).await?;
            let r = &buf[..n];
            if self.answer_peer(r).await? {
                continue;
            }
            if r[0] == expect {
                return Ok(Ok(r.to_vec()));
            }
            if r[0] == 0x01 && r.len() >= 5 && r[1] == pdu[0] {
                return Ok(Err(r[4]));
            }
        }
    }

    async fn walk(
        &self,
        op: u8,
        rsp: u8,
        mut cur: u16,
        end: u16,
        uuid: Option<u16>,
        mut f: impl FnMut(u8, &[u8]) -> Result<u16>,
    ) -> Result<()> {
        while cur != 0 && cur <= end {
            let mut pdu = vec![op, cur as u8, (cur >> 8) as u8, end as u8, (end >> 8) as u8];
            if let Some(u) = uuid {
                pdu.extend_from_slice(&u.to_le_bytes());
            }
            match self.req(&pdu, rsp).await? {
                Ok(r) if r.len() >= 2 => {
                    let last = f(r[1], &r[2..])?;
                    if last >= end || last == 0xFFFF || last < cur {
                        break;
                    }
                    cur = last + 1;
                }
                Err(0x0A) => break,
                _ => bail!("ATT discovery failed (op=0x{op:02x})"),
            }
        }
        Ok(())
    }

    async fn discover_lyra(&self) -> Result<Handles> {
        let mut svcs = Vec::new();
        self.walk(0x10, 0x11, 1, 0xFFFF, Some(0x2800), |elen, body| {
            ensure!(elen == 6 || elen == 20, "bad ATT svc len");
            let mut last = 0;
            for c in body.chunks_exact(elen as usize) {
                let s = u16::from_le_bytes([c[0], c[1]]);
                let e = u16::from_le_bytes([c[2], c[3]]);
                let lyra = (elen == 6 && u16::from_le_bytes([c[4], c[5]]) == 0xFCC0)
                    || (elen == 20 && (c[4..20] == LYRA_SVC_BASE || c[4..20] == LYRA_SVC_ALT));
                if lyra || elen == 20 {
                    svcs.push((!lyra, s, e));
                }
                last = e;
            }
            Ok(last)
        })
        .await?;
        svcs.sort_unstable();
        for (_, s, e) in svcs {
            if let Some(h) = self.discover_service(s, e).await? {
                return Ok(h);
            }
        }
        bail!("phone missing Lyra BLE write/notify characteristics")
    }

    async fn discover_service(&self, s: u16, e: u16) -> Result<Option<Handles>> {
        let mut chars = Vec::new();
        self.walk(0x08, 0x09, s, e, Some(0x2803), |elen, body| {
            ensure!(elen == 7 || elen == 21, "bad ATT char len");
            let mut last = 0;
            for c in body.chunks_exact(elen as usize) {
                let d = u16::from_le_bytes([c[0], c[1]]);
                let u = (elen == 21).then(|| c[5..21].try_into().unwrap());
                chars.push((d, c[2], u16::from_le_bytes([c[3], c[4]]), u));
                last = d;
            }
            Ok(last)
        })
        .await?;
        let wr = chars.iter().find(|c| c.3 == Some(LYRA_WRITE_LE));
        let nt = chars
            .iter()
            .enumerate()
            .find(|(_, c)| c.3 == Some(LYRA_NOTIFY_LE));
        let (Some(wr), Some((i, nt))) = (wr, nt) else {
            return Ok(None);
        };
        let write_rsp = match wr.1 {
            p if p & 0x08 != 0 => true,
            p if p & 0x04 != 0 => false,
            _ => bail!("unwritable Lyra char"),
        };
        let n_end = chars.get(i + 1).map(|n| n.0.saturating_sub(1)).unwrap_or(e);
        let mut cccd = None;
        self.walk(0x04, 0x05, nt.2 + 1, n_end, None, |fmt, body| {
            let mut last = 0;
            for c in body.chunks_exact(if fmt == 1 { 4 } else { 18 }) {
                let h = u16::from_le_bytes([c[0], c[1]]);
                if fmt == 1 && u16::from_le_bytes([c[2], c[3]]) == 0x2902 {
                    cccd = Some(h);
                    return Ok(0xFFFF);
                }
                last = h;
            }
            Ok(last)
        })
        .await?;
        Ok(cccd.map(|cccd| Handles {
            write: wr.2,
            write_rsp,
            notify: nt.2,
            cccd,
        }))
    }
}

async fn att_pump(
    att: AttSock,
    h: Handles,
    mut wrx: mpsc::Receiver<WriteReq>,
    tx: mpsc::UnboundedSender<Result<Vec<u8>>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut buf = [0u8; 1024];
    let mut inflight: Option<oneshot::Sender<Result<()>>> = None;
    let [wl, wh] = h.write.to_le_bytes();
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            _ = stop.changed() => break,
            req = wrx.recv(), if inflight.is_none() => {
                let Some(req) = req else { break };
                let mut pdu = vec![if h.write_rsp { 0x12 } else { 0x52 }, wl, wh];
                pdu.extend_from_slice(&req.packet);
                if let Err(e) = att.send(&pdu).await {
                    let _ = req.reply.send(Err(e));
                    break;
                }
                if h.write_rsp { inflight = Some(req.reply); } else { let _ = req.reply.send(Ok(())); }
            }
            res = att.recv(&mut buf) => {
                let Ok(n) = res else {
                    if let Some(r) = inflight.take() { let _ = r.send(Err(anyhow::anyhow!("BLE lost"))); }
                    let _ = tx.send(res.map(|_| vec![]));
                    break;
                };
                let pdu = &buf[..n];
                if att.answer_peer(pdu).await.unwrap_or(false) { continue; }
                match pdu[0] {
                    0x1B | 0x1D if pdu.len() >= 3 && u16::from_le_bytes([pdu[1], pdu[2]]) == h.notify => {
                        if tx.send(Ok(pdu[3..].to_vec())).is_err() { break; }
                    }
                    0x13 => if let Some(r) = inflight.take() { let _ = r.send(Ok(())); }
                    0x01 if pdu.len() >= 5 && pdu[1] == 0x12 => {
                        if let Some(r) = inflight.take() { let _ = r.send(Err(anyhow::anyhow!("ATT write err 0x{:02x}", pdu[4]))); }
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(r) = inflight.take() {
        let _ = r.send(Err(anyhow::anyhow!("BLE closed")));
    }
    let [cl, ch] = h.cccd.to_le_bytes();
    let _ = tokio::time::timeout(Duration::from_millis(150), att.send(&[0x12, cl, ch, 0, 0])).await;
}

fn l2_addr(bdaddr: [u8; 6], bdaddr_type: u8) -> SockAddrL2 {
    SockAddrL2 {
        family: 31,
        psm: 0,
        bdaddr,
        cid: 4u16.to_le(),
        bdaddr_type,
    }
}

async fn connect_l2cap(
    local: [u8; 6],
    l_ty: u8,
    peer: [u8; 6],
    p_ty: u8,
    timeout: Duration,
) -> io::Result<AsyncFd<OwnedFd>> {
    let flags = libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    let raw = unsafe { libc::socket(31, flags, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let (s, sz, sec) = (
        fd.as_raw_fd(),
        size_of::<SockAddrL2>() as libc::socklen_t,
        [1u8, 0u8],
    );
    unsafe { libc::setsockopt(s, 274, 4, sec.as_ptr().cast(), 2) };
    let (la, ra) = (l2_addr(local, l_ty), l2_addr(peer, p_ty));
    if unsafe { libc::bind(s, (&la as *const SockAddrL2).cast(), sz) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::connect(s, (&ra as *const SockAddrL2).cast(), sz) } < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e);
        }
    }
    let afd = unsafe { AsyncFd::register(fd)? };
    tokio::time::timeout(timeout, async {
        let mut g = afd.writable().await?;
        let mut err: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        let r = unsafe {
            libc::getsockopt(
                afd.get_ref().as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut err as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err));
        }
        g.retain_ready();
        Ok::<_, io::Error>(())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "L2CAP ATT connect timed out"))??;
    Ok(afd)
}

fn parse_mac_le(addr: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut n = 0;
    for p in addr.trim().split(':') {
        if n >= 6 {
            return None;
        }
        out[5 - n] = u8::from_str_radix(p, 16).ok()?;
        n += 1;
    }
    (n == 6).then_some(out)
}

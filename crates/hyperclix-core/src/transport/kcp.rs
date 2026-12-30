//! Thin safe Rust wrapper around the vendored C KCP library (`vendor/kcp/ikcp.c`).
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::{c_char, c_int, c_long, c_void},
    io,
    ptr::NonNull,
};

pub(super) const INTERVAL_MS: u16 = 10;

unsafe extern "C" {
    fn ikcp_create(conv: u32, user: *mut c_void) -> *mut c_void;
    fn ikcp_release(kcp: *mut c_void);
    fn ikcp_setoutput(
        kcp: *mut c_void,
        cb: unsafe extern "C" fn(*const c_char, c_int, *mut c_void, *mut c_void) -> c_int,
    );
    fn ikcp_send(kcp: *mut c_void, data: *const c_char, len: c_int) -> c_int;
    fn ikcp_input(kcp: *mut c_void, data: *const c_char, len: c_long) -> c_int;
    fn ikcp_update(kcp: *mut c_void, current: u32);
    fn ikcp_flush(kcp: *mut c_void);
    fn ikcp_peeksize(kcp: *const c_void) -> c_int;
    fn ikcp_recv(kcp: *mut c_void, buffer: *mut c_char, len: c_int) -> c_int;
    fn ikcp_wndsize(kcp: *mut c_void, snd: c_int, rcv: c_int) -> c_int;
    fn ikcp_nodelay(
        kcp: *mut c_void,
        nodelay: c_int,
        interval: c_int,
        resend: c_int,
        nc: c_int,
    ) -> c_int;
}

#[derive(Default)]
struct OutQueue(Vec<Vec<u8>>);

pub(super) struct Kcp {
    handle: NonNull<c_void>,
    output: NonNull<OutQueue>,
}

unsafe impl Send for Kcp {}

unsafe extern "C" fn emit(
    data: *const c_char,
    len: c_int,
    _: *mut c_void,
    user: *mut c_void,
) -> c_int {
    if !data.is_null() && !user.is_null() && len > 0 {
        unsafe {
            let slice = std::slice::from_raw_parts(data.cast::<u8>(), len as usize);
            (*user.cast::<OutQueue>()).0.push(slice.to_vec());
        }
    }
    0
}

impl Kcp {
    pub fn new() -> Result<Self> {
        let output = NonNull::from(Box::leak(Box::<OutQueue>::default()));
        let Some(handle) =
            NonNull::new(unsafe { ikcp_create(0x1234_5678, output.as_ptr().cast()) })
        else {
            unsafe { drop(Box::from_raw(output.as_ptr())) };
            bail!("KCP allocation failed");
        };
        unsafe {
            ikcp_setoutput(handle.as_ptr(), emit);
            ikcp_wndsize(handle.as_ptr(), 4096, 4096);
            ikcp_nodelay(handle.as_ptr(), 1, INTERVAL_MS.into(), 2, 1);
        }
        Ok(Self { handle, output })
    }

    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        let len = c_int::try_from(data.len()).context("KCP payload too large")?;
        let rc = unsafe { ikcp_send(self.handle.as_ptr(), data.as_ptr().cast(), len) };
        ensure!(rc >= 0, "KCP send failed: {rc}");
        Ok(())
    }

    pub fn input(&mut self, pkt: &[u8]) -> io::Result<()> {
        let len = c_long::try_from(pkt.len())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let rc = unsafe { ikcp_input(self.handle.as_ptr(), pkt.as_ptr().cast(), len) };
        if rc < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("KCP rejected datagram: {rc}"),
            ));
        }
        Ok(())
    }

    pub fn update(&mut self, current_ms: u32) {
        unsafe { ikcp_update(self.handle.as_ptr(), current_ms) };
    }

    pub fn flush(&mut self) {
        unsafe { ikcp_flush(self.handle.as_ptr()) };
    }

    pub fn take_output(&mut self) -> Vec<Vec<u8>> {
        unsafe { std::mem::take(&mut (*self.output.as_ptr()).0) }
    }

    pub fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        let len = unsafe { ikcp_peeksize(self.handle.as_ptr()) };
        if len < 0 {
            return Ok(None);
        }
        let mut buf = vec![0u8; len as usize];
        let n = unsafe { ikcp_recv(self.handle.as_ptr(), buf.as_mut_ptr().cast(), len) };
        ensure!(n >= 0, "KCP recv failed: {n}");
        buf.truncate(n as usize);
        Ok(Some(buf))
    }
}

impl Drop for Kcp {
    fn drop(&mut self) {
        unsafe {
            ikcp_release(self.handle.as_ptr());
            drop(Box::from_raw(self.output.as_ptr()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Kcp;

    #[test]
    fn kcp_roundtrips_payload() {
        let (mut tx, mut rx) = (Kcp::new().unwrap(), Kcp::new().unwrap());
        tx.send(b"hello-kcp").unwrap();
        tx.update(10);
        tx.flush();
        for pkt in tx.take_output() {
            rx.input(&pkt).unwrap();
        }
        rx.update(20);
        assert_eq!(rx.recv().unwrap().as_deref(), Some(b"hello-kcp".as_slice()));
    }
}

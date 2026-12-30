//! Compile-time OS dispatch (`sys/{linux,windows}`): zero `dyn Trait`, zero `Noop*` stubs.
pub mod ble;
pub(crate) mod net;
pub mod p2p;
pub mod wifi;

use anyhow::Result;
use std::{io::Write as _, path::Path};

/// Create a private directory (`0o700` on Linux, default user ACL on Windows).
fn create_private_dir_sync(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

pub(crate) async fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || create_private_dir_sync(&path)).await?
}

/// Atomically write sensitive bytes (`0o600` on Linux).
pub(crate) fn save_private_sync(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dir_sync(parent)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let res = (|| -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(data)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn private_directory_creation_preserves_permissions_and_errors() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("hc-cache-{}", uuid::Uuid::new_v4()));
    let cache = root.join("clipboard");
    create_private_dir(&cache).await?;
    create_private_dir(&cache).await?;
    for dir in [&root, &cache] {
        let mode = tokio::fs::metadata(dir).await?.permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    let file = root.join("file");
    tokio::fs::write(&file, []).await?;
    assert!(create_private_dir(&file).await.is_err());
    tokio::fs::remove_dir_all(root).await
}

/// Async wrapper around [`save_private_sync`].
pub async fn save_private(path: &Path, data: &[u8]) -> Result<()> {
    let path = path.to_path_buf();
    let data = data.to_vec();
    tokio::task::spawn_blocking(move || save_private_sync(&path, &data)).await?
}

/// Create a new private file (`0o600` on Linux) for exclusive write.
pub(crate) async fn create_private_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(target_os = "linux")]
    opts.mode(0o600);
    opts.open(path).await
}

/// Positional file read without mutating the shared file descriptor offset.
pub(crate) fn read_file_at(
    file: &std::fs::File,
    buf: &mut [u8],
    offset: u64,
) -> std::io::Result<usize> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::FileExt as _;
        file.read_at(buf, offset)
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::FileExt as _;
        file.seek_read(buf, offset)
    }
}

#[cfg(all(test, target_os = "windows"))]
#[tokio::test]
#[ignore = "requires live Windows network, Wi-Fi, and Bluetooth hardware"]
async fn windows_hardware_probe() -> Result<()> {
    use http_body_util::BodyExt as _;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    println!("=== raw netdev interfaces ===");
    for i in netdev::get_interfaces() {
        println!(
            "  idx={} name={} friendly={:?} desc={:?} type={:?} up={} loopback={} tun={} ipv4={:?}",
            i.index,
            i.name,
            i.friendly_name,
            i.description,
            i.if_type,
            i.is_up(),
            i.is_loopback(),
            i.is_tun(),
            i.ipv4
        );
    }

    let adapters = crate::net::adapters().await?;
    println!(
        "=== filtered crate::net::adapters() ({}) ===",
        adapters.len()
    );
    for a in &adapters {
        println!("  id={} name={:?} wireless={}", a.id, a.name, a.wireless);
    }

    if let Some(wlan) = adapters.iter().find(|a| a.wireless) {
        let lan = crate::net::LanAdapter::resolve(&wlan.id).await?;
        println!(
            "=== WLAN resolved: ip={} gw={:?} target={:?} ===",
            lan.address, lan.gateway, lan.target
        );

        let listener = crate::net::bind_tcp_listener(lan.address, 0, Some(&lan.target))?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req).await;
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong")
                .await
                .unwrap();
        });
        let url = format!("http://{}:{port}/ping", lan.address);
        let resp =
            crate::net::http_get_pinned(&url, lan.address, &lan.target, Duration::from_secs(5))
                .await?;
        assert!(resp.status().is_success());
        let body = resp.into_body().collect().await?.to_bytes();
        assert_eq!(body.as_ref(), b"pong");
        server.await?;
        println!("=== IP_UNICAST_IF pinned hyper HTTP round-trip on WLAN: OK ===");

        let lan_peers =
            crate::transport::discovery::discover_lan(&wlan.id, Duration::from_secs(2), None)
                .await?;
        println!("=== mDNS on WLAN: {} peer(s) ===", lan_peers.len());
        for p in &lan_peers {
            println!("  {p:?}");
        }

        let conc = crate::sys::wifi::probe_wifi_concurrency(&wlan.id).await?;
        println!("=== Wi-Fi concurrency: {conc:?} ===");

        let p2p_info = crate::sys::p2p::prepare_adapter(&wlan.id).await?;
        println!("=== P2P prepare_adapter: {p2p_info:?} ===");
    }

    let ble_avail = crate::sys::ble::probe_available().await;
    println!("=== WinRT BLE available: {ble_avail:?} ===");
    if ble_avail.0 {
        let ble_devs = crate::sys::ble::scan(Duration::from_secs(3), [0, 0]).await?;
        println!(
            "=== WinRT BLE scan (3s): {} Lyra device(s) ===",
            ble_devs.len()
        );
        for d in &ble_devs {
            println!("  {d:?}");
        }
    }
    Ok(())
}

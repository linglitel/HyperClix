//! Private `wpa_supplicant` configuration, native control socket, and NetworkManager unmanage safeguard.
use anyhow::{Context, Result, bail};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    net::UnixDatagram,
    process::Child,
};
use zbus::{
    Connection, Proxy,
    zvariant::{OwnedObjectPath, Value},
};

static WPA_CTRL_SEQ: AtomicU64 = AtomicU64::new(1);

/// Send a single control command (`STATUS`, `TERMINATE`, ...) directly over
/// `wpa_supplicant`'s Unix datagram control socket without spawning `wpa_cli`.
pub(crate) async fn wpa_ctrl_command(
    ctrl_socket: &Path,
    client_dir: &Path,
    cmd: &[u8],
) -> Result<String> {
    let seq = WPA_CTRL_SEQ.fetch_add(1, Ordering::Relaxed);
    let client_path = client_dir.join(format!("ctrl-{seq}.sock"));
    let _ = tokio::fs::remove_file(&client_path).await;
    let socket = UnixDatagram::bind(&client_path).with_context(|| {
        format!(
            "failed to bind wpa control client socket {}",
            client_path.display()
        )
    })?;
    let result = async {
        let _ = tokio::fs::set_permissions(&client_path, fs::Permissions::from_mode(0o600)).await;
        socket.connect(ctrl_socket).with_context(|| {
            format!(
                "failed to connect to wpa control socket {}",
                ctrl_socket.display()
            )
        })?;
        let mut buf = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(1), async {
            socket.send(cmd).await?;
            socket.recv(&mut buf).await
        })
        .await
        .context("wpa control command timed out")?
        .context("wpa control socket I/O failed")?;
        Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
    }
    .await;
    let _ = tokio::fs::remove_file(client_path).await;
    result
}

async fn read_stderr_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return String::new();
    };
    let Ok(meta) = file.metadata().await else {
        return String::new();
    };
    let len = meta.len();
    let to_read = len.min(max_bytes as u64);
    if len > to_read && file.seek(io::SeekFrom::Start(len - to_read)).await.is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(to_read as usize);
    if file.read_to_end(&mut buf).await.is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).trim().to_owned()
}

/// Best-effort runtime safeguard: mark ONLY `hcp2pN` unmanaged in NetworkManager
/// (also covered statically by `/etc/NetworkManager/conf.d/90-hyperclix-unmanaged.conf`).
pub(crate) async fn unmanage_in_network_manager(vif: &str) {
    let Ok(bus) = Connection::system().await else {
        return;
    };
    let Ok(nm) = Proxy::new(
        &bus,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager",
        "org.freedesktop.NetworkManager",
    )
    .await
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        match nm
            .call::<_, _, OwnedObjectPath>("GetDeviceByIpIface", &(vif,))
            .await
        {
            Ok(path) => {
                if let Ok(props) = Proxy::new(
                    &bus,
                    "org.freedesktop.NetworkManager",
                    path.as_str(),
                    "org.freedesktop.DBus.Properties",
                )
                .await
                {
                    let _: zbus::Result<()> = props
                        .call(
                            "Set",
                            &(
                                "org.freedesktop.NetworkManager.Device",
                                "Managed",
                                Value::Bool(false),
                            ),
                        )
                        .await;
                }
                return;
            }
            Err(zbus::Error::MethodError(name, _, _))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.ServiceUnknown"
                        | "org.freedesktop.DBus.Error.NameHasNoOwner"
                ) =>
            {
                return;
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn write_wpa_conf(
    path: &Path,
    ctrl_dir: &Path,
    ssid: &str,
    password: &str,
) -> Result<()> {
    let ssid_hex = hex::encode(ssid.as_bytes());
    let psk_line = if password.len() == 64 && password.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("    psk={password}")
    } else {
        let escaped = password.replace('\\', "\\\\").replace('"', "\\\"");
        format!("    psk=\"{escaped}\"")
    };
    let conf = format!(
        "ctrl_interface={}\nap_scan=1\np2p_disabled=1\nnetwork={{\n    ssid={}\n{}\n    scan_ssid=1\n    proto=RSN\n    key_mgmt=WPA-PSK\n    pairwise=CCMP\n}}\n",
        ctrl_dir.display(),
        ssid_hex,
        psk_line,
    );
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .await
        .context("failed to create private wpa_supplicant config file")?;
    file.write_all(conf.as_bytes())
        .await
        .context("failed to write private wpa_supplicant config")?;
    file.flush().await?;
    tokio::fs::set_permissions(path, fs::Permissions::from_mode(0o600)).await?;
    Ok(())
}

pub(crate) async fn wait_wpa_completed(
    wpa_child: &mut Option<Child>,
    run_dir: &Path,
    ctrl_dir: &Path,
    stderr_path: &Path,
    vif: &str,
    deadline: Instant,
) -> Result<()> {
    let ctrl_socket = ctrl_dir.join(vif);
    let mut last_state = String::from("UNKNOWN");
    while Instant::now() < deadline {
        if let Some(child) = wpa_child.as_mut()
            && let Some(status) = child.try_wait()?
        {
            let err = read_stderr_tail(stderr_path, 4096).await;
            bail!("private wpa_supplicant exited early ({status}), last_state={last_state}: {err}");
        }
        if let Ok(text) = wpa_ctrl_command(&ctrl_socket, run_dir, b"STATUS").await
            && let Some(state) = text
                .lines()
                .find_map(|line| line.strip_prefix("wpa_state="))
        {
            last_state = state.trim().to_owned();
            if last_state == "COMPLETED" {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    bail!("timed out waiting for phone P2P GO WPA2 association (last_state={last_state})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_wpa_conf_sets_0600_and_escapes_password() {
        let dir = std::env::temp_dir().join(format!(
            "hyperclix-wpa-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let conf_path = dir.join("wpa.conf");
        let ctrl_dir = dir.join("ctrl");
        write_wpa_conf(&conf_path, &ctrl_dir, "DIRECT-ab-Phone", r#"pass"word\12"#)
            .await
            .unwrap();
        let meta = fs::metadata(&conf_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let text = fs::read_to_string(&conf_path).unwrap();
        assert!(text.contains(r#"psk="pass\"word\\12""#));
        assert!(text.contains("ssid=4449524543542d61622d50686f6e65"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_stderr_tail_clamps_to_max_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "hyperclix-stderr-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wpa.stderr");
        assert_eq!(read_stderr_tail(&path, 4096).await, "");
        let mut payload = vec![b'a'; 5000];
        payload.extend_from_slice(b"TAIL_MARKER\n");
        fs::write(&path, &payload).unwrap();
        let tail = read_stderr_tail(&path, 64).await;
        assert!(tail.len() <= 64);
        assert!(tail.ends_with("TAIL_MARKER"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wpa_ctrl_command_roundtrips_and_cleans_up_client_socket() {
        let dir = std::env::temp_dir().join(format!(
            "hc-wpa-ctrl-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        let ctrl_dir = dir.join("ctrl");
        fs::create_dir_all(&ctrl_dir).unwrap();
        let ctrl_socket = ctrl_dir.join("hcp2p0");
        let server = UnixDatagram::bind(&ctrl_socket).unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            for _ in 0..2 {
                let (n, peer) = server.recv_from(&mut buf).await.unwrap();
                let reply: &[u8] = match &buf[..n] {
                    b"STATUS" => b"bssid=00:11:22:33:44:55\nwpa_state=COMPLETED\n",
                    b"TERMINATE" => b"OK\n",
                    _ => b"UNKNOWN COMMAND\n",
                };
                let peer_path = peer.as_pathname().unwrap();
                server.send_to(reply, peer_path).await.unwrap();
            }
        });

        let status = wpa_ctrl_command(&ctrl_socket, &dir, b"STATUS")
            .await
            .unwrap();
        assert!(status.contains("wpa_state=COMPLETED"));
        let term = wpa_ctrl_command(&ctrl_socket, &dir, b"TERMINATE")
            .await
            .unwrap();
        assert_eq!(term, "OK\n");
        server_task.await.unwrap();

        let leftover_clients: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("ctrl-"))
            .collect();
        assert!(
            leftover_clients.is_empty(),
            "ephemeral ctrl sockets must be cleaned up"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

# HyperClix v2 Architecture

> HyperClix uses one Rust desktop process with a native GPUI interface. The four crates separate protocol, core, privileged Linux Wi-Fi Direct setup and app responsibilities. Platform dispatch is static. Linux is complete and verified; Windows 10/11 support is in active development. The transport wraps vendored C KCP.


---

## 1. Core Architectural Decisions

1. **Single-Process Pure-Rust GPUI Desktop App (+ Linux-only `hyperclix-p2pd`)**
   - `hyperclix-app` links `hyperclix-proto` and `hyperclix-core` directly in-process, owns the in-process media pipeline (`src/media/`), and renders its native UI via **GPUI** (GPU-accelerated, native Wayland primary with best-effort X11 fallback on Linux, zero WebView, zero GTK, zero JS/TS toolchain).
   - Closing the main window drops the GPUI window and GPU surface while keeping the Tokio runtime, active sessions, and system tray alive. Clicking the tray icon or launching a second instance recreates/focuses the window via session D-Bus activation.
   - `hyperclix-p2pd` remains the **only** separate process (required exclusively on Linux for privileged Wi-Fi Direct / `wpa_supplicant` control).
   - **Zero internal IPC/RPC or WebSocket relay layer**: no `hyperclix-rpc`, no UDS/Named Pipe control server, no `VideoServer` localhost WebSocket / WebGL2 bridge, no Tauri JSON command marshaling, no daemon spawn/reconnect state machine, and no redundant single-consumer `hyperclix-media` crate boundary.

2. **Layered Vertical Independence: Core → App → Media → UI**
   - **`hyperclix-core` (Layer 1 — Core)** is completely self-contained above `hyperclix-proto` (owning `net.rs` + `sys/net` socket pinning) with **zero dependency on FFmpeg, PipeWire, or GPUI**. Every protocol, transport, session, and vertical feature engine is built and verified cleanly at the core layer first.
   - **`hyperclix-app` (Layer 2 — App Services)** builds single-process application state, config, logging, session orchestration, and OS desktop services (tray, single-instance, autostart, clipboard, notifications) directly on `hyperclix-core` — independent of media decoding and UI widgets.
   - **`hyperclix-app/src/media/` (Layer 3 — Media)** builds the complete in-process media pipeline (WFD RTSP/RTP/MPEG-TS, FFmpeg decode + VA-API, PipeWire audio & virtual camera, 16 kHz duplex voice call) directly on `hyperclix_core::net` and `Session` streams without any cross-crate glue layer.
   - **`hyperclix-app/src/ui/` (Layer 4 — UI)** renders the native GPUI interface, interactive mirror/camera viewer windows, and controls directly against in-memory `AppState` and `media/` frame buffers.

3. **Compile-Time `sys/{linux,windows}` Dispatch (Linux Verified, Windows Active)**
   - Every OS boundary uses conditional compilation inside `sys/`:
     ```rust
     #[cfg(target_os = "linux")]
     mod linux;
     #[cfg(target_os = "linux")]
     pub use linux::*;

     #[cfg(target_os = "windows")]
     mod windows;
     #[cfg(target_os = "windows")]
     pub use windows::*;
     ```
   - Linux is complete and verified on CI; the Windows 10/11 milestone implements and verifies `sys/*/windows.rs` against the same interfaces.
   - Zero `CoreServices` / `DesktopServices` DI bundles, zero `Arc<dyn Trait>` / `BoxFuture` OS wrappers, zero factory traits. Multiple runtime variants within the same OS use `enum` static dispatch (e.g., `enum Link { Kcp(KcpLink), Ble(BleLink) }`).

4. **Mature Crates First & Modern Linux Scope Only**
   - **Never reinvent OS/network boilerplate, and never pull oversized crates for 1 query**: use `gpui` (native UI & portal file dialogs), `ksni` (pure-Rust D-Bus tray over `zbus`, zero GTK), `auto-launch` (autostart), `open`, `netdev` (adapter & default gateway enumeration), `socket2`, `hickory-proto`, RustCrypto + `tokio-rustls` + `zeroize`. For Linux's single `NL80211_ATTR_INTERFACE_COMBINATIONS` query, use `netlink-sys` + `netlink-packet-core` (~150 LOC) rather than pulling heavy `wl-nl80211`. Always use minimal crate feature sets (`default-features = false` where supported).
   - **Linux**: Modern Wayland + PipeWire desktops are the primary full-support target (Ubuntu 26.04+ / GNOME 49+ / KDE Plasma / Hyprland / Sway / Niri), with limited best-effort X11 execution via `gpui_platform`'s `x11` feature (Wayland-only services such as background clipboard monitoring degrade gracefully to manual-only mode). Permanently dropped: Tauri/WebKitGTK, GTK, direct `x11rb` dependencies or custom X11 compat layers, Flatpak/sandbox portal feature branches, ALSA (`alsa`), direct custom Wayland blur/focus FFI (`wayland-*`), and X11 window position persistence.
   - **Phone compatibility** includes HyperOS 3. App Relay tolerates field 8 (`track_time`) encoded as either a nested `RelayTrackTime` message or a legacy varint.
   - **Cryptography**: Pure-Rust RustCrypto + `tokio-rustls` + `zeroize`. Zero OpenSSL.

---

## 2. Workspace Layout & Module Boundaries

```text
HyperClix/
├── Cargo.toml
├── docs/
│   └── ARCHITECTURE.md
├── packaging/
└── crates/
    ├── hyperclix-proto/          # Pure Rust: protobuf schemas, framing, AEAD (zero OS deps)
    ├── hyperclix-core/           # net, account, transport, session, 7 features + sys/{linux,windows}
    ├── hyperclix-p2pd/           # Linux-only privileged Wi-Fi Direct helper
    └── hyperclix-app/            # Single-process GPUI desktop app (App Layer + Media + GPUI UI)
```

### Internal Functional Boundaries

#### `crates/hyperclix-core/src/` (Layer 1 — Self-Contained Core + `sys/`)
```text
crates/hyperclix-core/src/
├── lib.rs
├── paths.rs                # Cross-platform OS dirs (directories + shellexpand)
├── net.rs                  # Selected adapter lookup and socket binding via sys::net
├── account/                # Cloud account store, P-256 cert/CSR (RustCrypto), QR login
│   ├── mod.rs
│   └── qr.rs
├── transport/              # Complete peer transport layer (LAN + BLE + P2P)
│   ├── discovery.rs        # Selected-interface mDNS discovery and BLE advertisements
│   ├── kcp.rs              # Private FFI wrapper over vendored C KCP
│   ├── kcp_socket.rs       # Shared UDP, KCP input/output, clock and tick settings
│   └── link.rs             # enum Link { Kcp(KcpLink), Ble(BleLink) } + LinkKind::{Lan, Direct, Ble}
├── session/                # Authenticated peer session & medium upgrade
│   ├── mod.rs              # Session handle + CoreEvent sink
│   ├── handshake.rs        # Clean rewrite: P-256 ECDH + cert verify + AES-GCM (RustCrypto)
│   ├── actor.rs            # Physical/logical framing loop
│   ├── device.rs           # Local device descriptors and service advertisements
│   ├── logical.rs          # Logical channel slots, pending requests and channel teardown
│   ├── channel.rs          # SDK association, encryption, reassembly and events
│   └── upgrade.rs          # Wi-Fi Direct P2P upgrade negotiation -> sys::p2p + Link::Kcp(Direct)
├── features/               # 7 vertical features emitting directly to CoreEvent
│   ├── apps.rs             # Phone app list & icons
│   ├── desktop/            # screen, input, drop, resource (hyper + tokio-rustls)
│   ├── mishare/            # Express file send/receive
│   ├── relay.rs            # Foreground app relay
│   ├── clipboard/          # UniversalClipboard wire protocol + MIME table + file channel
│   ├── hardware.rs         # Shared hardware metadata requests and replies for camera and calling
│   ├── camera/             # Association, RPC, preview stream signaling
│   └── calling/            # Call control & distributed audio signaling
└── sys/                    # Compile-time OS backends (`linux.rs` verified, `windows.rs` active milestone)
    ├── net/                # SO_BINDTODEVICE (Linux) / IP_UNICAST_IF (Windows)
    ├── wifi/               # netlink-sys + netlink-packet-core (Linux) / WLAN API (Windows)
    ├── ble/                # zbus BlueZ scan + minimal L2CAP ATT (Linux) / WinRT BLE (Windows)
    └── p2p/                # zbus -> hyperclix-p2pd (Linux) / WinRT Wi-Fi Direct & WLAN (Windows)
```

#### `crates/hyperclix-app/` (Layer 2 App Services + Layer 3 Media + Layer 4 GPUI UI)
```text
crates/hyperclix-app/
├── Cargo.toml
├── assets/
│   ├── icons/              # App & tray icons
│   └── locales/            # Pure-Rust embedded i18n JSON files (zh-CN.json, en-US.json)
└── src/
    ├── main.rs             # GPUI Application bootstrap, Tokio runtime bridge, window/tray lifecycle
    ├── state.rs            # [App Layer] Single AppState, unified config.json, tracing logs, CoreEvent handler
    ├── actor.rs            # [App Layer] Single Tokio actor loop, discovery/profile/update orchestration, UI signals
    ├── i18n.rs             # [App Layer] Embedded locale table & lookup
    ├── clipboard.rs        # [App Layer] Minimal clipboard coordinator (~30-line 2-layer echo guard)
    ├── notify.rs           # [App Layer] Minimal notification hub (received files + incoming calls)
    ├── media/              # [Media Layer] In-process WFD, FFmpeg decode & PipeWire audio/vcam
    │   ├── mod.rs          # Media session coordinator wiring Session streams <-> Player / Call / FrameSink
    │   ├── wfd/            # RTSP negotiation, RTP/MPEG-TS demux, camera TS/PES decryption, bounded queue
    │   ├── player/         # FFmpeg decode, VA-API + SW fallback, direct GPU frame output, 48 kHz audio
    │   └── call/           # Bidirectional 16 kHz PCM/MPEG-TS + AES-128-ECB call audio
    ├── sys/                # OS desktop & media backends (`linux.rs` verified, `windows.rs` active milestone)
    │   ├── window/         # [App] Window options, capability flags, notices (Linux / Windows)
    │   ├── tray/           # [App] ksni D-Bus SNI (Linux) / Win32 Shell_NotifyIconW (Windows)
    │   ├── instance/       # [App] zbus well-known name activation (Linux) / Win32 Mutex + activation (Windows)
    │   ├── clipboard/      # [App] Wayland wl-clipboard-rs (Linux) / Win32 clipboard + CF_HDROP (Windows)
    │   ├── notify/         # [App] zbus Notifications + FileManager1 (Linux) / WinRT Toast + Explorer (Windows)
    │   ├── audio/          # [Media] PipeWire 48k playback + 16k duplex (Linux) / WASAPI (Windows)
    │   ├── hwaccel/        # [Media] VA-API (Linux) / D3D11VA (Windows)
    │   └── vcam/           # [Media] PipeWire Video/Source (Linux) / Win11 MFCreateVirtualCamera (Windows)
    └── ui/                 # [UI Layer] Pure-Rust GPUI views & native GPU viewer windows
        ├── mod.rs          # Root shell, theme, navigation, reactive AppState binding
        ├── account.rs      # Account & QR login view
        ├── devices.rs      # LAN + BLE discovery, connect & P2P upgrade view
        ├── workspace.rs    # Connected dashboard: Apps launcher, MiShare, App Relay, Settings, Logs
        ├── viewer.rs       # Native GPUI screen/app/camera mirror window (direct GPU texture + direct input)
        └── call.rs         # Incoming & active voice call controls
```

### Dependency Boundaries and Advisory Size Targets

```text
hyperclix-app (App + Media + GPUI UI) ──► hyperclix-core ──► hyperclix-proto
hyperclix-p2pd (standalone Linux privileged binary)
```

| Crate | Layer | Scope | Target LOC |
| :--- | :--- | :--- | ---: |
| `hyperclix-proto` | Layer 1 (Core) | Pure Rust (zero OS deps) | ~2,800–3,000 |
| `hyperclix-core` | Layer 1 (Core) | Core and `sys/` (Linux active) | ~8,000–9,500 |
| `hyperclix-p2pd` | Layer 1 (Core) | Linux only | ~1,740 |
| `hyperclix-app` | Layers 2–4 | App (~2.0k) + Media (~3.0k) + GPUI UI (~3.5k) | ~7,000–9,000 |
| **Total** | **4 crates** | **Rust source including UI** | **~19,500–23,500** |

Use line counts to guide reviews for duplication and dead code. A cohesive implementation can exceed these targets.

---

## 3. Flat Data Flow & Hot Paths

### Adapter ownership and transport

- Settings enumerate candidate adapters for user selection. App state persists two independent OS IDs, `lan_adapter_id` and `wifi_adapter_id`, and passes them to `ConnectOptions`. Both may refer to the same adapter. Omitting either disables its transport, even on a single-adapter host.
- `discover_lan(adapter_id, duration)` scopes mDNS to the selected interface index. A `LanEndpoint` describes the peer. Core resolves the selected adapter's current IPv4 at connection time. Only that adapter's gateway can supply a missing peer IP during BLE-to-LAN setup.
- Wi-Fi Direct capability checks and group setup use the chosen physical radio. The helper creates a temporary interface on that radio. The active lease supplies the binding for all traffic over that link.
- `net` propagates pinning errors. Loopback and receive-only wildcard sockets are exempt. SDK channels retain the IP addresses and binding of the link on which they opened.
- `KcpSocket` owns UDP and KCP state. One actor timer drives the primary and staging links. Each SDK channel drives its own socket in its existing event loop. Both use the same 10 ms interval and skip missed ticks.

### Session identity and events

Use `SessionSummary.session_id` to index the session map from the first update through disconnection. `device_id` identifies the peer and starts empty until the handshake supplies it. Disconnecting wakes all pending inbound-channel waits.

Each session owns one [HardwareService](../crates/hyperclix-core/src/features/hardware.rs). The session actor hands incoming SDK channels to `SessionShared::deliver_inbound`. The hardware service subscribes to incoming metadata channels before the actor flushes the port reply. Other channels remain available through `Session::accept_channel`.

`CameraPreview` can receive query and binding replies on either its outgoing channel or the peer's metadata channel. `CallController` registers the local speaker and microphone when listening starts and removes them on stop or drop. With listening disabled, the service answers discovery with an empty device list and continues to deliver camera replies.

- **Single State & Reactive GPUI Binding**: `hyperclix-core` pushes events into one `CoreEvent` sink owned by `AppState`, which updates GPUI reactive state (`Entity` / `Global` + `cx.notify()`) directly in memory. Zero JSON serialization bridge, zero `*Dto` mirror types, zero `ts_rs`.
- **Media Hot Path (Zero IPC, Zero WebSocket)**: `media::wfd` writes compressed bytes straight into an in-process bounded queue read by `media::player` (FFmpeg VA-API/SW decode -> shared latest-frame buffer -> direct GPUI GPU texture rendering in `ui/viewer.rs`). Zero `DuplexStream`, zero local socket, zero localhost WebSocket, zero WebGL2.
- **Input Hot Path (Zero RPC)**: GPUI viewer window mouse/touch/scroll/key/drag-drop events call the active `Session` directly in memory.
- **Thread Isolation**: GPUI runs on the main UI thread; Tokio runs on its multi-threaded async worker pool; PipeWire runs on a dedicated native thread. All cross-boundary handoffs use non-blocking channels or latest-frame slots.
- **Clipboard Echo Suppression (~30 LOC)**:
  1. OS fast-path: Linux Wayland attaches a fixed per-process random token in custom MIME `application/x-hyperclix-origin`.
  2. Clipboard-manager guard (survives KDE Klipper / CopyQ stripping custom MIME): store a single `last_remote_hash: [u8; 32]` (SHA-256 of canonical written payload) and skip matching local change events.

---

## 4. `sys/{linux,windows}` & Crate Matrix

| Capability | Cross-Platform Crate | Linux (`sys/*/linux.rs`) | Windows (`sys/*/windows.rs`) |
| :--- | :--- | :--- | :--- |
| **UI & File Dialogs** | `gpui` (+ `gpui-component`) | Native Wayland (primary) + limited X11 via GPUI / XDG Portal | Native Win32 / DirectX via GPUI |
| **Adapter & Gateway Enum** | `netdev` (`default-features = false, features = ["gateway"]`) | — | — |
| **Autostart** | `auto-launch` | — | — |
| **Open File / URL** | `open` | — | — |
| **Locale Detection** | — | `LC_ALL` / `LC_MESSAGES` / `LANG` (`sys::system_locale`) | `GetUserDefaultLocaleName` (`sys::system_locale`) |
| **Socket Pinning** | `socket2` | `SO_BINDTODEVICE` (`hyperclix-core/src/sys/net`) | `IP_UNICAST_IF` (`hyperclix-core/src/sys/net`) |
| **Wi-Fi Concurrency** | — | `netlink-sys` + `netlink-packet-core` (~150 LOC) | Win32 WLAN API |
| **BLE Scan & GATT** | — | `zbus` BlueZ scan + minimal L2CAP ATT (zero `libdbus` C dep) | WinRT `Devices.Bluetooth` |
| **Wi-Fi Direct P2P** | — | `zbus` -> `hyperclix-p2pd` | WinRT Wi-Fi Direct / WLAN API |
| **System Tray** | — | `ksni` (pure-Rust D-Bus SNI over `zbus`, zero GTK) | Win32 `Shell_NotifyIconW` |
| **Single-Instance Handoff** | — | `zbus` session D-Bus well-known name activation | Win32 Named Mutex + window activation |
| **Clipboard** | — | `wl-clipboard-rs` (pure Wayland) | Win32 `AddClipboardFormatListener` + `CF_HDROP` |
| **Notify & Reveal File** | — | `zbus` Notifications + `FileManager1` | WinRT Toast + `SHOpenFolderAndSelectItems` |
| **Audio (48k Play + 16k Duplex)** | — | `pipewire` (zero ALSA) | WASAPI (dedicated COM/MTA thread) |
| **Video HW Decode** | `ffmpeg-next` | VA-API (`/dev/dri/renderD*`) | D3D11VA |
| **Virtual Camera** | — | `pipewire` `Video/Source` | Win11 `MFCreateVirtualCamera` |

---

## 5. Merging Back to `ZeroFormStudio/HyperClix` (v1 -> v2)

1. Archive v1 in the original repository: `git branch v1 origin/main && git push -u origin v1`.
2. Develop v2 cleanly in the local HyperClix workspace (`2.0.0-alpha.1` / `2.0.0`).
3. Promote v2 to `main` without force-pushing:
   ```bash
   git remote add origin https://github.com/ZeroFormStudio/HyperClix.git
   git fetch origin
   git merge -s ours origin/main --allow-unrelated-histories -m "chore: switch main to HyperClix v2"
   git push origin main
   ```

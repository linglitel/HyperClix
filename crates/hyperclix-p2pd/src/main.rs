//! Sandboxed non-root Wi-Fi Direct GC daemon (`hyperclix-p2pd`).
//!
//! Creates an isolated concurrent virtual interface (`hcp2p0..7`), runs a private
//! `wpa_supplicant` + built-in `AF_PACKET` DHCPv4 (`dhcproto` + `etherparse`) and
//! configures the interface strictly via `rtnetlink`. Host primary Wi-Fi (`wlp1s0`),
//! default route, DNS, and system `wpa_supplicant` are NEVER touched.

#[cfg(target_os = "linux")]
mod dbus;
#[cfg(target_os = "linux")]
mod dhcp;
#[cfg(target_os = "linux")]
mod lease;
#[cfg(target_os = "linux")]
mod net;
#[cfg(target_os = "linux")]
mod wpa;

#[cfg(target_os = "linux")]
#[derive(Debug, clap::Parser)]
#[command(
    name = "hyperclix-p2pd",
    version,
    about = "HyperClix sandboxed Wi-Fi Direct GC helper daemon (System D-Bus service)"
)]
struct Cli {
    /// Seconds with zero active leases before the daemon auto-exits (0 disables auto-exit).
    #[arg(long, default_value_t = 30)]
    idle_timeout_secs: u64,
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() {
    use clap::Parser as _;
    if let Err(error) = dbus::run(Cli::parse().idle_timeout_secs).await {
        eprintln!("[hyperclix-p2pd] fatal: {error:#}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("[hyperclix-p2pd] Wi-Fi Direct helper daemon is only supported on Linux.");
    std::process::exit(1);
}

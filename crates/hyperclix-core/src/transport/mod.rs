//! Peer discovery (LAN + BLE), vendored C KCP wrapper, and static `Link` enum.
pub mod discovery;
mod kcp;
pub(crate) mod kcp_socket;
pub mod link;

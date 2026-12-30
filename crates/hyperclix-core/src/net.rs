//! Explicit LAN adapter resolution and LAN / Wi-Fi Direct socket binding.
use crate::sys::net as sys_net;
pub use crate::sys::wifi::validate_station as validate_adapter_id;
use anyhow::{Context, ensure};
use bytes::Bytes;
use http_body_util::Empty;
use hyper::{Method, Request, Response, body::Incoming, client::conn::http1, header};
use hyper_util::rt::TokioIo;
use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpSocket, TcpStream, UdpSocket},
};
use tokio_rustls::TlsConnector;

/// Adapter pinning target for bypassing VPN/TUN policy routing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetBindTarget {
    /// OS interface identifier (Linux interface name / Windows adapter GUID).
    pub name: Option<String>,
    /// Current OS interface index for interface-scoped discovery.
    pub index: Option<u32>,
}

impl NetBindTarget {
    pub fn from_name(name: impl AsRef<str>) -> Self {
        let trimmed = name.as_ref().trim();
        Self {
            name: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
            index: None,
        }
    }
}

/// Stable adapter choices. No address or route becomes part of the selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    /// Stable OS adapter identifier persisted in config (`wlan0` on Linux, adapter GUID on Windows).
    pub id: String,
    /// Human-readable display label (`friendly_name` or `description` when provided, else `id`).
    pub name: String,
    pub wireless: bool,
}

fn adapter_display_name(
    id: &str,
    friendly_name: Option<&str>,
    description: Option<&str>,
) -> String {
    [friendly_name, description]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or(id)
        .to_owned()
}

pub async fn adapters() -> anyhow::Result<Vec<Adapter>> {
    Ok(tokio::task::spawn_blocking(|| {
        netdev::get_interfaces()
            .into_iter()
            .filter_map(|i| {
                validate_adapter_id(&i.name).ok()?;
                let wireless = crate::sys::wifi::is_station(&i.name);
                if !sys_net::is_selectable(&i, wireless) {
                    return None;
                }
                let name = adapter_display_name(
                    &i.name,
                    i.friendly_name.as_deref(),
                    i.description.as_deref(),
                );
                Some(Adapter {
                    wireless,
                    id: i.name,
                    name,
                })
            })
            .collect()
    })
    .await?)
}

/// Current network settings for the one LAN adapter selected by the user.
pub(crate) struct LanAdapter {
    pub target: NetBindTarget,
    pub wireless: bool,
    pub address: Ipv4Addr,
    pub gateway: Option<Ipv4Addr>,
}

impl LanAdapter {
    pub async fn resolve(adapter_id: &str) -> anyhow::Result<Self> {
        let id = adapter_id.trim().to_owned();
        ensure!(!id.is_empty(), "no LAN adapter selected");
        // netdev reads OS interface and route tables synchronously.
        tokio::task::spawn_blocking(move || {
            let iface = netdev::get_interfaces()
                .into_iter()
                .find(|iface| iface.name == id)
                .with_context(|| format!("selected LAN adapter {id} is unavailable"))?;
            ensure!(iface.is_up(), "selected LAN adapter {id} is down");
            let address = iface
                .ipv4
                .iter()
                .map(|net| net.addr())
                .find(|ip| !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast())
                .with_context(|| format!("selected LAN adapter {id} has no IPv4 address"))?;
            Ok(Self {
                wireless: crate::sys::wifi::is_station(&id),
                target: NetBindTarget {
                    name: Some(iface.name),
                    index: (iface.index != 0).then_some(iface.index),
                },
                address,
                gateway: iface
                    .gateway
                    .and_then(|gw| gw.ipv4.into_iter().find(|ip| !ip.is_unspecified())),
            })
        })
        .await?
    }
}

/// Check the selected interface using the same rules as LAN discovery and connection.
pub async fn check_lan(adapter_id: &str) -> anyhow::Result<()> {
    LanAdapter::resolve(adapter_id).await.map(drop)
}

/// Only loopback and receive-only wildcard sockets may omit an adapter.
fn pin_target(
    local_ip: Ipv4Addr,
    target: Option<&NetBindTarget>,
    allow_wildcard: bool,
) -> io::Result<Option<&NetBindTarget>> {
    match target {
        _ if local_ip.is_loopback() => Ok(None),
        Some(target) => Ok(Some(target)),
        None if allow_wildcard && local_ip.is_unspecified() => Ok(None),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing network adapter",
        )),
    }
}

/// Pin UDP to the selected adapter. Unpinned wildcard binds are receive-only.
pub async fn bind_udp(
    local_ip: Ipv4Addr,
    port: u16,
    target: Option<&NetBindTarget>,
) -> io::Result<UdpSocket> {
    let socket = udp_socket(local_ip, port, target, false, None)?;
    UdpSocket::from_std(socket.into())
}

/// mDNS shares a wildcard port with local responders. Both directions use the
/// selected device, with the multicast interface set to its current IPv4.
pub(crate) fn bind_multicast(
    adapter: &LanAdapter,
    group: Ipv4Addr,
    port: u16,
) -> io::Result<UdpSocket> {
    let socket = udp_socket(
        Ipv4Addr::UNSPECIFIED,
        port,
        Some(&adapter.target),
        true,
        None,
    )?;
    socket.set_multicast_if_v4(&adapter.address)?;
    socket.set_multicast_ttl_v4(255)?;
    socket.join_multicast_v4(&group, &adapter.address)?;
    UdpSocket::from_std(socket.into())
}

fn udp_socket(
    local_ip: Ipv4Addr,
    port: u16,
    target: Option<&NetBindTarget>,
    reuse: bool,
    recv_buf_bytes: Option<usize>,
) -> io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    if let Some(target) = pin_target(local_ip, target, true)? {
        sys_net::pin(&socket, target)?;
    }
    socket.set_nonblocking(true)?;
    if reuse {
        socket.set_reuse_address(true)?;
    }
    if let Some(size) = recv_buf_bytes
        && let Err(err) = socket.set_recv_buffer_size(size)
    {
        tracing::debug!("UDP SO_RCVBUF resize skipped: {err}");
    }
    socket.bind(&SocketAddr::from((local_ip, port)).into())?;
    Ok(socket)
}

fn rtp_bind_ip(local_ip: Ipv4Addr, bind_local: bool) -> Ipv4Addr {
    if bind_local || !sys_net::PIN_COVERS_INBOUND || local_ip.is_loopback() {
        local_ip
    } else {
        Ipv4Addr::UNSPECIFIED
    }
}

/// Bind an RFC 3550 adjacent `(even RTP, odd RTCP = RTP + 1)` UDP socket pair pinned to the
/// selected adapter. Receive-only sinks (`bind_local = false`) bind RTP on wildcard only when
/// OS socket pinning constrains inbound traffic; otherwise both sockets bind `local_ip`.
pub async fn bind_udp_pair(
    local_ip: Ipv4Addr,
    target: Option<&NetBindTarget>,
    bind_local: bool,
    recv_buf_bytes: Option<usize>,
) -> io::Result<(UdpSocket, UdpSocket, u16)> {
    let rtp_ip = rtp_bind_ip(local_ip, bind_local);
    let rtcp_ip = local_ip;
    // Validate pinning up front so non-loopback calls without a valid adapter never retry silently.
    if !local_ip.is_loopback() && target.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing network adapter",
        ));
    }
    let mut last_err = None;
    for _ in 0..16 {
        let first = udp_socket(rtp_ip, 0, target, false, recv_buf_bytes)?;
        let first_port = first.local_addr()?.as_socket_ipv4().map_or(0, |a| a.port());
        let pair = if first_port % 2 == 0 {
            udp_socket(rtcp_ip, first_port + 1, target, false, None)
                .map(|rtcp| (first, rtcp, first_port))
        } else if first_port > 1 {
            let even_port = first_port - 1;
            let rtcp_res = if rtcp_ip == rtp_ip {
                Ok(first)
            } else {
                drop(first);
                udp_socket(rtcp_ip, first_port, target, false, None)
            };
            rtcp_res.and_then(|rtcp| {
                udp_socket(rtp_ip, even_port, target, false, recv_buf_bytes)
                    .map(|rtp| (rtp, rtcp, even_port))
            })
        } else {
            continue;
        };
        match pair {
            Ok((rtp, rtcp, rtp_port)) => {
                return Ok((
                    UdpSocket::from_std(rtp.into())?,
                    UdpSocket::from_std(rtcp.into())?,
                    rtp_port,
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => last_err = Some(err),
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AddrInUse,
            "failed to bind adjacent even/odd UDP port pair",
        )
    }))
}

/// Connect an outbound TCP stream pinned to the matching OS adapter with an explicit timeout.
pub async fn connect_tcp_timeout(
    local_ip: Ipv4Addr,
    peer: Ipv4Addr,
    port: u16,
    target: Option<&NetBindTarget>,
    timeout: Duration,
) -> io::Result<TcpStream> {
    tokio::time::timeout(timeout, connect_tcp(local_ip, peer, port, target))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP connection timed out"))?
}

/// Bind a TCP listener on `(local_ip, port)` and pin it to the matching OS adapter.
pub fn bind_tcp_listener(
    local_ip: Ipv4Addr,
    port: u16,
    target: Option<&NetBindTarget>,
) -> io::Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    if let Some(target) = pin_target(local_ip, target, true)? {
        sys_net::pin(&socket, target)?;
    }
    socket.bind(SocketAddr::from((local_ip, port)))?;
    socket.listen(128)
}

/// Connect an outbound TCP stream pinned to the matching OS adapter.
pub async fn connect_tcp(
    local_ip: Ipv4Addr,
    peer: Ipv4Addr,
    port: u16,
    target: Option<&NetBindTarget>,
) -> io::Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    if let Some(target) = pin_target(local_ip, target, false)? {
        sys_net::pin(&socket, target)?;
    }
    if !local_ip.is_unspecified() {
        socket.bind(SocketAddr::from((local_ip, 0)))?;
    }
    socket.connect(SocketAddr::from((peer, port))).await
}

/// Perform an HTTP/1.1 GET pinned to the channel address and OS adapter (`SO_BINDTODEVICE` on
/// Linux, `IP_UNICAST_IF` on Windows) without proxies or redirects.
pub(crate) async fn http_get_pinned(
    raw_url: &str,
    local_ip: Ipv4Addr,
    target: &NetBindTarget,
    timeout: Duration,
) -> anyhow::Result<Response<Incoming>> {
    ensure!(
        !local_ip.is_unspecified() && !local_ip.is_multicast() && !local_ip.is_broadcast(),
        "invalid local address for HTTP download"
    );
    let validate_target = target.clone();
    tokio::task::spawn_blocking(move || sys_net::validate(&validate_target)).await??;
    let parsed = url::Url::parse(raw_url).context("invalid HTTP download URL")?;
    let is_https = match parsed.scheme() {
        "http" => false,
        "https" => true,
        _ => anyhow::bail!("unsupported HTTP download URL"),
    };
    let host = parsed
        .host_str()
        .context("HTTP download URL missing host")?;
    let port = parsed
        .port_or_known_default()
        .context("HTTP download URL missing port")?;
    let peer_ip = match host.parse::<Ipv4Addr>() {
        Ok(ip) => ip,
        Err(_) => tokio::net::lookup_host((host, port))
            .await
            .context("resolve HTTP download host")?
            .find_map(|addr| match addr {
                SocketAddr::V4(v4) => Some(*v4.ip()),
                SocketAddr::V6(_) => None,
            })
            .context("HTTP download host has no IPv4 address")?,
    };
    let path_and_query = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_owned(),
    };
    let host_header = match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let remaining = || {
        deadline
            .checked_duration_since(tokio::time::Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "HTTP request timed out"))
    };
    let tcp = connect_tcp_timeout(local_ip, peer_ip, port, Some(target), remaining()?).await?;
    if is_https {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[expect(
            deprecated,
            reason = "ring provider avoids heavy C/CMake aws-lc-sys dependency"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server_name = rustls_pki_types::ServerName::try_from(host.to_owned())
            .map_err(|_| anyhow::anyhow!("invalid TLS server name `{host}`"))?;
        let tls = tokio::time::timeout(
            remaining()?,
            TlsConnector::from(Arc::new(cfg)).connect(server_name, tcp),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out"))??;
        send_http1_get(tls, &path_and_query, &host_header, remaining()?).await
    } else {
        send_http1_get(tcp, &path_and_query, &host_header, remaining()?).await
    }
}

async fn send_http1_get<S>(
    stream: S,
    path_and_query: &str,
    host_header: &str,
    timeout: Duration,
) -> anyhow::Result<Response<Incoming>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let req = Request::builder()
        .method(Method::GET)
        .uri(path_and_query)
        .header(header::HOST, host_header)
        .header(header::CONNECTION, "close")
        .body(Empty::<Bytes>::new())?;
    tokio::time::timeout(timeout, async move {
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender.send_request(req).await?)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "HTTP response timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    #[test]
    fn adapter_display_name_prefers_friendly_then_description_then_id() {
        assert_eq!(
            adapter_display_name("{GUID-1}", Some("Wi-Fi"), Some("Intel AX211")),
            "Wi-Fi"
        );
        assert_eq!(
            adapter_display_name("{GUID-2}", Some("  "), Some("Realtek PCIe")),
            "Realtek PCIe"
        );
        assert_eq!(adapter_display_name("wlan0", None, None), "wlan0");
    }

    #[tokio::test]
    async fn binds_loopback_sockets_without_adapter() {
        let udp = bind_udp(Ipv4Addr::LOCALHOST, 0, None).await.unwrap();
        assert_eq!(
            udp.local_addr().unwrap().ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        let listener = bind_tcp_listener(Ipv4Addr::LOCALHOST, 0, None).unwrap();
        assert_eq!(
            listener.local_addr().unwrap().ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
    }

    #[tokio::test]
    async fn never_substitutes_an_unselected_or_missing_adapter() {
        const MISSING: &str = "hc-no-such-if";
        assert!(LanAdapter::resolve("  ").await.is_err());
        assert!(LanAdapter::resolve(MISSING).await.is_err());
        let ip = Ipv4Addr::new(192, 0, 2, 1);
        assert_eq!(
            bind_udp(ip, 0, None).await.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            connect_tcp(Ipv4Addr::UNSPECIFIED, ip, 1, None)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let missing = NetBindTarget::from_name(MISSING);
        assert!(
            bind_udp(Ipv4Addr::UNSPECIFIED, 0, Some(&missing))
                .await
                .is_err()
        );
        assert!(bind_tcp_listener(Ipv4Addr::UNSPECIFIED, 0, Some(&missing)).is_err());
    }

    #[tokio::test]
    async fn http_get_pinned_requires_an_explicit_adapter() {
        let loopback = NetBindTarget::from_name(crate::sys::net::loopback_adapter());
        assert!(
            http_get_pinned(
                "http://127.0.0.1:1/",
                Ipv4Addr::UNSPECIFIED,
                &loopback,
                Duration::from_secs(1),
            )
            .await
            .is_err()
        );
        let missing = NetBindTarget::default();
        assert!(
            http_get_pinned(
                "http://127.0.0.1:1/",
                Ipv4Addr::LOCALHOST,
                &missing,
                Duration::from_secs(1),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn bind_udp_pair_binds_adjacent_ports_and_enforces_adapter_pinning() {
        let (rtp, rtcp, port) = bind_udp_pair(Ipv4Addr::LOCALHOST, None, false, Some(256 * 1024))
            .await
            .unwrap();
        assert_eq!(port % 2, 0);
        assert_eq!(rtp.local_addr().unwrap().port(), port);
        assert_eq!(rtcp.local_addr().unwrap().port(), port + 1);

        let (src_rtp, src_rtcp, src_port) = bind_udp_pair(Ipv4Addr::LOCALHOST, None, true, None)
            .await
            .unwrap();
        assert_eq!(src_port % 2, 0);
        assert_eq!(src_rtp.local_addr().unwrap().port(), src_port);
        assert_eq!(src_rtcp.local_addr().unwrap().port(), src_port + 1);

        let non_loopback = Ipv4Addr::new(192, 0, 2, 10);
        assert_eq!(rtp_bind_ip(non_loopback, true), non_loopback);
        assert_eq!(
            rtp_bind_ip(non_loopback, false),
            if sys_net::PIN_COVERS_INBOUND {
                Ipv4Addr::UNSPECIFIED
            } else {
                non_loopback
            }
        );
        for bind_local in [false, true] {
            assert_eq!(
                bind_udp_pair(non_loopback, None, bind_local, None)
                    .await
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
            let missing = NetBindTarget::from_name("hc-no-such-if");
            assert!(
                bind_udp_pair(non_loopback, Some(&missing), bind_local, None)
                    .await
                    .is_err()
            );
        }
    }
}

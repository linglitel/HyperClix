//! Pure-Rust `hyper` + `tokio-rustls` HTTPS/1.1 Range file server for screen drag-and-drop.
use crate::{
    account::Account,
    net,
    session::{Channel, Session},
    sys::read_file_at,
};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use der::Encode as _;
use http_body_util::{BodyExt, Empty, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Body, Frame, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use pkcs8::EncodePrivateKey as _;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context as TaskCtx, Poll},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::{JoinHandle, JoinSet},
};
use tokio_rustls::TlsAcceptor;

struct ServedFile {
    file: File,
    name: String,
    size: u64,
    done: AtomicBool,
}

struct ServerState {
    files: BTreeMap<String, Arc<ServedFile>>,
    bytes: AtomicU64,
    completed: AtomicUsize,
}

pub(super) struct ResourceServer {
    state: Arc<ServerState>,
    local_ip: Ipv4Addr,
    port: u16,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Result<()>>>,
}

impl ResourceServer {
    pub(super) async fn start(
        session: &Session,
        channel: &Channel,
        paths: Vec<PathBuf>,
    ) -> Result<Self> {
        let files = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut files = BTreeMap::new();
            for path in paths {
                let file = File::open(&path).context("open dropped file")?;
                let meta = file.metadata()?;
                ensure!(meta.is_file(), "drop requires regular files");
                let name = path
                    .file_name()
                    .context("dropped file missing name")?
                    .to_string_lossy()
                    .into_owned();
                files.insert(
                    uuid::Uuid::new_v4().simple().to_string(),
                    Arc::new(ServedFile {
                        file,
                        name,
                        size: meta.len(),
                        done: AtomicBool::new(false),
                    }),
                );
            }
            Ok(files)
        })
        .await
        .context("drop file preparation worker stopped")??;
        let local_ip = channel.local_ip();
        let listener = net::bind_tcp_listener(local_ip, 0, Some(channel.bind_target()))?;
        let port = listener.local_addr()?.port();
        let tls = build_tls_acceptor(session.account())?;
        let state = Arc::new(ServerState {
            files,
            bytes: AtomicU64::new(0),
            completed: AtomicUsize::new(0),
        });
        let (stop, mut stopped) = watch::channel(false);
        let peer_ip = channel.peer_ip();
        let srv_state = state.clone();
        let task = tokio::spawn(async move {
            let mut conns = JoinSet::new();
            loop {
                tokio::select! {
                    _ = stopped.changed() => break,
                    acc = listener.accept() => {
                        let (sock, peer) = acc?;
                        if peer.ip() != IpAddr::V4(peer_ip) {
                            continue;
                        }
                        let (st, tls, mut cstop) = (srv_state.clone(), tls.clone(), stopped.clone());
                        conns.spawn(async move {
                            let _ = tokio::select! {
                                r = serve_conn(sock, tls, st) => r,
                                _ = cstop.changed() => Ok(()),
                            };
                        });
                    }
                    Some(_) = conns.join_next() => {}
                }
            }
            conns.abort_all();
            while conns.join_next().await.is_some() {}
            Ok(())
        });
        Ok(Self {
            state,
            local_ip,
            port,
            stop,
            task: Some(task),
        })
    }

    pub(super) fn clip_data(&self) -> Vec<u8> {
        let entries: Vec<_> = self
            .state
            .files
            .iter()
            .map(|(id, f)| hyperclix_proto::messages::files::ResourceEntry {
                url: format!(
                    "https://{}:{}/api/1.0/file?id={id}",
                    self.local_ip, self.port
                ),
                name: f.name.clone(),
                size: f.size,
            })
            .collect();
        hyperclix_proto::messages::files::resource_list(&entries)
    }

    pub(super) async fn close(mut self) -> Result<(usize, usize, u64)> {
        self.stop.send_replace(true);
        if let Some(t) = self.task.take() {
            t.await??;
        }
        Ok((
            self.state.files.len(),
            self.state.completed.load(Ordering::Relaxed),
            self.state.bytes.load(Ordering::Relaxed),
        ))
    }
}

impl Drop for ResourceServer {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

fn build_tls_acceptor(account: &Account) -> Result<TlsAcceptor> {
    let certs = vec![
        CertificateDer::from(account.cert3.to_der()?),
        CertificateDer::from(account.cert2.to_der()?),
    ];
    let pkcs8 = account
        .pkey
        .to_pkcs8_der()
        .map_err(|e| anyhow::anyhow!("encode TLS key: {e}"))?;
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8.as_bytes().to_vec()));
    #[expect(
        deprecated,
        reason = "ring provider avoids heavy C/CMake aws-lc-sys dependency"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

async fn serve_conn(
    sock: tokio::net::TcpStream,
    tls: TlsAcceptor,
    state: Arc<ServerState>,
) -> Result<()> {
    let stream = tokio::time::timeout(Duration::from_secs(30), tls.accept(sock))
        .await
        .context("TLS handshake timeout")??;
    let svc = service_fn(move |req: Request<Incoming>| {
        let st = state.clone();
        async move { Ok::<_, hyper::Error>(route_request(&req, st)) }
    });
    http1::Builder::new()
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), svc)
        .await?;
    Ok(())
}

type RespBody = BoxBody<Bytes, io::Error>;

fn empty(status: StatusCode) -> Response<RespBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_LENGTH, 0)
        .body(Empty::new().map_err(|n| match n {}).boxed())
        .unwrap()
}

fn route_request(req: &Request<Incoming>, state: Arc<ServerState>) -> Response<RespBody> {
    let method = req.method();
    if method != Method::GET && method != Method::HEAD {
        return empty(StatusCode::METHOD_NOT_ALLOWED);
    }
    if !matches!(req.uri().path(), "/file" | "/api/1.0/file") {
        return empty(StatusCode::NOT_FOUND);
    }
    let id = req
        .uri()
        .query()
        .and_then(|q| {
            q.split('&').find_map(|kv| {
                kv.split_once('=')
                    .filter(|(k, _)| *k == "id")
                    .map(|(_, v)| v)
            })
        })
        .unwrap_or_default();
    let Some(res) = state.files.get(id).cloned() else {
        return empty(StatusCode::NOT_FOUND);
    };
    let (start, len, partial) = match req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
    {
        Some(hdr) => match parse_range(hdr, res.size) {
            Some((s, l)) => (s, l, true),
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_LENGTH, 0)
                    .header(header::CONTENT_RANGE, format!("bytes */{}", res.size))
                    .body(Empty::new().map_err(|n| match n {}).boxed())
                    .unwrap();
            }
        },
        None => (0, res.size, false),
    };
    let mut b = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_LENGTH, len)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes");
    if partial {
        b = b.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{}", start + len - 1, res.size),
        );
    }
    if method == Method::HEAD {
        return b
            .body(Empty::new().map_err(|n| match n {}).boxed())
            .unwrap();
    }
    let (tx, rx) = mpsc::channel(4);
    tokio::task::spawn_blocking(move || stream_range(&res, &state, start, len, &tx));
    b.body(StreamBody(rx).boxed()).unwrap()
}

fn stream_range(
    res: &ServedFile,
    state: &ServerState,
    start: u64,
    len: u64,
    tx: &mpsc::Sender<io::Result<Frame<Bytes>>>,
) {
    let mut sent = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    while sent < len {
        let want = (len - sent).min(buf.len() as u64) as usize;
        match read_file_at(&res.file, &mut buf[..want], start + sent) {
            Ok(0) => {
                let _ = tx.blocking_send(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file truncated",
                )));
                return;
            }
            Ok(n) => {
                sent += n as u64;
                state.bytes.fetch_add(n as u64, Ordering::Relaxed);
                if tx
                    .blocking_send(Ok(Frame::data(Bytes::copy_from_slice(&buf[..n]))))
                    .is_err()
                {
                    return;
                }
            }
            Err(err) => {
                let _ = tx.blocking_send(Err(err));
                return;
            }
        }
    }
    if start == 0 && len == res.size && !res.done.swap(true, Ordering::AcqRel) {
        state.completed.fetch_add(1, Ordering::Relaxed);
    }
}

struct StreamBody(mpsc::Receiver<io::Result<Frame<Bytes>>>);

impl Body for StreamBody {
    type Data = Bytes;
    type Error = io::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskCtx<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, io::Error>>> {
        self.0.poll_recv(cx)
    }
}

fn parse_range(hdr: &str, size: u64) -> Option<(u64, u64)> {
    let (s, e) = hdr.trim().strip_prefix("bytes=")?.split_once('-')?;
    let (start, end) = if s.is_empty() {
        let suffix: u64 = e.parse().ok()?;
        if suffix == 0 || size == 0 {
            return None;
        }
        (size.saturating_sub(suffix), size - 1)
    } else {
        let start: u64 = s.parse().ok()?;
        let end = if e.is_empty() {
            size.checked_sub(1)?
        } else {
            e.parse().ok()?
        };
        (start, end)
    };
    (start < size && end >= start && end < size).then(|| (start, end - start + 1))
}

#[cfg(test)]
mod tests {
    use super::parse_range;

    #[test]
    fn parses_http_byte_ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 100)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 500)));
        assert_eq!(parse_range("bytes=-200", 1000), Some((800, 200)));
        assert_eq!(parse_range("bytes=1000-1001", 1000), None);
        assert_eq!(parse_range("bytes=10-5", 1000), None);
    }
}

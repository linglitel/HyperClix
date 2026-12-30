//! System D-Bus service `xyz.zeroform.HyperClix.P2P` with Polkit auth,
//! `NameOwnerChanged` crash auto-cleanup, and idle auto-exit.
use crate::{
    lease::{Lease, LeaseRequest, establish_lease},
    net::{ensure_net_capabilities, validate_params},
};
use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use std::{
    collections::{BTreeMap, HashMap},
    net::Ipv4Addr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Notify};
use zbus::{Connection, Proxy, fdo, message::Header, zvariant::Value};

const P2P_BUS_NAME: &str = "xyz.zeroform.HyperClix.P2P";
const P2P_OBJECT_PATH: &str = "/xyz/zeroform/HyperClix/P2P";
const P2P_POLKIT_ACTION: &str = "xyz.zeroform.hyperclix.p2p.join";

struct DaemonState {
    leases: BTreeMap<String, Lease>,
    /// Tracks active `Join` calls (`lease_id -> (sender_unique_name, vanished)`),
    /// so `owner_watcher` can flag callers that vanish mid-join before insertion.
    in_flight_joins: HashMap<String, (String, bool)>,
    last_activity: Instant,
    nl: rtnetlink::Handle,
    bus: Connection,
}

#[derive(Clone)]
struct P2pService {
    state: Arc<Mutex<DaemonState>>,
    join_lock: Arc<Mutex<()>>,
    activity: Arc<Notify>,
}

struct InFlightGuard {
    lease_id: Option<String>,
    state: Arc<Mutex<DaemonState>>,
    activity: Arc<Notify>,
}

impl InFlightGuard {
    fn disarm(&mut self) {
        self.lease_id = None;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let Some(lease_id) = self.lease_id.take() else {
            return;
        };
        let state = self.state.clone();
        let activity = self.activity.clone();
        tokio::spawn(async move {
            let mut st = state.lock().await;
            st.in_flight_joins.remove(&lease_id);
            st.last_activity = Instant::now();
            drop(st);
            activity.notify_waiters();
        });
    }
}

#[zbus::interface(name = "xyz.zeroform.HyperClix.P2P")]
impl P2pService {
    async fn join(
        &self,
        #[zbus(header)] header: Header<'_>,
        station: &str,
        ssid: &str,
        password: &str,
        client_ip: &str,
        timeout_ms: u64,
    ) -> fdo::Result<(String, String, String)> {
        let sender = header
            .sender()
            .map(|s| s.to_string())
            .ok_or_else(|| fdo::Error::AccessDenied("missing D-Bus sender".into()))?;
        let lease_id = uuid::Uuid::new_v4().simple().to_string();
        let bus = {
            let mut st = self.state.lock().await;
            st.in_flight_joins
                .insert(lease_id.clone(), (sender.clone(), false));
            st.last_activity = Instant::now();
            st.bus.clone()
        };
        self.activity.notify_waiters();
        let mut in_flight = InFlightGuard {
            lease_id: Some(lease_id.clone()),
            state: self.state.clone(),
            activity: self.activity.clone(),
        };
        check_polkit(&bus, &sender)
            .await
            .map_err(|e| fdo::Error::AccessDenied(format!("{e:#}")))?;

        let parsed_client_ip = if client_ip.trim().is_empty() {
            None
        } else {
            Some(
                client_ip
                    .trim()
                    .parse::<Ipv4Addr>()
                    .map_err(|e| fdo::Error::InvalidArgs(format!("invalid client_ip: {e}")))?,
            )
        };
        validate_params(station, ssid, password)
            .map_err(|e| fdo::Error::InvalidArgs(format!("{e:#}")))?;

        // Serialize interface allocation + setup so concurrent Join calls never race on hcp2pN.
        let _join_guard = self.join_lock.lock().await;
        let nl = self.state.lock().await.nl.clone();
        let lease = establish_lease(
            &nl,
            LeaseRequest {
                lease_id: &lease_id,
                owner: sender.clone(),
                station,
                ssid,
                password,
                client_ip: parsed_client_ip,
                timeout_ms,
            },
        )
        .await
        .map_err(|e| fdo::Error::Failed(format!("{e:#}")))?;

        // Verify caller is still connected on the system bus before committing the lease,
        // without holding `self.state` across D-Bus I/O.
        let owner_alive_on_bus = match zbus::names::BusName::try_from(sender.as_str()) {
            Ok(bus_name) => match fdo::DBusProxy::new(&bus).await {
                Ok(proxy) => proxy.name_has_owner(bus_name).await.unwrap_or(false),
                Err(_) => false,
            },
            Err(_) => false,
        };

        let vif = lease.vif.clone();
        let ip_str = lease.local_ip.to_string();
        let orphan_lease = {
            let mut st = self.state.lock().await;
            let vanished_in_watcher = st
                .in_flight_joins
                .get(&lease_id)
                .is_some_and(|(_, vanished)| *vanished);
            st.last_activity = Instant::now();
            if owner_alive_on_bus && !vanished_in_watcher {
                st.in_flight_joins.remove(&lease_id);
                st.leases.insert(lease_id.clone(), lease);
                None
            } else {
                Some(lease)
            }
        };
        if let Some(mut lease) = orphan_lease {
            eprintln!(
                "[hyperclix-p2pd] caller {sender} vanished during Join; cleaning up {}",
                lease.vif
            );
            lease.teardown(Some(&nl)).await;
            {
                let mut st = self.state.lock().await;
                st.in_flight_joins.remove(&lease_id);
                st.last_activity = Instant::now();
            }
            in_flight.disarm();
            self.activity.notify_waiters();
            return Err(fdo::Error::Failed(
                "caller disconnected; cleaned up temporary P2P interface".into(),
            ));
        }
        in_flight.disarm();
        self.activity.notify_waiters();
        Ok((lease_id, vif, ip_str))
    }

    async fn leave(&self, #[zbus(header)] header: Header<'_>, lease_id: &str) -> fdo::Result<()> {
        let sender = header
            .sender()
            .map(|s| s.to_string())
            .ok_or_else(|| fdo::Error::AccessDenied("missing D-Bus sender".into()))?;
        let (lease, nl) = {
            let mut st = self.state.lock().await;
            st.last_activity = Instant::now();
            match st.leases.get(lease_id) {
                Some(l) if l.owner != sender => {
                    return Err(fdo::Error::AccessDenied(
                        "only the lease owner may release this P2P interface".into(),
                    ));
                }
                Some(_) => (st.leases.remove(lease_id), st.nl.clone()),
                None => return Ok(()),
            }
        };
        if let Some(mut lease) = lease {
            lease.teardown(Some(&nl)).await;
        }
        self.activity.notify_waiters();
        Ok(())
    }
}

pub(crate) async fn run(idle_timeout_secs: u64) -> Result<()> {
    ensure_net_capabilities()?;

    let (nl_conn, nl_handle, _) =
        rtnetlink::new_connection().context("failed to open rtnetlink socket")?;
    tokio::spawn(nl_conn);

    let bus = Connection::system()
        .await
        .context("failed to connect to System D-Bus")?;
    let state = Arc::new(Mutex::new(DaemonState {
        leases: BTreeMap::new(),
        in_flight_joins: HashMap::new(),
        last_activity: Instant::now(),
        nl: nl_handle,
        bus: bus.clone(),
    }));
    let activity = Arc::new(Notify::new());
    let service = P2pService {
        state: state.clone(),
        join_lock: Arc::new(Mutex::new(())),
        activity: activity.clone(),
    };

    // Subscribe to NameOwnerChanged BEFORE exposing the service name so no caller disconnect
    // during an in-flight Join can race ahead of the watcher subscription.
    let owner_stream = match fdo::DBusProxy::new(&bus).await {
        Ok(proxy) => proxy.receive_name_owner_changed().await.ok(),
        Err(_) => None,
    };

    bus.object_server()
        .at(P2P_OBJECT_PATH, service)
        .await
        .context("failed to register D-Bus object")?;
    bus.request_name(P2P_BUS_NAME)
        .await
        .with_context(|| format!("failed to acquire System D-Bus name {P2P_BUS_NAME}"))?;

    let watcher = spawn_owner_watcher(state.clone(), activity.clone(), owner_stream);

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let idle_duration = (idle_timeout_secs > 0).then(|| Duration::from_secs(idle_timeout_secs));
    loop {
        // Register the activity waiter BEFORE locking `state` so a notification fired
        // between releasing the lock and entering `select!` can never be lost.
        let activity_notified = activity.notified();
        tokio::pin!(activity_notified);
        activity_notified.as_mut().enable();

        let sleep_dur = if let Some(limit) = idle_duration {
            let st = state.lock().await;
            if st.leases.is_empty() && st.in_flight_joins.is_empty() {
                let elapsed = st.last_activity.elapsed();
                if elapsed >= limit {
                    break;
                }
                Some(limit - elapsed)
            } else {
                None
            }
        } else {
            None
        };

        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = async {
                match &mut sigterm {
                    Some(sig) => { sig.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => break,
            _ = &mut activity_notified => {}
            _ = async {
                match sleep_dur {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }

    watcher.abort();
    let (remaining, nl) = {
        let mut st = state.lock().await;
        let leases: Vec<Lease> = std::mem::take(&mut st.leases).into_values().collect();
        (leases, st.nl.clone())
    };
    for mut lease in remaining {
        lease.teardown(Some(&nl)).await;
    }
    Ok(())
}

fn spawn_owner_watcher(
    state: Arc<Mutex<DaemonState>>,
    activity: Arc<Notify>,
    stream: Option<fdo::NameOwnerChangedStream>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Some(mut stream) = stream else {
            return;
        };
        while let Some(signal) = stream.next().await {
            let Ok(args) = signal.args() else { continue };
            if !args.new_owner.is_none() {
                continue;
            }
            let vanished = args.name.as_str();
            let (dropped, nl) = {
                let mut st = state.lock().await;
                for (owner, flag) in st.in_flight_joins.values_mut() {
                    if owner == vanished {
                        *flag = true;
                    }
                }
                let keys: Vec<String> = st
                    .leases
                    .iter()
                    .filter(|(_, l)| l.owner == vanished)
                    .map(|(k, _)| k.clone())
                    .collect();
                let mut out = Vec::new();
                for k in keys {
                    if let Some(lease) = st.leases.remove(&k) {
                        out.push(lease);
                    }
                }
                if !out.is_empty() {
                    st.last_activity = Instant::now();
                }
                (out, st.nl.clone())
            };
            for mut lease in dropped {
                eprintln!(
                    "[hyperclix-p2pd] owner {vanished} disconnected; cleaning up {}",
                    lease.vif
                );
                lease.teardown(Some(&nl)).await;
                activity.notify_waiters();
            }
        }
    })
}

async fn check_polkit(bus: &Connection, sender: &str) -> Result<()> {
    let proxy = Proxy::new(
        bus,
        "org.freedesktop.PolicyKit1",
        "/org/freedesktop/PolicyKit1/Authority",
        "org.freedesktop.PolicyKit1.Authority",
    )
    .await
    .context("failed to connect to Polkit Authority")?;
    let mut subject_details: HashMap<&str, Value<'_>> = HashMap::new();
    subject_details.insert("name", Value::from(sender));
    let subject = ("system-bus-name", subject_details);
    let details: HashMap<&str, &str> = HashMap::new();
    let flags: u32 = 1; // AllowUserInteraction
    let (is_authorized, _is_challenge, _out_details): (bool, bool, HashMap<String, String>) = proxy
        .call(
            "CheckAuthorization",
            &(subject, P2P_POLKIT_ACTION, details, flags, ""),
        )
        .await
        .context("Polkit CheckAuthorization call failed")?;
    ensure!(
        is_authorized,
        "Polkit denied action {P2P_POLKIT_ACTION} (active local desktop session required)"
    );
    Ok(())
}

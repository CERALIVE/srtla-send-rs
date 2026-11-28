use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use smallvec::SmallVec;
use srtla_core::connection::SrtlaConnection;
use srtla_core::registration::SrtlaRegistrationManager;
use srtla_core::utils::now_ms;
use tracing::{debug, info, warn};

use super::receiver::ReceiverEndpoint;
use super::sequence::SequenceTracker;
use super::uplink::{ConnIo, ConnIoMap};
use crate::bind_map::EffectiveLink;
#[cfg(not(all(test, target_os = "linux")))]
use crate::net::SystemIfaceResolver;
use crate::net::{
    BatchUdpSocket, EgressLifecycle, ReceiverResolver, RouteHealth, SocketKey, UplinkBinder,
    UplinkSpec, create_uplink_socket, resolve_remote_all, select_remote_for_source,
};

#[cfg(all(test, target_os = "linux"))]
mod reload_binding_tests;
#[cfg(all(test, target_os = "linux"))]
use reload_binding_tests::SystemIfaceResolver;

pub struct PendingConnectionChanges {
    pub new_links: Option<SmallVec<UplinkSpec, 4>>,
    pub receiver_host: String,
    pub receiver_port: u16,
}

/// Legacy shape: uplinks identified by source IP alone, no bind-map.
#[must_use]
pub fn specs_from_ips(ips: &[IpAddr], weights: &[u8]) -> SmallVec<UplinkSpec, 4> {
    ips.iter()
        .zip(
            weights
                .iter()
                .copied()
                .chain(std::iter::repeat(srtla_core::connection::LINK_WEIGHT_MIN)),
        )
        .map(|(&ip, weight)| UplinkSpec {
            weight,
            ..UplinkSpec::unmapped(ip)
        })
        .collect()
}

/// Turn a resolved bind-map decision into uplink specs, in file order.
#[must_use]
pub fn specs_from_effective_links(links: &[EffectiveLink]) -> SmallVec<UplinkSpec, 4> {
    links.iter().map(UplinkSpec::from).collect()
}

/// Apply a reloaded uplink set to the live connection pool.
///
/// The pool is rebuilt in **ips-file order**: a surviving uplink keeps its
/// existing socket and registration state (no re-handshake, no disconnect) but
/// is repositioned to match the file, and a removed uplink is torn down. The
/// telemetry `conn_id` is the link's index in this vector, so reordering the
/// file reorders `conn_id` consistently — the C sender's "reload reassigns by
/// file order" semantics.
///
/// Survival is decided by **identity**, not by socket key: a mapped link whose
/// `link_id` is unchanged survives even when its IP or interface moved — but it
/// survives as a *fresh socket*, because every piece of state the old socket
/// held is scoped to an ifindex that no longer describes it.
#[allow(clippy::too_many_arguments)]
pub async fn apply_connection_changes(
    connections: &mut SmallVec<SrtlaConnection, 4>,
    conn_io: &mut ConnIoMap,
    new_links: &[UplinkSpec],
    receiver_host: &str,
    receiver_port: u16,
    last_selected_idx: &mut Option<usize>,
    seq_tracker: &mut SequenceTracker,
    binder: &Arc<dyn UplinkBinder>,
    resolver: &dyn ReceiverResolver,
    reg: &mut SrtlaRegistrationManager,
) {
    apply_receiver_changes(
        connections,
        conn_io,
        new_links,
        ReceiverEndpoint::Legacy {
            host: receiver_host,
            port: receiver_port,
        },
        last_selected_idx,
        seq_tracker,
        binder,
        resolver,
        reg,
        new_links.iter().any(|spec| spec.iface.is_some()),
        || true,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_receiver_changes(
    connections: &mut SmallVec<SrtlaConnection, 4>,
    conn_io: &mut ConnIoMap,
    new_links: &[UplinkSpec],
    receiver: ReceiverEndpoint<'_>,
    last_selected_idx: &mut Option<usize>,
    seq_tracker: &mut SequenceTracker,
    binder: &Arc<dyn UplinkBinder>,
    resolver: &dyn ReceiverResolver,
    reg: &mut SrtlaRegistrationManager,
    mapped: bool,
    before_commit: impl FnOnce() -> bool,
) -> Option<SmallVec<u64, 4>> {
    apply_reload(
        connections,
        conn_io,
        new_links,
        receiver,
        last_selected_idx,
        seq_tracker,
        binder,
        resolver,
        reg,
        mapped,
        before_commit,
        |_, _, _, _| Ok(false),
    )
    .await
    .ok()
    .flatten()
    .map(|commit| commit.retired)
}

pub(super) struct InstalledSocket {
    pub id: u64,
    pub new_path: bool,
}

pub(super) struct CommittedReload {
    pub retired: SmallVec<u64, 4>,
    pub installed: SmallVec<InstalledSocket, 4>,
    pub handoff: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_reload(
    connections: &mut SmallVec<SrtlaConnection, 4>,
    conn_io: &mut ConnIoMap,
    new_links: &[UplinkSpec],
    receiver: ReceiverEndpoint<'_>,
    last_selected_idx: &mut Option<usize>,
    seq_tracker: &mut SequenceTracker,
    binder: &Arc<dyn UplinkBinder>,
    resolver: &dyn ReceiverResolver,
    reg: &mut SrtlaRegistrationManager,
    mapped: bool,
    before_commit: impl FnOnce() -> bool,
    admit: impl FnOnce(
        &mut [SrtlaConnection],
        &ConnIoMap,
        &mut SrtlaRegistrationManager,
        bool,
    ) -> Result<bool>,
) -> Result<Option<CommittedReload>> {
    let transactional = mapped || matches!(receiver, ReceiverEndpoint::Pair(_));
    // Taken before stale links are removed, so a reload that replaces every
    // uplink still dials the receiver instance the bond is registered with.
    let pinned = match receiver {
        ReceiverEndpoint::Legacy { .. } => pinned_remotes(connections, conn_io),
        ReceiverEndpoint::Pair(_) => SmallVec::new(),
    };

    // Dedup on the SOCKET KEY, not on the IP: that is what tells two twin
    // modems sharing 192.168.8.100 apart. Without a bind-map the key has no
    // interface and degenerates to the IP, which is the legacy behavior.
    let mut seen = HashSet::<SocketKey>::new();
    let desired: SmallVec<UplinkSpec, 4> = new_links
        .iter()
        .filter(|spec| match receiver {
            ReceiverEndpoint::Legacy { .. } => true,
            ReceiverEndpoint::Pair(pair) => pair.accepts_source(spec.ip),
        })
        .filter(|spec| seen.insert(spec.socket_key()))
        .cloned()
        .collect();
    if transactional && desired.is_empty() {
        return Ok(None);
    }
    let installed_keys: SmallVec<SocketKey, 4> = conn_io
        .values()
        .filter(|_| matches!(receiver, ReceiverEndpoint::Pair(_)))
        .map(|io| io.spec.socket_key())
        .collect();

    let previous_order: SmallVec<u64, 4> = connections.iter().map(|c| c.conn_id).collect();
    let binding_matches = |io: &ConnIo| match receiver {
        ReceiverEndpoint::Pair(_) => io.egress.pair_binding_is_current(&SystemIfaceResolver),
        ReceiverEndpoint::Legacy { .. } => io.egress.binding_is_current(&SystemIfaceResolver),
    };
    // Two passes: claim every survivor first, so a link whose socket key moved
    // cannot be outbid by a later row that happens to want its old key.
    let mut claimed_ids = HashSet::new();
    let claimed: SmallVec<Option<u64>, 4> = desired
        .iter()
        .map(|spec| {
            let key = spec.socket_key();
            let matched = |conn: &&SrtlaConnection, mapped_fallback: bool| {
                if claimed_ids.contains(&conn.conn_id) {
                    return false;
                }
                let Some(io) = conn_io.get(&conn.conn_id) else {
                    return !transactional
                        && spec.link_id.is_none()
                        && UplinkSpec::unmapped(conn.local_ip).socket_key() == key;
                };
                io.spec.socket_key() == key
                    && (io.spec.link_id == spec.link_id
                        || (mapped_fallback && spec.link_id.is_none()))
                    && (!transactional || binding_matches(io))
            };
            let id = connections
                .iter()
                .find(|c| matched(c, false))
                .or_else(|| connections.iter().find(|c| matched(c, true)))
                .map(|c| c.conn_id)?;
            claimed_ids.insert(id);
            Some(id)
        })
        .collect();
    let attempted_new = claimed.iter().filter(|c| c.is_none()).count();

    let mut staged_io = ConnIoMap::new();
    let mut fresh = create_missing(
        &desired,
        &claimed,
        &pinned,
        resolver,
        receiver,
        binder,
        &mut staged_io,
    )
    .await;
    let added = fresh.len();
    if transactional && added != attempted_new {
        warn!(
            "reload rejected: only {added} of {attempted_new} required sockets bound; keeping \
             current connections"
        );
        return Ok(None);
    }
    if !before_commit() {
        return Ok(None);
    }
    if transactional {
        // Staging may have outlived either binding. Observe both sides after
        // the order fence, without polling/mutating the existing lifecycle.
        for (spec, survivor) in desired.iter().zip(&claimed) {
            let planned = match survivor {
                Some(id) => conn_io.get(id),
                None => fresh
                    .get(&spec.socket_key())
                    .and_then(|conn| staged_io.get(&conn.conn_id)),
            };
            if !planned.is_some_and(binding_matches) {
                warn!(
                    "reload rejected: missing or stale binding for {}; keeping current connections",
                    spec.origin()
                );
                return Ok(None);
            }
        }
    }
    let has_new_path = fresh.keys().any(|key| !installed_keys.contains(key));
    let handoff = admit(connections, conn_io, reg, has_new_path)?;

    // Drop the leaving links' sequence entries and I/O halves so a stale NAK
    // cannot be misattributed to whichever uplink later reuses that index.
    let retired: SmallVec<u64, 4> = previous_order
        .iter()
        .copied()
        .filter(|id| !claimed_ids.contains(id))
        .collect();
    let moved: HashMap<_, _> = retired
        .iter()
        .filter_map(|id| Some((conn_io.get(id)?.spec.link_id.clone()?, *id)))
        .collect();
    reg.forget_connections(&retired, now_ms());
    for id in &retired {
        seq_tracker.remove_connection(*id);
        conn_io.remove(id);
    }
    let removed = retired.len();
    let mut previous: HashMap<_, _> = std::mem::take(connections)
        .into_iter()
        .map(|conn| (conn.conn_id, conn))
        .collect();

    let mut installed = SmallVec::new();
    for (spec, existing) in desired.iter().zip(claimed) {
        match existing.and_then(|id| previous.remove(&id)) {
            Some(mut conn) => {
                if conn.link_weight != spec.weight {
                    info!(
                        "uplink {} weight {} -> {}",
                        conn.label, conn.link_weight, spec.weight
                    );
                    conn.link_weight = spec.weight;
                }
                if let Some(io) = conn_io.get_mut(&conn.conn_id) {
                    io.spec = spec.clone();
                }
                connections.push(conn);
            }
            None => {
                if let Some(mut conn) = fresh.remove(&spec.socket_key())
                    && let Some(io) = staged_io.remove(&conn.conn_id)
                {
                    if let Some(old) = spec.link_id.as_ref().and_then(|id| moved.get(id))
                        && let Some(previous) = previous.remove(old)
                    {
                        conn.inherit_link_identity(&previous, now_ms());
                    }
                    let index = connections.len();
                    if matches!(receiver, ReceiverEndpoint::Pair(_)) {
                        installed.push(InstalledSocket {
                            id: conn.conn_id,
                            new_path: !installed_keys.contains(&spec.socket_key()),
                        });
                    }
                    conn_io.insert(conn.conn_id, io);
                    connections.push(conn);
                    log_installed_uplink(&connections[index]);
                }
            }
        }
    }

    if removed > 0 {
        info!("removed {removed} stale connections");
    }
    if added > 0 {
        info!("added {added} new connections");
    } else if attempted_new > 0 {
        warn!("failed to add any new connections (attempted {attempted_new})");
    }

    // A reorder invalidates the cached selection index, not just a removal.
    let new_order: SmallVec<u64, 4> = connections.iter().map(|c| c.conn_id).collect();
    if previous_order != new_order || !retired.is_empty() {
        *last_selected_idx = None;
    }
    Ok(Some(CommittedReload {
        retired,
        installed,
        handoff,
    }))
}

/// Dial every desired link that no survivor covers, at the receiver addresses
/// [`reload_answers`] picks for them.
#[allow(clippy::too_many_arguments)]
async fn create_missing(
    desired: &[UplinkSpec],
    claimed: &[Option<u64>],
    pinned: &[SocketAddr],
    resolver: &dyn ReceiverResolver,
    receiver: ReceiverEndpoint<'_>,
    binder: &Arc<dyn UplinkBinder>,
    conn_io: &mut ConnIoMap,
) -> HashMap<SocketKey, SrtlaConnection> {
    let missing: SmallVec<UplinkSpec, 4> = desired
        .iter()
        .zip(claimed)
        .filter(|(_, existing)| existing.is_none())
        .map(|(spec, _)| spec.clone())
        .collect();
    if missing.is_empty() {
        return HashMap::new();
    }
    let answers = match receiver {
        ReceiverEndpoint::Legacy { host, port } => {
            let added: SmallVec<IpAddr, 4> = missing.iter().map(|spec| spec.ip).collect();
            reload_answers(pinned, &added, resolver, host, port).await
        }
        ReceiverEndpoint::Pair(_) => SmallVec::new(),
    };
    let created = dial_links(&missing, &answers, receiver, binder, conn_io).await;
    created
        .into_iter()
        .map(|conn| {
            let key = conn_io
                .get(&conn.conn_id)
                .map_or_else(|| UplinkSpec::unmapped(conn.local_ip), |io| io.spec.clone())
                .socket_key();
            (key, conn)
        })
        .collect()
}

/// Receiver addresses for the uplinks a reload adds.
///
/// An added uplink joins the bond at the address the bond already uses in its
/// family, because registration ties the bond to one receiver instance. Only a
/// family the bond has no address in costs a lookup, at most one per reload.
/// A fresh answer contributes only addresses in such families. If the lookup
/// fails, those uplinks are not dialed.
async fn reload_answers(
    pinned: &[SocketAddr],
    added: &[IpAddr],
    resolver: &dyn ReceiverResolver,
    receiver_host: &str,
    receiver_port: u16,
) -> SmallVec<SocketAddr, 4> {
    let mut answers: SmallVec<SocketAddr, 4> = pinned.iter().copied().collect();
    if added
        .iter()
        .all(|ip| select_remote_for_source(pinned, *ip).is_ok())
    {
        return answers;
    }
    if let Some(fresh) = resolver
        .resolve(receiver_host.to_string(), receiver_port)
        .await
    {
        answers.extend(
            fresh
                .into_iter()
                .filter(|addr| select_remote_for_source(pinned, addr.ip()).is_err()),
        );
    }
    answers
}

pub async fn create_connections_from_ips(
    ips: &[IpAddr],
    weights: &[u8],
    answers: &[SocketAddr],
    receiver_host: &str,
    receiver_port: u16,
    binder: &Arc<dyn UplinkBinder>,
    conn_io: &mut ConnIoMap,
) -> SmallVec<SrtlaConnection, 4> {
    create_connections_from_links(
        &specs_from_ips(ips, weights),
        answers,
        receiver_host,
        receiver_port,
        binder,
        conn_io,
    )
    .await
}

/// Dial every link in `links`, each at the first of `answers` in its own
/// address family. A link whose family the answers lack is not dialed.
pub async fn create_connections_from_links(
    links: &[UplinkSpec],
    answers: &[SocketAddr],
    receiver_host: &str,
    receiver_port: u16,
    binder: &Arc<dyn UplinkBinder>,
    conn_io: &mut ConnIoMap,
) -> SmallVec<SrtlaConnection, 4> {
    let connections = dial_links(
        links,
        answers,
        ReceiverEndpoint::Legacy {
            host: receiver_host,
            port: receiver_port,
        },
        binder,
        conn_io,
    )
    .await;
    connections.iter().for_each(log_installed_uplink);
    connections
}

pub(super) fn log_installed_uplink(conn: &SrtlaConnection) {
    info!("added uplink {} (weight {})", conn.label, conn.link_weight);
}

/// Dial into the supplied I/O map; only its owner can announce installation.
pub(super) async fn dial_links(
    links: &[UplinkSpec],
    legacy_answers: &[SocketAddr],
    receiver: ReceiverEndpoint<'_>,
    binder: &Arc<dyn UplinkBinder>,
    conn_io: &mut ConnIoMap,
) -> SmallVec<SrtlaConnection, 4> {
    let (receiver_host, receiver_port) = receiver.host_port();
    let mut connections = SmallVec::new();
    for spec in links {
        debug!("dialing uplink {}", spec.origin());
        let remote = match receiver {
            ReceiverEndpoint::Legacy { .. } => select_remote_for_source(legacy_answers, spec.ip),
            ReceiverEndpoint::Pair(pair) => pair.destination(spec.ip).map_err(Into::into),
        };
        let dialed = match remote {
            Ok(remote) => {
                let pair_host;
                let host = match receiver {
                    ReceiverEndpoint::Legacy { .. } => receiver_host,
                    ReceiverEndpoint::Pair(_) => {
                        pair_host = match remote {
                            SocketAddr::V4(addr) => addr.ip().to_string(),
                            SocketAddr::V6(addr) => format!("[{}]", addr.ip()),
                        };
                        &pair_host
                    }
                };
                connect_uplink(spec, remote, host, receiver_port, binder).await
            }
            Err(e) => Err(e),
        };
        match dialed {
            Ok((mut conn, io)) => {
                conn.set_link_weight(spec.weight);
                conn_io.insert(conn.conn_id, io);
                connections.push(conn);
            }
            Err(e) => warn!(
                "failed to add uplink {} -> {}:{}: {}",
                spec.origin(),
                receiver_host,
                receiver_port,
                e
            ),
        }
    }
    connections
}

/// Open a UDP socket for `spec`, steered onto its egress, and pair it with a
/// fresh socket-free [`SrtlaConnection`]. The connection and its [`ConnIo`]
/// share a `conn_id` so the shell can key the I/O map by it.
async fn connect_uplink(
    spec: &UplinkSpec,
    remote: SocketAddr,
    receiver_host: &str,
    receiver_port: u16,
    binder: &Arc<dyn UplinkBinder>,
) -> Result<(SrtlaConnection, ConnIo)> {
    use rand::RngCore;

    let mut egress = EgressLifecycle::for_spec(spec.iface.as_ref());
    resolve_new_binding(&mut egress)?;
    let link_binder = link_binder_for(spec, binder);
    let socket = bind_uplink(spec, remote, &*link_binder, &mut egress)?;

    let conn_id = rand::rng().next_u64();
    let label = spec.label(receiver_host, receiver_port);
    let conn = SrtlaConnection::new_registering(conn_id, label, spec.ip, now_ms());
    let route_health = observe_route_for(spec);
    let io = ConnIo {
        socket,
        binder: link_binder,
        remote,
        spec: spec.clone(),
        egress,
        route_health,
    };
    Ok((conn, io))
}

fn resolve_new_binding(egress: &mut EgressLifecycle) -> Result<()> {
    egress
        .resolve_for_bind(&SystemIfaceResolver)
        .map_err(|fault| anyhow::anyhow!("egress unavailable ({})", fault.as_str()))?;
    Ok(())
}

fn bind_uplink(
    spec: &UplinkSpec,
    remote: SocketAddr,
    binder: &dyn UplinkBinder,
    egress: &mut EgressLifecycle,
) -> Result<Arc<BatchUdpSocket>> {
    let sock = create_uplink_socket(spec.ip)?;
    binder.bind(&sock, spec.ip)?;
    sock.set_nonblocking(true)?;
    #[cfg(target_os = "linux")]
    let device_bound = spec
        .iface
        .as_ref()
        .filter(|_| spec.link_id.is_some())
        .map(|iface| {
            sock.device().ok().flatten().as_deref() == Some(iface.as_str().as_bytes())
                && sock
                    .local_addr()
                    .ok()
                    .and_then(|addr| addr.as_socket())
                    .is_some_and(|addr| addr.ip() == spec.ip.to_canonical() && addr.port() != 0)
        });
    let socket = Arc::new(BatchUdpSocket::new(sock, remote)?);
    #[cfg(target_os = "linux")]
    if let Some(known) = device_bound {
        egress.install_device_observation(known, &SystemIfaceResolver);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = egress;
    Ok(socket)
}

/// The binder this link's socket is created with.
///
/// A mapped link gets `SO_BINDTODEVICE` + `bind(ip, 0)`; an unmapped one keeps
/// the process-wide binder verbatim, which is what makes a run without
/// `--bind-map` byte-identical to the legacy one.
fn link_binder_for(spec: &UplinkSpec, default: &Arc<dyn UplinkBinder>) -> Arc<dyn UplinkBinder> {
    match spec.iface.as_ref() {
        None => default.clone(),
        #[cfg(target_os = "linux")]
        Some(iface) => Arc::new(crate::net::DeviceBinder::new(iface.as_str())),
        #[cfg(not(target_os = "linux"))]
        Some(_) => default.clone(),
    }
}

/// Read the route invariant for a mapped link. An unmapped link has no
/// interface to observe, so it stays `Unknown` rather than claiming anything.
fn observe_route_for(spec: &UplinkSpec) -> RouteHealth {
    spec.iface.as_ref().map_or(RouteHealth::Unknown, |iface| {
        crate::net::observe_default_route_for_source(iface.as_str(), spec.ip)
    })
}

/// Put a link into recovery and drop the sequence ownership it can no longer
/// answer for.
///
/// [`SrtlaConnection::mark_for_recovery`] is a pure method: it clears the link's
/// own `packet_log`, but it cannot reach the shell's [`SequenceTracker`], which
/// still maps every sequence this link queued to its `conn_id`. A NAK arriving
/// after the reset would then be attributed to — and shrink the window of — a
/// link that has been wiped and cannot be responsible for that loss. The two
/// halves belong together, so every recovery site calls this instead of
/// `mark_for_recovery` directly.
pub fn recover_connection(conn: &mut SrtlaConnection, seq_tracker: &mut SequenceTracker) {
    conn.mark_for_recovery();
    seq_tracker.remove_connection(conn.conn_id);
}

/// Re-open this uplink's socket in place (same egress binding and remote) and
/// reset the connection's protocol state. The pure state reset lives on
/// [`SrtlaConnection::reset_for_reconnect`]; only the socket work is here. The
/// caller must respawn the reader from the new `io.socket`.
pub async fn reconnect_uplink(
    conn: &mut SrtlaConnection,
    io: &mut ConnIo,
    legacy_host: Option<&str>,
    seq_tracker: &mut SequenceTracker,
    now: u64,
) -> Result<()> {
    rebuild_uplink_socket(conn, io, seq_tracker, now)?;
    if let Some(host) = legacy_host {
        spawn_receiver_dns_drift_check(host, io.remote, now);
    }
    Ok(())
}

/// Re-open this uplink's socket against whatever `io.remote` currently holds and
/// reset the connection's protocol state.
///
/// Shared by the per-uplink reconnect above and the whole-bond re-home in
/// [`super::rehome`], which repoints `io.remote` for *every* uplink first and
/// then rebuilds each socket through here. Re-home does not want the drift check
/// bolted onto `reconnect_uplink`: it has just re-resolved the hostname itself,
/// so re-asking would be a wasted lookup that could only warn about the address
/// it deliberately moved to.
pub(super) fn rebuild_uplink_socket(
    conn: &mut SrtlaConnection,
    io: &mut ConnIo,
    seq_tracker: &mut SequenceTracker,
    now: u64,
) -> Result<()> {
    // Do not install the provisional ifindex or a new proof on the old socket.
    io.egress.revoke_proof();
    let mut egress = EgressLifecycle::for_spec(io.spec.iface.as_ref());
    if let Err(error) = resolve_new_binding(&mut egress) {
        io.egress.mark_removed();
        return Err(error);
    }
    let socket = bind_uplink(&io.spec, io.remote, &*io.binder, &mut egress)?;
    io.egress = egress;
    io.socket = socket;
    io.route_health = observe_route_for(&io.spec);

    conn.reset_for_reconnect(now);
    // A reconnected link comes back with an empty packet log, so the tracker
    // must stop pointing already-queued sequences at it — same stale-ownership
    // problem `recover_connection` exists for, and a full socket reconnection is
    // the harder reset of the two.
    seq_tracker.remove_connection(conn.conn_id);
    Ok(())
}

/// At most one DNS-drift warning per minute across the whole process. Every
/// bonded uplink reconnects on its own schedule, so a receiver that really has
/// moved would otherwise print one line per link per retry.
const DNS_DRIFT_WARN_INTERVAL_MS: u64 = 60_000;
static LAST_DNS_DRIFT_WARN_MS: AtomicU64 = AtomicU64::new(0);

/// Claim the next drift-warning slot, or report that one was used recently.
///
/// `0` means "never warned", so the first drift always speaks up. The claim is
/// a compare-exchange: two uplinks reconnecting in the same millisecond produce
/// one warning, not two.
fn claim_dns_drift_warning(now: u64) -> bool {
    loop {
        let last = LAST_DNS_DRIFT_WARN_MS.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < DNS_DRIFT_WARN_INTERVAL_MS {
            return false;
        }
        // `now.max(1)` keeps 0 reserved for "never warned" on a clock that
        // could legitimately read 0.
        match LAST_DNS_DRIFT_WARN_MS.compare_exchange_weak(
            last,
            now.max(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(_) => continue,
        }
    }
}

/// Has the receiver's hostname stopped answering with the address this uplink is
/// pinned to? An empty answer is not drift — it is a lookup that told us nothing.
fn dns_drift_detected(cached: SocketAddr, fresh: &[SocketAddr]) -> bool {
    !fresh.is_empty() && !fresh.contains(&cached)
}

/// Every receiver address the bond's uplinks currently send to, deduplicated,
/// in connection order.
pub(super) fn pinned_remotes(
    connections: &[SrtlaConnection],
    conn_io: &ConnIoMap,
) -> SmallVec<SocketAddr, 4> {
    let mut pinned = SmallVec::new();
    for conn in connections {
        if let Some(io) = conn_io.get(&conn.conn_id)
            && !pinned.contains(&io.remote)
        {
            pinned.push(io.remote);
        }
    }
    pinned
}

/// Bond-wide form of [`dns_drift_detected`], used by the re-home trigger.
///
/// True only when the hostname answered with something and *none* of the
/// addresses the bond is currently pinned to appear in that answer. Requiring
/// every uplink to have been dropped from DNS (rather than any one of them) is
/// the conservative reading: a GeoDNS or round-robin zone that still lists one
/// of our addresses has not moved the receiver, it has merely reordered its
/// answer, and re-homing on that would thrash the bond for nothing.
pub(super) fn receiver_moved(current: &[SocketAddr], fresh: &[SocketAddr]) -> bool {
    !current.is_empty() && current.iter().all(|c| dns_drift_detected(*c, fresh))
}

/// Detect-only check that the receiver's hostname still resolves to the address
/// this uplink is pinned to.
///
/// This **never** swaps `io.remote`, not even when the re-resolution succeeds
/// and hands back a perfectly good new address. SRTLA registration binds the
/// whole bond to a receiver-generated connection ID (REG1/REG2/REG3): the ID
/// only means anything to the receiver instance that minted it. Repointing a
/// single uplink at a fresh DNS answer would split the bond across two receiver
/// identities — the new instance would not know our group, so that link would
/// end up worse off than it is talking to a stale address, while the rest of the
/// bond stayed where it was.
///
/// Migrating the *whole* bond together does exist — see [`super::rehome`] — but
/// it is deliberately not reachable from here. This check fires on a single
/// uplink's reconnect, which happens constantly on a healthy bond as individual
/// modems flap; tearing down a working stream because one link reconnected while
/// GeoDNS happened to answer differently would be far worse than the stale
/// address. Re-home only runs once the bond is *entirely* dead, where there is
/// nothing left to protect. On a healthy bond the operator still just gets this
/// warning and decides.
///
/// Runs detached so a slow or hanging resolver cannot delay the reconnect it was
/// triggered by — the reconnect is on the housekeeping tick of the main event
/// loop, and this is diagnostics.
fn spawn_receiver_dns_drift_check(receiver_host: &str, cached: SocketAddr, now: u64) {
    let host = receiver_host.to_string();
    tokio::spawn(async move {
        // A failed lookup is not a reconnect failure: DNS is often the first
        // thing to break when an uplink flaps, and the cached address is still
        // the best guess we have. Log at debug and stay put.
        match resolve_remote_all(&host, cached.port()).await {
            Ok(fresh) => {
                if dns_drift_detected(cached, &fresh) && claim_dns_drift_warning(now) {
                    let answers: SmallVec<String, 4> =
                        fresh.iter().map(|a| a.to_string()).collect();
                    warn!(
                        "receiver DNS drift: {host} no longer resolves to {cached} (now {}); \
                         keeping the current address because the bond is registered against this \
                         receiver instance",
                        answers.join(", ")
                    );
                }
            }
            Err(e) => debug!("could not re-resolve {host} on reconnect ({e}); keeping {cached}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn addr(last: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, last)), 5000)
    }

    #[test]
    fn dns_drift_needs_a_fresh_answer_that_excludes_the_cached_address() {
        // The receiver still answers with the address we are pinned to.
        assert!(!dns_drift_detected(addr(1), &[addr(1)]));
        // Multi-A record: ours is still one of them.
        assert!(!dns_drift_detected(addr(1), &[addr(2), addr(1)]));
        // Our address is gone from the answer — that is drift.
        assert!(dns_drift_detected(addr(1), &[addr(2)]));
        // An empty answer told us nothing; it must not be read as drift.
        assert!(!dns_drift_detected(addr(1), &[]));
    }

    #[tokio::test]
    async fn pinned_remotes_dedups_in_connection_order() {
        let connections = crate::test_helpers::create_test_connections(3).await;
        let mut conn_io = crate::test_helpers::create_test_conn_io_map(&connections);
        for (conn, remote) in connections.iter().zip([addr(2), addr(1), addr(2)]) {
            conn_io.get_mut(&conn.conn_id).unwrap().remote = remote;
        }

        assert_eq!(
            pinned_remotes(&connections, &conn_io).as_slice(),
            &[addr(2), addr(1)]
        );
    }

    #[test]
    fn dns_drift_warning_is_rate_limited_across_the_process() {
        // The static is process-wide, so drive it from a base far past any
        // stamp another test could have left, and never reset it.
        let base = LAST_DNS_DRIFT_WARN_MS
            .load(Ordering::Relaxed)
            .saturating_add(DNS_DRIFT_WARN_INTERVAL_MS * 10);

        assert!(claim_dns_drift_warning(base), "first drift must warn");
        assert!(
            !claim_dns_drift_warning(base + DNS_DRIFT_WARN_INTERVAL_MS - 1),
            "a second uplink reconnecting inside the window must stay quiet"
        );
        assert!(
            claim_dns_drift_warning(base + DNS_DRIFT_WARN_INTERVAL_MS),
            "the warning is due again once the window has passed"
        );
    }

    #[test]
    fn remote_selection_follows_the_source_family_in_answer_order() {
        let v4a = addr(1);
        let v4b = addr(2);
        let v6: SocketAddr = "[2001:db8::1]:5000".parse().unwrap();
        let answers = [v6, v4a, v4b];

        assert_eq!(
            crate::net::select_remote_for_source(&answers, v4a.ip()).unwrap(),
            v4a
        );
        assert_eq!(
            crate::net::select_remote_for_source(&answers, v6.ip()).unwrap(),
            v6
        );
        assert!(crate::net::select_remote_for_source(&[v4a], v6.ip()).is_err());
        assert!(crate::net::select_remote_for_source(&[v6], v4a.ip()).is_err());
        assert!(crate::net::select_remote_for_source(&[], v4a.ip()).is_err());
    }

    const RELOAD_HOST: &str = "rec.example.com";
    const RELOAD_PORT: u16 = 5000;

    fn bond_remote() -> SocketAddr {
        "127.0.0.1:7001".parse().unwrap()
    }

    /// Two IPv4 links pinned to [`bond_remote`], labelled so a reload against
    /// [`RELOAD_HOST`] keeps them.
    async fn pinned_bond() -> (SmallVec<SrtlaConnection, 4>, ConnIoMap) {
        let mut connections = crate::test_helpers::create_test_connections(2).await;
        let mut conn_io = crate::test_helpers::create_test_conn_io_map(&connections);
        for conn in connections.iter_mut() {
            conn.label = format!("{RELOAD_HOST}:{RELOAD_PORT} via {}", conn.local_ip);
            conn_io.get_mut(&conn.conn_id).unwrap().remote = bond_remote();
        }
        (connections, conn_io)
    }

    async fn reload(
        connections: &mut SmallVec<SrtlaConnection, 4>,
        conn_io: &mut ConnIoMap,
        new_ips: &[IpAddr],
        resolver: &dyn ReceiverResolver,
    ) {
        use crate::net::SourceIpBinder;

        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        apply_connection_changes(
            connections,
            conn_io,
            &specs_from_ips(new_ips, &[]),
            RELOAD_HOST,
            RELOAD_PORT,
            &mut None,
            &mut SequenceTracker::new(),
            &binder,
            resolver,
            &mut SrtlaRegistrationManager::new(),
        )
        .await;
    }

    fn remote_via(
        connections: &[SrtlaConnection],
        conn_io: &ConnIoMap,
        ip: IpAddr,
    ) -> Option<SocketAddr> {
        connections
            .iter()
            .find(|c| c.local_ip == ip)
            .map(|c| conn_io[&c.conn_id].remote)
    }

    #[tokio::test]
    async fn reload_pin_dials_an_added_uplink_at_the_pinned_address() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let added: IpAddr = "127.0.0.1".parse().unwrap();
        let new_ips = [connections[0].local_ip, connections[1].local_ip, added];
        let resolver =
            crate::net::StubResolver::new(vec![Some(vec!["127.0.0.1:9999".parse().unwrap()])]);

        reload(&mut connections, &mut conn_io, &new_ips, &*resolver).await;

        assert_eq!(connections.len(), 3);
        assert_eq!(
            remote_via(&connections, &conn_io, added),
            Some(bond_remote())
        );
        assert_eq!(resolver.calls(), 0, "a family the bond has needs no lookup");
    }

    #[tokio::test]
    async fn reload_pin_replacing_every_ip_stays_on_the_bond_receiver() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let added: IpAddr = "127.0.0.1".parse().unwrap();
        let resolver =
            crate::net::StubResolver::new(vec![Some(vec!["127.0.0.1:9999".parse().unwrap()])]);

        reload(&mut connections, &mut conn_io, &[added], &*resolver).await;

        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].local_ip, added);
        assert_eq!(conn_io[&connections[0].conn_id].remote, bond_remote());
        assert_eq!(resolver.calls(), 0);
    }

    #[tokio::test]
    async fn reload_pin_looks_up_a_family_new_to_the_bond_once() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let kept = [connections[0].local_ip, connections[1].local_ip];
        let added: IpAddr = "::1".parse().unwrap();
        let resolver = crate::net::StubResolver::new(vec![Some(vec![
            "127.0.0.1:9999".parse().unwrap(),
            "[::1]:9999".parse().unwrap(),
        ])]);

        reload(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], added],
            &*resolver,
        )
        .await;

        assert_eq!(connections.len(), 3);
        assert_eq!(
            remote_via(&connections, &conn_io, added),
            Some("[::1]:9999".parse().unwrap())
        );
        for ip in kept {
            assert_eq!(
                remote_via(&connections, &conn_io, ip),
                Some(bond_remote()),
                "the fresh IPv4 answer must not move the bond"
            );
        }
        assert_eq!(resolver.calls(), 1);
    }

    #[tokio::test]
    async fn reload_pin_skips_a_new_family_when_the_lookup_fails() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let kept_ids: Vec<u64> = connections.iter().map(|c| c.conn_id).collect();
        let kept = [connections[0].local_ip, connections[1].local_ip];
        let added: IpAddr = "::1".parse().unwrap();
        let resolver = crate::net::StubResolver::new(vec![None]);

        reload(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], added],
            &*resolver,
        )
        .await;

        assert_eq!(
            connections.iter().map(|c| c.conn_id).collect::<Vec<_>>(),
            kept_ids
        );
        assert_eq!(remote_via(&connections, &conn_io, added), None);
        for ip in kept {
            assert_eq!(remote_via(&connections, &conn_io, ip), Some(bond_remote()));
        }
        assert_eq!(resolver.calls(), 1);
    }

    #[tokio::test]
    async fn startup_dials_only_sources_the_receiver_has_a_family_for() {
        use crate::net::SourceIpBinder;

        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let sources: [IpAddr; 2] = ["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()];
        for receiver in ["127.0.0.1", "::1"] {
            let mut io = ConnIoMap::new();
            let answers = [SocketAddr::new(receiver.parse().unwrap(), 9000)];
            let connections = create_connections_from_ips(
                &sources,
                &[],
                &answers,
                receiver,
                9000,
                &binder,
                &mut io,
            )
            .await;
            assert_eq!(connections.len(), 1);
            assert_eq!(connections[0].local_ip, receiver.parse::<IpAddr>().unwrap());
            let remote = io[&connections[0].conn_id].remote;
            assert_eq!(remote.ip(), receiver.parse::<IpAddr>().unwrap());
        }
    }

    /// An IPv4-mapped IPv6 source (`::ffff:a.b.c.d`) is an IPv4 address in
    /// IPv6 notation. It gets an IPv4 socket and dials the receiver's IPv4
    /// answer, so a receiver with only an A record still takes it, and a
    /// reconnect rebuilds it the same way.
    #[tokio::test]
    async fn a_mapped_ipv4_source_dials_the_ipv4_answer() {
        use crate::net::SourceIpBinder;

        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let v4: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let v6: SocketAddr = "[::1]:9000".parse().unwrap();
        assert_eq!(
            crate::net::select_remote_for_source(&[v6, v4], mapped).unwrap(),
            v4
        );

        let mut io = ConnIoMap::new();
        let connections =
            create_connections_from_ips(&[mapped], &[], &[v4], "127.0.0.1", 9000, &binder, &mut io)
                .await;
        assert_eq!(connections.len(), 1, "the mapped source must be dialed");
        let mut conn = connections.into_iter().next().unwrap();
        let entry = io.get_mut(&conn.conn_id).unwrap();
        assert_eq!(entry.remote, v4);

        rebuild_uplink_socket(&mut conn, entry, &mut SequenceTracker::new(), 100).unwrap();
        assert_eq!(entry.remote, v4);
    }

    /// The written form stays the link's identity, while the socket is bound to
    /// the plain IPv4 address and its datagrams really reach an IPv4-only
    /// receiver.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_mapped_ipv4_source_binds_ipv4_and_reaches_an_ipv4_receiver() {
        use crate::net::SourceIpBinder;

        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = receiver.local_addr().unwrap();
        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let mut io = ConnIoMap::new();
        let connections = create_connections_from_ips(
            &[mapped],
            &[],
            &[at],
            "127.0.0.1",
            at.port(),
            &binder,
            &mut io,
        )
        .await;
        assert_eq!(connections.len(), 1);
        assert_eq!(
            connections[0].local_ip, mapped,
            "the written form is the identity"
        );
        assert!(
            connections[0].label.contains("::ffff:127.0.0.1"),
            "{}",
            connections[0].label
        );
        let entry = &io[&connections[0].conn_id];
        let local = entry.socket.get_ref().local_addr().unwrap();
        assert!(local.is_ipv4(), "bound as {local}");
        entry.socket.send(b"hello").await.unwrap();
        let mut buf = [0u8; 16];
        let (n, from) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            receiver.recv_from(&mut buf),
        )
        .await
        .expect("the IPv4 receiver got nothing")
        .unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(from.ip(), "127.0.0.1".parse::<IpAddr>().unwrap());
    }

    /// The device binder binds the same plain IPv4 address as the source binder.
    /// Needs `SO_BINDTODEVICE`, which unprivileged processes may use on current
    /// kernels; where it is refused the test says so and checks nothing else.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_device_binder_binds_a_mapped_ipv4_source_as_ipv4() {
        use crate::net::{DeviceBinder, create_uplink_socket};

        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let sock = create_uplink_socket(mapped).unwrap();
        let binder = DeviceBinder::new("lo".to_string());
        match binder.bind(&sock, mapped) {
            Ok(()) => {
                let local = sock.local_addr().unwrap().as_socket().unwrap();
                assert_eq!(local.ip(), "127.0.0.1".parse::<IpAddr>().unwrap());
            }
            Err(e) if format!("{e:#}").contains("bind socket to device") => {
                eprintln!("SO_BINDTODEVICE refused here, device binder not exercised: {e:#}");
            }
            Err(e) => panic!("binding a mapped source failed: {e:#}"),
        }
    }

    /// A reload that adds a mapped source to an IPv4 bond pins it to the bond's
    /// IPv4 address without a lookup: the bond already has an address in that
    /// family. Choosing the IPv4 answer from an AAAA-first list is a separate
    /// check, in `a_mapped_ipv4_source_dials_the_ipv4_answer`.
    #[tokio::test]
    async fn reload_pin_dials_a_mapped_ipv4_source_at_the_bond_address() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let added: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let new_ips = [connections[0].local_ip, connections[1].local_ip, added];
        let resolver = crate::net::StubResolver::new(vec![]);

        reload(&mut connections, &mut conn_io, &new_ips, &*resolver).await;

        assert_eq!(connections.len(), 3);
        assert_eq!(
            remote_via(&connections, &conn_io, added),
            Some(bond_remote())
        );
        assert_eq!(resolver.calls(), 0, "the bond has an IPv4 address already");
    }

    /// A reload that adds a mapped source to an IPv6-only bond looks up the
    /// family new to the bond once, and takes the A record even when the answer
    /// lists the AAAA record first.
    #[tokio::test]
    async fn reload_looks_up_ipv4_for_a_mapped_source_new_to_an_ipv6_bond() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        connections.truncate(1);
        let v6_remote: SocketAddr = "[::1]:7001".parse().unwrap();
        connections[0].local_ip = "::1".parse().unwrap();
        connections[0].label = format!("{RELOAD_HOST}:{RELOAD_PORT} via ::1");
        let id = connections[0].conn_id;
        conn_io.retain(|k, _| *k == id);
        conn_io.get_mut(&id).unwrap().remote = v6_remote;
        let added: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let resolver = crate::net::StubResolver::new(vec![Some(vec![
            "[::1]:9999".parse().unwrap(),
            "127.0.0.1:9999".parse().unwrap(),
        ])]);
        let kept = connections[0].local_ip;

        reload(&mut connections, &mut conn_io, &[kept, added], &*resolver).await;

        assert_eq!(resolver.calls(), 1, "IPv4 is new to the bond");
        assert_eq!(
            remote_via(&connections, &conn_io, added),
            Some("127.0.0.1:9999".parse().unwrap())
        );
    }

    /// The failure family matching prevents: an IPv4 socket cannot send to an
    /// IPv6 receiver address at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn ipv4_socket_cannot_reach_an_ipv6_receiver_address() {
        use crate::net::SourceIpBinder;

        let source: IpAddr = "127.0.0.1".parse().unwrap();
        let sock = create_uplink_socket(source).unwrap();
        SourceIpBinder.bind(&sock, source).unwrap();
        let v6: SocketAddr = "[::1]:9".parse().unwrap();
        let err = sock.send_to(b"x", &v6.into()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EAFNOSUPPORT));
    }
}
#[tokio::test]
async fn a_failed_required_reload_bind_keeps_the_original_pair_pool() {
    use std::sync::Mutex;

    struct FailSecond(Mutex<Vec<IpAddr>>);
    impl UplinkBinder for FailSecond {
        fn bind(&self, socket: &socket2::Socket, ip: IpAddr) -> Result<()> {
            let mut attempts = self.0.lock().unwrap();
            attempts.push(ip);
            anyhow::ensure!(attempts.len() != 2, "scripted second dial failure");
            crate::net::SourceIpBinder.bind(socket, ip)
        }
    }
    let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let receiver =
        ReceiverEndpoint::parse("127.0.0.1", peer.local_addr().unwrap().port(), Some("::1"))
            .unwrap();
    let ip = "127.0.0.1".parse().unwrap();
    let mut io = ConnIoMap::new();
    let mut conns = dial_links(
        &[UplinkSpec::unmapped(ip)],
        &[],
        receiver,
        &(Arc::new(crate::net::SourceIpBinder) as Arc<dyn UplinkBinder>),
        &mut io,
    )
    .await;
    let now = now_ms();
    let old = conns[0].conn_id;
    conns[0].on_registered(now);
    let old_sock = io[&old].socket.clone();
    let mut selection = Some(0);
    let mut tracker = SequenceTracker::new();
    tracker.insert(77, old, now);
    let binder = Arc::new(FailSecond(Mutex::new(Vec::new())));
    let desired = ["127.0.0.2", "::1"].map(|ip| UplinkSpec::unmapped(ip.parse().unwrap()));
    let (logs, _capture) = super::test_log::capture();
    apply_receiver_changes(
        &mut conns,
        &mut io,
        &desired,
        receiver,
        &mut selection,
        &mut tracker,
        &(binder.clone() as Arc<dyn UplinkBinder>),
        &*crate::net::StubResolver::new(vec![]),
        &mut SrtlaRegistrationManager::new(),
        false,
        || true,
    )
    .await;

    assert_eq!(
        *binder.0.lock().unwrap(),
        desired.each_ref().map(|spec| spec.ip)
    );
    assert_eq!(conns.len(), 1);
    assert_eq!(
        conns[0].conn_id, old,
        "a staged socket escaped the rejected reload"
    );
    assert!(conns[0].connected);
    assert!(Arc::ptr_eq(&io[&old].socket, &old_sock));
    assert_eq!(io.len(), 1);
    assert_eq!(selection, Some(0));
    assert_eq!(tracker.get(77, now), Some(old));
    let trace = logs.text();
    assert!(trace.contains("reload rejected: only 1 of 2"), "{trace}");
    assert!(!trace.contains("added uplink"), "{trace}");

    let legacy =
        ReceiverEndpoint::parse("127.0.0.1", peer.local_addr().unwrap().port(), None).unwrap();
    let binder = Arc::new(FailSecond(Mutex::new(Vec::new())));
    let resolver = crate::net::StubResolver::new(vec![Some(vec!["[::1]:9".parse().unwrap()])]);
    assert!(
        apply_receiver_changes(
            &mut conns,
            &mut io,
            &desired,
            legacy,
            &mut selection,
            &mut tracker,
            &(binder.clone() as Arc<dyn UplinkBinder>),
            &*resolver,
            &mut SrtlaRegistrationManager::new(),
            false,
            || true,
        )
        .await
        .is_some()
    );
    assert_eq!(*binder.0.lock().unwrap(), desired.map(|spec| spec.ip));
    assert_eq!(conns.len(), 1);
    assert_eq!(conns[0].local_ip, "127.0.0.2".parse::<IpAddr>().unwrap());
    assert!(!io.contains_key(&old));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn committed_mapped_move_keeps_logical_bytes_but_not_old_socket_state() {
    use crate::bind_map::{IfaceName, LinkId};

    let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, Some("::1")).unwrap();
    let spec = |id: &str, ip: &str| UplinkSpec {
        ip: ip.parse().unwrap(),
        iface: Some(IfaceName::parse("lo").unwrap()),
        link_id: Some(LinkId::parse(id).unwrap()),
        weight: 1,
    };
    let initial = [spec("survivor", "127.0.0.1"), spec("moving", "127.0.0.2")];
    let binder: Arc<dyn UplinkBinder> = Arc::new(crate::net::SourceIpBinder);
    let mut io = ConnIoMap::new();
    let mut conns = dial_links(&initial, &[], receiver, &binder, &mut io).await;
    let now = now_ms();
    let ids = [conns[0].conn_id, conns[1].conn_id];
    let sockets = ids.map(|id| io[&id].socket.clone());
    let epochs = [conns[0].srtla_ack_epoch(), conns[1].srtla_ack_epoch()];
    let mut tracker = SequenceTracker::new();
    for (i, conn) in conns.iter_mut().enumerate() {
        conn.on_registered(now);
        conn.queue_data_packet(&[0; 64], Some(17 + i as u32), now);
        tracker.insert(17 + i as u32, conn.conn_id, now);
    }
    let mut reg = SrtlaRegistrationManager::new();
    reg.build_reg1_for(ids[0], now);
    let mut selected = Some(1);
    let desired = [initial[0].clone(), spec("moving", "::1")];
    let retired = apply_receiver_changes(
        &mut conns,
        &mut io,
        &desired,
        receiver,
        &mut selected,
        &mut tracker,
        &binder,
        &*crate::net::StubResolver::new(vec![]),
        &mut reg,
        true,
        || true,
    )
    .await
    .unwrap();

    assert_eq!(&retired[..], &[ids[1]]);
    assert_eq!([conns[0].conn_id, conns[1].conn_id], ids);
    assert_eq!(
        [conns[0].session_bytes_sent(), conns[1].session_bytes_sent()],
        [64, 64]
    );
    assert!(Arc::ptr_eq(&io[&ids[0]].socket, &sockets[0]));
    assert!(!Arc::ptr_eq(&io[&ids[1]].socket, &sockets[1]));
    assert_eq!(io[&ids[1]].remote, "[::1]:9".parse().unwrap());
    assert_eq!(conns[0].srtla_ack_epoch(), epochs[0]);
    assert_ne!(conns[1].srtla_ack_epoch(), epochs[1]);
    assert!(conns[0].connected);
    assert!(!conns[1].connected);
    assert_eq!(tracker.get(17, now), Some(ids[0]));
    assert_eq!(tracker.get(18, now), None);
    assert_eq!(reg.pending_reg2_conn(), Some(ids[0]));
    assert_eq!(selected, None);
}

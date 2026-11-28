//! The egress-binding step of a housekeeping tick.
//!
//! `SO_BINDTODEVICE` freezes an ifindex at bind time, and neither the kernel nor
//! the SRTLA protocol tells the sender when that index stops describing the
//! device. The liveness timeout only measures inbound silence. Each tick
//! re-resolves the interface by name and observes default entries for the
//! source family, independently of send results or liveness.
//!
//! Read-only with respect to the host: a name lookup and a route-table read. No
//! rule, route, or policy-routing table is ever installed.

use std::collections::HashMap;
use std::net::IpAddr;

use srtla_core::connection::SrtlaConnection;
use tracing::{info, warn};

use super::connections::{reconnect_uplink, recover_connection};
use super::sequence::SequenceTracker;
use super::uplink::{ConnIo, ConnectionId, ReaderHandle, UplinkSender, restart_reader_for};
use crate::net::{
    EgressPoll, RouteHealth, RouteTransition, SystemIfaceResolver, classify_route_transition,
    observe_default_route_for_source,
};

/// Whether the rest of the tick should still run for this link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickFlow {
    Continue,
    /// The link was removed or rebound; keepalives and registration would act on
    /// a socket that is gone or brand new.
    Skip,
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_egress(
    conn: &mut SrtlaConnection,
    io: &mut ConnIo,
    reader_handles: &mut HashMap<ConnectionId, ReaderHandle>,
    packet_tx: &UplinkSender,
    seq_tracker: &mut SequenceTracker,
    legacy_host: Option<&str>,
    now_ms: u64,
) -> TickFlow {
    let route_before = io.route_health;
    let pair_invalid =
        packet_tx.pair.is_some() && !io.egress.observe_pair_binding(&SystemIfaceResolver);
    match io.egress.poll(&SystemIfaceResolver) {
        EgressPoll::Unchanged => {}
        EgressPoll::Reenumerated { from, to } => warn!(
            "{}: egress interface re-enumerated (ifindex {from} -> {to}); rebinding rather than \
             reusing the stale socket",
            conn.label
        ),
        EgressPoll::Removed => warn!(
            "{}: egress interface is gone; link removed, awaiting a reload that names an \
             interface that exists",
            conn.label
        ),
    }
    if pair_invalid && !io.egress.is_removed() {
        io.egress.invalidate_binding();
    }
    io.route_health = observe_route(io);
    report_route_transition(&conn.label, io.spec.ip, route_before, io.route_health);

    // A removed link has no interface to bind to, so reconnecting it would only
    // burn the backoff. It waits for a reload, not a retry.
    if io.egress.is_removed() {
        return TickFlow::Skip;
    }

    if !(io.egress.needs_rebind() && conn.should_attempt_reconnect(now_ms)) {
        return TickFlow::Continue;
    }

    let label = conn.label.clone();
    conn.record_reconnect_attempt(now_ms);
    if let Err(e) = reconnect_uplink(conn, io, legacy_host, seq_tracker, now_ms).await {
        if packet_tx.pair.is_some() {
            io.egress.invalidate_binding();
        }
        warn!("{label}: failed to rebind after an egress fault: {e}");
        recover_connection(conn, seq_tracker);
    } else {
        restart_reader_for(conn, io.socket.clone(), reader_handles, packet_tx);
    }
    TickFlow::Skip
}

/// The route invariant for this link right now.
///
/// An unmapped link names no interface, so there is nothing to observe and the
/// answer stays `Unknown` — which asserts neither presence nor absence.
fn observe_route(io: &ConnIo) -> RouteHealth {
    io.egress.iface().map_or(RouteHealth::Unknown, |iface| {
        observe_default_route_for_source(iface.as_str(), io.spec.ip)
    })
}

/// Announce a crossing of the route invariant the moment it happens.
///
/// The invariant is re-read every tick but only *printed* every status-log
/// interval; announce changes without waiting for that log.
fn report_route_transition(label: &str, source: IpAddr, before: RouteHealth, after: RouteHealth) {
    match (
        classify_route_transition(before, after),
        source.to_canonical(),
    ) {
        (RouteTransition::Blackholed, IpAddr::V6(_)) => warn!(
            "{label}: no matching IPv6 default route entry observed for this egress interface \
             (route={})",
            after.as_str()
        ),
        (RouteTransition::Restored, IpAddr::V6(_)) => info!(
            "{label}: matching IPv6 default route entry observed again for this egress interface \
             (route={})",
            after.as_str()
        ),
        (RouteTransition::Blackholed, IpAddr::V4(_)) => warn!(
            "{label}: egress interface lost its default route; traffic pinned to it is silently \
             blackholed (sendto keeps succeeding) — link health is now route={}",
            after.as_str()
        ),
        (RouteTransition::Restored, IpAddr::V4(_)) => info!(
            "{label}: egress interface regained its default route (route={})",
            after.as_str()
        ),
        (RouteTransition::Quiet, _) => {}
    }
}

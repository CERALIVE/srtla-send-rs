//! Pair-only socket admission and the bond deadline. Wire transitions stay in the core.

use std::collections::HashMap;
use std::io;

use smallvec::SmallVec;
use srtla_core::connection::{STARTUP_GRACE_MS, SrtlaConnection};
use srtla_core::registration::{RegistrationEvent, SrtlaRegistrationManager};
use srtla_core::utils::now_ms;
use srtla_protocol::*;
use tracing::warn;

use super::connections::{InstalledSocket, recover_connection};
use super::housekeeping::GLOBAL_TIMEOUT_MS;
use super::pair_receipts::{PairInbox, Receipts, Request};
use super::receiver::ReceiverEndpointError;
use super::uplink::{ConnIo, ConnIoMap, ConnectionId, UplinkSender};
use crate::net::SystemIfaceResolver;

#[derive(Default)]
pub(super) struct PairRegistration {
    window: BondWindow,
    has_group: bool,
    live: HashMap<Key, u64>,
    #[cfg(test)]
    fail_write: Option<ConnectionId>,
}

#[derive(Clone, Copy, Default)]
enum BondWindow {
    #[default]
    Waiting,
    Initial(u64),
    Established {
        last_receipt: u64,
        invalidated_at: Option<u64>,
    },
    Handoff {
        started: u64,
        until: u64,
    },
    Terminal {
        until: u64,
        can_handoff: bool,
    },
}

impl BondWindow {
    fn note_live(&mut self, at: u64) {
        match self {
            Self::Waiting | Self::Initial(_) | Self::Handoff { .. } => {}
            Self::Established {
                last_receipt,
                invalidated_at,
            } if at > *last_receipt && invalidated_at.is_none_or(|lost| at > lost) => {}
            Self::Established { .. } | Self::Terminal { .. } => return,
        }
        *self = Self::Established {
            last_receipt: at,
            invalidated_at: None,
        };
    }

    fn invalidate(&mut self, at: u64) {
        if let Self::Established { invalidated_at, .. } = self {
            invalidated_at.get_or_insert(at);
        }
    }

    fn deadline(self, receive_ms: u64) -> Option<u64> {
        match self {
            Self::Waiting => None,
            Self::Initial(until) => Some(until),
            Self::Handoff { until, .. } | Self::Terminal { until, .. } => Some(until),
            Self::Established {
                last_receipt,
                invalidated_at,
            } => Some(
                last_receipt
                    .saturating_add(receive_ms)
                    .min(invalidated_at.unwrap_or(u64::MAX))
                    .saturating_add(GLOBAL_TIMEOUT_MS),
            ),
        }
    }

    fn allows(self, at: u64, receive_ms: u64) -> bool {
        !matches!(self, Self::Terminal { .. })
            && !matches!(self, Self::Handoff { started, .. } if at < started)
            && self.deadline(receive_ms).is_none_or(|until| at < until)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Cut {
    pub tick: bool,
    pub receive_ms: u64,
}

type Key = (ConnectionId, u64);
type Protected = SmallVec<Key, 4>;

fn current(io: &ConnIo) -> bool {
    io.egress.observe_pair_binding(&SystemIfaceResolver)
}

fn key(id: ConnectionId, io: &ConnIo) -> Key {
    (id, io.socket.generation())
}

fn write(io: &ConnIo, packet: &[u8]) -> io::Result<()> {
    if io.socket.try_send(packet).inspect_err(|error| {
        io.egress.observe_send_error(error);
    })? != packet.len()
    {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

impl PairRegistration {
    pub async fn start_pool(
        &mut self,
        inbox: Option<&PairInbox>,
        connections: &mut [SrtlaConnection],
        io: &ConnIoMap,
        reg: &mut SrtlaRegistrationManager,
    ) -> bool {
        if connections.is_empty() {
            return false;
        }
        let now = now_ms();
        if inbox.is_some() {
            if !matches!(self.window, BondWindow::Waiting) {
                return false;
            }
            self.window = BondWindow::Initial(now + STARTUP_GRACE_MS + GLOBAL_TIMEOUT_MS);
        }
        for (id, pkt) in reg.start_probing(connections, now) {
            if let Some(io) = io.get(&id) {
                if let Some(inbox) = inbox {
                    self.send(
                        &mut inbox.lock(),
                        id,
                        io,
                        Request::Probe,
                        &pkt,
                        (now + 2000, 0),
                    );
                } else if let Err(error) = io.send_control_padded(&pkt).await {
                    tracing::debug!(%error, "could not send startup probe");
                }
            }
        }
        true
    }

    pub fn send(
        &self,
        slots: &mut Receipts,
        id: ConnectionId,
        io: &ConnIo,
        request: Request,
        pkt: &[u8],
        (until, receive_ms): (u64, u64),
    ) -> bool {
        if !current(io) {
            return false;
        }
        let at = now_ms();
        if !self.window.allows(at, receive_ms) {
            return false;
        }
        let until = match self.window {
            BondWindow::Handoff { until: cutoff, .. } => until.min(cutoff),
            _ => until,
        };
        let attempt = || {
            #[cfg(test)]
            if self.fail_write == Some(id) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            write(io, pkt)
        };
        match slots.send(key(id, io), request, at, until, attempt) {
            Ok(sent) => sent,
            Err(error) => {
                warn!(%error, uplink = id, "pair registration write failed");
                false
            }
        }
    }

    fn send_reg1(
        &self,
        slots: &mut Receipts,
        io: &ConnIoMap,
        reg: &mut SrtlaRegistrationManager,
        id: ConnectionId,
        pkt: &[u8; SRTLA_TYPE_REG1_LEN],
        (phase_at, receive_ms): (u64, u64),
    ) {
        let mut half = [0; SRTLA_ID_LEN / 2];
        half.copy_from_slice(&reg.srtla_id[..SRTLA_ID_LEN / 2]);
        if !io.get(&id).is_some_and(|io| {
            self.send(
                slots,
                id,
                io,
                Request::Reg1(half),
                pkt,
                (phase_at + REG2_TIMEOUT * 1000, receive_ms),
            )
        }) {
            reg.cancel_reg1(id);
        }
    }

    pub fn expire_reg1(slots: &mut Receipts, reg: &mut SrtlaRegistrationManager, at: u64) {
        if let Some(id) = reg.clear_pending_if_timed_out(at) {
            slots.retain(|(owner, _), req, _| owner != id || !matches!(req, Request::Reg1(_)));
        }
    }

    /// Settle committed replies before attempting retries or crossing a terminal cut.
    pub fn settle(
        &mut self,
        inbox: &PairInbox,
        connections: &mut [SrtlaConnection],
        io: &ConnIoMap,
        reg: &mut SrtlaRegistrationManager,
        cut: Cut,
    ) -> anyhow::Result<Protected> {
        self.settle_at(inbox, connections, io, reg, cut, now_ms)
    }

    fn settle_at(
        &mut self,
        inbox: &PairInbox,
        connections: &mut [SrtlaConnection],
        io: &ConnIoMap,
        reg: &mut SrtlaRegistrationManager,
        cut: Cut,
        clock: impl Fn() -> u64,
    ) -> anyhow::Result<Protected> {
        let now = clock();
        let receive_ms = cut.receive_ms;
        let mut slots = inbox.lock();
        let valid = |(id, generation)| {
            io.get(&id)
                .is_some_and(|io| io.socket.generation() == generation && current(io))
        };
        slots.retain(|k @ (id, _), request, _| {
            if valid(k) {
                return true;
            }
            match request {
                Request::Probe => {}
                Request::Reg1(_) => reg.cancel_reg1(id),
                Request::Group(_) => reg.cancel_reg3(id),
            }
            false
        });
        slots.retain_echoes(valid);
        // Silence retries replace generations without creating a new deadline.
        // Only an observed loss of a proven binding can cut recovery short.
        let invalidated = self.live.keys().any(|&(id, generation)| {
            io.get(&id)
                .is_none_or(|io| io.socket.generation() == generation && !current(io))
        });
        self.live.retain(|key, _| valid(*key));
        for conn in connections.iter_mut() {
            if let Some(io) = io.get(&conn.conn_id) {
                if !current(io) {
                    conn.on_registration_error();
                } else if conn.connected
                    && let Some(at) = slots.take_echo(key(conn.conn_id, io), receive_ms)
                    && self.window.allows(at, receive_ms)
                {
                    self.note_live(key(conn.conn_id, io), at);
                }
            }
        }
        reg.update_active_connections(connections);
        let mut protected = Protected::new();
        for (id, request, reply) in slots.take_replies() {
            if !self.window.allows(reply.at, receive_ms) {
                continue;
            }
            Self::expire_reg1(&mut slots, reg, reply.at);
            if matches!(request, Request::Probe) {
                if reg.accepts_probe_at(reply.at) {
                    reg.handle_probe_response(id, reply.at);
                }
                continue;
            }
            if matches!(request, Request::Group(group) if group != reg.srtla_id) {
                continue;
            }
            if reply.kind == SRTLA_TYPE_REG_NGP {
                reg.pair_group_missing(id, reply.at);
                if let Some(pkt) = reg.reg1_if_ngp_immediate(id, reply.at) {
                    self.send_reg1(&mut slots, io, reg, id, &pkt, (reply.at, receive_ms));
                }
                continue;
            }
            let Some(conn) = connections.iter_mut().find(|conn| conn.conn_id == id) else {
                continue;
            };
            let awaiting = reg.pending_reg2_conn() == Some(id);
            match reg.process_registration_packet(id, &reply.bytes, reply.at) {
                Some(RegistrationEvent::Reg3) => {
                    conn.on_registered(reply.at);
                    if let Some(io) = io.get(&id) {
                        self.note_live(key(id, io), reply.at);
                    }
                    reg.update_active_connections(connections);
                }
                Some(RegistrationEvent::RegErr) => {
                    conn.on_registration_error();
                    reg.update_active_connections(connections);
                }
                Some(RegistrationEvent::Reg2) if awaiting && reg.pending_reg2_conn().is_none() => {
                    self.has_group = true;
                    // Do the matching pass now, before any retry can replace this socket.
                    self.broadcast(
                        &mut slots,
                        connections,
                        io,
                        reg,
                        (&mut protected, receive_ms),
                    );
                }
                _ => {}
            }
        }
        let now = now.max(clock());
        Self::expire_reg1(&mut slots, reg, now);
        slots.retain(|(id, _), request, until| {
            if now < until {
                return true;
            }
            if matches!(request, Request::Group(_)) {
                reg.cancel_reg3(id);
            }
            false
        });
        if invalidated
            && !connections.iter().any(|conn| {
                conn.connected
                    && io.get(&conn.conn_id).is_some_and(|io| {
                        current(io) && !self.timed_out(conn, Some(io), now, receive_ms)
                    })
            })
        {
            self.window.invalidate(now);
        }
        if let Some(until) = self.window.deadline(receive_ms)
            && (now >= until || matches!(self.window, BondWindow::Terminal { .. }))
        {
            if !matches!(self.window, BondWindow::Terminal { .. }) {
                self.window = BondWindow::Terminal {
                    until,
                    can_handoff: !matches!(self.window, BondWindow::Handoff { .. }),
                };
            }
            return Err(
                anyhow::Error::new(ReceiverEndpointError::NoUsableLinks).context(
                    if reg.has_connected {
                        "Failed to re-establish any connections"
                    } else {
                        "Failed to establish any initial connections"
                    },
                ),
            );
        }
        if cut.tick {
            reg.check_probing_complete(now);
            let eligible = |conn: &&SrtlaConnection| {
                io.get(&conn.conn_id).is_some_and(|io| {
                    current(io) && !self.timed_out(conn, Some(io), now, receive_ms)
                })
            };
            if !reg.is_probing()
                && !self.has_group
                && reg.pending_reg2_conn().is_none()
                && let Some(conn) = reg
                    .selected_conn_id()
                    .and_then(|id| connections.iter().find(|c| c.conn_id == id))
                    .filter(eligible)
                    .or_else(|| connections.iter().find(eligible))
            {
                let id = conn.conn_id;
                if reg.selected_conn_id() == Some(id) {
                    if let Some((id, pkt)) = reg.reg_driver_pending_sends(connections, now).reg1 {
                        self.send_reg1(&mut slots, io, reg, id, &pkt, (now, receive_ms));
                    }
                } else {
                    let pkt = reg.build_reg1_for(id, now);
                    self.send_reg1(&mut slots, io, reg, id, &pkt, (now, receive_ms));
                }
            }
        }
        if let Some(id) = reg.pending_reg2_conn()
            && let Some(io) = io.get(&id)
            && slots.pending(key(id, io))
        {
            protected.push(key(id, io));
        }
        Ok(protected)
    }

    fn note_live(&mut self, key: Key, at: u64) {
        let last = self.live.entry(key).or_insert(at);
        *last = (*last).max(at);
        self.window.note_live(at);
    }

    #[cfg(test)]
    fn take_handoff_cut(&mut self) -> Option<u64> {
        match &mut self.window {
            BondWindow::Terminal { until, can_handoff } if *can_handoff => {
                *can_handoff = false;
                Some(*until)
            }
            _ => None,
        }
    }

    /// Settle again at the mutation boundary, against the still-installed
    /// generations. Only a ready, genuinely new path can cross a spent cut.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_reload_at(
        &mut self,
        inbox: &PairInbox,
        connections: &mut [SrtlaConnection],
        io: &ConnIoMap,
        reg: &mut SrtlaRegistrationManager,
        receive_ms: u64,
        resolved_at: u64,
        has_new_path: bool,
        clock: impl Fn() -> u64,
    ) -> anyhow::Result<bool> {
        match self.settle_at(
            inbox,
            connections,
            io,
            reg,
            Cut {
                tick: false,
                receive_ms,
            },
            clock,
        ) {
            Ok(_) => Ok(false),
            Err(_)
                if matches!(self.window, BondWindow::Terminal { until, can_handoff: true }
                if has_new_path && resolved_at < until) =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn reload_installed(
        &mut self,
        inbox: &PairInbox,
        connections: &mut [SrtlaConnection],
        io: &ConnIoMap,
        reg: &mut SrtlaRegistrationManager,
        tracker: &mut super::sequence::SequenceTracker,
        installed: &[InstalledSocket],
        handoff: bool,
        receive_ms: u64,
    ) {
        let now = now_ms();
        if handoff {
            // No pre-cut request or echo can be accepted in the new window.
            let mut slots = inbox.lock();
            slots.retain(|_, _, _| false);
            slots.retain_echoes(|_| false);
            if let Some(id) = reg.pending_reg2_conn() {
                reg.cancel_reg1(id);
            }
            self.live.clear();
            for conn in connections.iter_mut() {
                reg.cancel_reg3(conn.conn_id);
                if conn.connected {
                    recover_connection(conn, tracker);
                }
            }
            reg.check_probing_complete(now);
            self.window = BondWindow::Handoff {
                started: now,
                until: now.saturating_add(STARTUP_GRACE_MS),
            };
            tracing::info!("admitted bounded pair reload handoff");
        }
        reg.update_active_connections(connections);
        let selected_survives = !handoff
            && !self.has_group
            && reg.selected_conn_id().is_some_and(|id| {
                !installed.iter().any(|socket| socket.id == id)
                    && connections.iter().any(|conn| {
                        conn.conn_id == id
                            && io.get(&id).is_some_and(|io| {
                                current(io) && !self.timed_out(conn, Some(io), now, receive_ms)
                            })
                    })
            });
        for fresh in installed {
            // With no group, use a genuinely new path at the cut. An
            // ordinary reload leaves an outstanding selected owner alone.
            if !self.has_group && (selected_survives || (handoff && !fresh.new_path)) {
                continue;
            }
            if let Some(conn) = connections.iter().find(|conn| conn.conn_id == fresh.id)
                && let Some(io) = io.get(&fresh.id)
            {
                self.retry_on_rebuilt(inbox, conn, io, reg, receive_ms);
            }
        }
    }

    pub fn timed_out(
        &self,
        conn: &SrtlaConnection,
        io: Option<&ConnIo>,
        now: u64,
        receive_ms: u64,
    ) -> bool {
        if conn.connected {
            io.and_then(|io| self.live.get(&key(conn.conn_id, io)))
                .is_none_or(|at| now.saturating_sub(*at) >= receive_ms)
        } else {
            conn.is_timed_out_with_budget(now, receive_ms)
        }
    }

    fn broadcast(
        &self,
        slots: &mut Receipts,
        connections: &[SrtlaConnection],
        io: &ConnIoMap,
        reg: &mut SrtlaRegistrationManager,
        (protected, receive_ms): (&mut Protected, u64),
    ) {
        slots.retain(|_, req, _| !matches!(req, Request::Group(_)));
        if let Some(pkt) = reg
            .reg_driver_pending_sends(connections, now_ms())
            .broadcast_reg2
        {
            for conn in connections {
                let id = conn.conn_id;
                let Some(io) = io.get(&id) else {
                    reg.cancel_reg3(id);
                    continue;
                };
                if conn.connected {
                    if current(io)
                        && self.window.allows(now_ms(), receive_ms)
                        && let Err(error) = write(io, &pkt)
                    {
                        tracing::debug!(%error, uplink = id, "pair group broadcast write failed");
                    }
                } else if self.send(
                    slots,
                    id,
                    io,
                    Request::Group(reg.srtla_id),
                    &pkt,
                    (now_ms() + REG3_TIMEOUT * 1000, receive_ms),
                ) {
                    protected.push(key(id, io));
                } else {
                    reg.cancel_reg3(id);
                }
            }
        }
    }

    pub fn retry_on_rebuilt(
        &self,
        inbox: &PairInbox,
        conn: &SrtlaConnection,
        io: &ConnIo,
        reg: &mut SrtlaRegistrationManager,
        receive_ms: u64,
    ) {
        let id = conn.conn_id;
        let now = now_ms();
        let mut slots = inbox.lock();
        // Clear the old generation's core reservations before arming this id
        // again: a later cut must not revoke a grant belonging to the new socket.
        let installed = key(id, io);
        slots.retain_echoes(|old| old.0 != id || old == installed);
        slots.retain(|old, request, _| {
            if old.0 != id || old == installed {
                return true;
            }
            match request {
                Request::Probe => {}
                Request::Reg1(_) => reg.cancel_reg1(id),
                Request::Group(_) => reg.cancel_reg3(id),
            }
            false
        });
        if !self.has_group {
            if !reg.is_probing()
                && reg.pending_reg2_conn().is_none()
                && self.window.allows(now, receive_ms)
                && current(io)
            {
                let pkt = reg.build_reg1_for(id, now);
                let mut half = [0; SRTLA_ID_LEN / 2];
                half.copy_from_slice(&reg.srtla_id[..SRTLA_ID_LEN / 2]);
                if !self.send(
                    &mut slots,
                    id,
                    io,
                    Request::Reg1(half),
                    &pkt,
                    (now + REG2_TIMEOUT * 1000, receive_ms),
                ) {
                    reg.cancel_reg1(id);
                }
            }
            return;
        }
        let pkt = reg.build_reg2(id);
        if !self.send(
            &mut slots,
            id,
            io,
            Request::Group(reg.srtla_id),
            &pkt,
            (now + REG3_TIMEOUT * 1000, receive_ms),
        ) {
            reg.cancel_reg3(id);
        }
    }
}

pub(super) async fn wake(tx: &UplinkSender) {
    if let Some(inbox) = &tx.pair {
        inbox.ready.notified().await;
    } else {
        std::future::pending().await
    }
}

pub(super) fn send_keepalive(inbox: &PairInbox, conn: &SrtlaConnection, io: &ConnIo, pkt: &[u8]) {
    let mut slots = inbox.lock();
    if current(io)
        && let Some(stamp) = Keepalive::timestamp(pkt)
    {
        let at = now_ms();
        match write(io, pkt) {
            Ok(()) => slots.expect_echo(key(conn.conn_id, io), stamp, at),
            Err(error) => tracing::debug!(%error, "pair keepalive write failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};
    use std::sync::Arc;

    use super::*;
    use crate::net::{BatchUdpSocket, SourceIpBinder, create_uplink_socket};

    const WAKE: Cut = Cut {
        tick: false,
        receive_ms: crate::config::CONN_TIMEOUT_MS,
    };

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ordinary_reload_crossing_the_cut_cannot_replace_the_pool_or_map() {
        use std::cell::Cell;

        use super::super::receiver::ReceiverEndpoint;
        use super::super::sequence::SequenceTracker;
        use super::super::{connections, installed_specs, links};
        use crate::bind_map::{BindMapRow, IfaceName, IpsFile, LinkId, MappedPool, PairRead};
        use crate::net::{StubResolver, UplinkBinder};

        let cutoff = now_ms() + 100;
        let clock = Cell::new(cutoff - 1);
        let read = |generation, ip: &str| {
            let ips = IpsFile::from_bytes(format!("{ip}\n").as_bytes()).unwrap();
            Ok(PairRead {
                map: Ok(MappedPool {
                    generation,
                    ips_file_sha256: ips.sha256().to_owned(),
                    rows: vec![BindMapRow {
                        link_id: LinkId::parse("moving").unwrap(),
                        ip: ip.parse().unwrap(),
                        iface: IfaceName::parse("lo").unwrap(),
                        id_path: None,
                        weight: 1,
                    }],
                }),
                ips,
            })
        };
        let mut source = links::LinkSource::new(&links::SenderPaths {
            ips_file: "ips",
            bind_map: Some("map"),
        });
        let startup = source.prepare_reload(1, read(1, "127.0.0.1")).unwrap();
        let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, Some("::1")).unwrap();
        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let mut io = ConnIoMap::new();
        let mut conns =
            connections::dial_links(&startup.links, &[], receiver, &binder, &mut io).await;
        source.commit(startup, installed_specs(&conns, &io));
        let report = source.report().clone();
        let map = source.read_args().unwrap().2.unwrap();
        let id = conns[0].conn_id;
        let socket = io[&id].socket.clone();
        let inbox = PairInbox::default();
        let mut reg = SrtlaRegistrationManager::new();
        let mut tracker = SequenceTracker::new();
        let mut selected = Some(0);
        let mut pair = PairRegistration {
            window: BondWindow::Initial(cutoff),
            ..Default::default()
        };
        assert!(
            pair.settle_at(
                &inbox,
                &mut conns,
                &io,
                &mut reg,
                Cut { tick: true, ..WAKE },
                || clock.get()
            )
            .is_ok()
        );
        let resolved_at = cutoff;
        let queued = super::super::QueuedMap {
            order: 2,
            read: read(2, "::1"),
            resolved_at,
        };
        let proposal = queued.prepare(&mut source, None).unwrap();
        // The ordinary path entered before expiry. The final order observation
        // now puts the mutation at equality, with an actually staged new key.
        let admitted = connections::apply_reload(
            &mut conns,
            &mut io,
            &proposal.links,
            receiver,
            &mut selected,
            &mut tracker,
            &binder,
            &*StubResolver::new(vec![]),
            &mut reg,
            true,
            || {
                clock.set(cutoff);
                true
            },
            |conns, io, reg, new| {
                pair.admit_reload_at(
                    &inbox,
                    conns,
                    io,
                    reg,
                    WAKE.receive_ms,
                    resolved_at,
                    new,
                    || clock.get(),
                )
            },
        )
        .await;
        if matches!(admitted, Ok(Some(_))) {
            source.commit(proposal, installed_specs(&conns, &io));
        }
        assert_eq!(clock.get(), cutoff);
        assert_eq!(
            source.read_args().unwrap().2.unwrap().generation,
            map.generation,
            "ordinary reload published a new mapping at the expired cut"
        );
        assert_eq!(source.report(), &report);
        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0].conn_id, id);
        assert!(Arc::ptr_eq(&io[&id].socket, &socket));
        assert_eq!(selected, Some(0));
    }

    #[tokio::test]
    async fn final_pair_reload_cut_admits_only_a_ready_path_or_timely_proof() {
        use std::cell::Cell;

        use super::super::connections;
        use super::super::receiver::ReceiverEndpoint;
        use super::super::sequence::SequenceTracker;
        use crate::net::{StubResolver, UplinkBinder, UplinkSpec};

        let cutoff = now_ms() + 100;
        let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, Some("::1")).unwrap();
        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let old = UplinkSpec::unmapped("127.0.0.1".parse().unwrap());
        let new = UplinkSpec::unmapped("127.0.0.2".parse().unwrap());
        // readiness, current cut, proof publication, genuinely new path, outcome
        for (ready, in_handoff, proof, new_path, expected) in [
            (cutoff - 1, false, None, true, Some(true)),
            (cutoff, false, None, true, None),
            (cutoff + 1, false, None, true, None),
            (cutoff - 1, false, None, false, None),
            (cutoff - 1, true, None, true, None),
            (cutoff, true, Some(cutoff), true, None),
            (cutoff, true, Some(cutoff - 1), true, Some(false)),
        ] {
            let clock = Cell::new(cutoff - 1);
            let mut io = ConnIoMap::new();
            let mut conns = connections::dial_links(
                std::slice::from_ref(&old),
                &[],
                receiver,
                &binder,
                &mut io,
            )
            .await;
            let id = conns[0].conn_id;
            let socket = io[&id].socket.clone();
            let inbox = PairInbox::default();
            let mut reg = SrtlaRegistrationManager::new();
            let mut pair = PairRegistration {
                window: if in_handoff {
                    BondWindow::Handoff {
                        started: cutoff - STARTUP_GRACE_MS,
                        until: cutoff,
                    }
                } else {
                    BondWindow::Initial(cutoff)
                },
                has_group: true,
                ..Default::default()
            };
            let resolver = StubResolver::new(vec![]);
            assert!(
                pair.settle_at(
                    &inbox,
                    &mut conns,
                    &io,
                    &mut reg,
                    Cut { tick: true, ..WAKE },
                    || clock.get()
                )
                .is_ok()
            );
            let old_key = key(id, &io[&id]);
            let proposed = if new_path {
                new.clone()
            } else {
                UplinkSpec {
                    weight: 3,
                    ..old.clone()
                }
            };
            let mut order_checked = false;
            let mut stage_checked = false;
            // Prepare an ordinary group grant; the reply is published only
            // after the successful housekeeping cut, during staging.
            reg.build_reg2(id);
            let epoch = {
                let mut slots = inbox.lock();
                assert!(
                    slots
                        .send(
                            old_key,
                            Request::Group(reg.srtla_id),
                            cutoff - 1,
                            cutoff + 10,
                            || Ok(())
                        )
                        .unwrap()
                );
                slots.epoch(old_key)
            };
            let result = connections::apply_reload(
                &mut conns,
                &mut io,
                &[old.clone(), proposed],
                receiver,
                &mut Some(0),
                &mut SequenceTracker::new(),
                &binder,
                &*resolver,
                &mut reg,
                false,
                || {
                    order_checked = true;
                    clock.set(cutoff.max(ready));
                    if let Some(at) = proof {
                        let frame = SRTLA_TYPE_REG3.to_be_bytes();
                        assert!(inbox.lock().publish(
                            old_key,
                            epoch,
                            SRTLA_TYPE_REG3,
                            &frame,
                            || at
                        ));
                    }
                    true
                },
                |conns, io, reg, staged_new| {
                    stage_checked = true;
                    assert_eq!(staged_new, new_path);
                    pair.admit_reload_at(
                        &inbox,
                        conns,
                        io,
                        reg,
                        WAKE.receive_ms,
                        ready,
                        staged_new,
                        || clock.get(),
                    )
                },
            )
            .await;
            assert!(order_checked && stage_checked);
            assert_eq!(
                result
                    .as_ref()
                    .ok()
                    .and_then(|r| r.as_ref().map(|r| r.handoff)),
                expected
            );
            assert_eq!(result.is_err(), expected.is_none());
            assert_eq!(conns.len(), if expected.is_some() { 2 } else { 1 });
            assert_eq!(conns[0].conn_id, id);
            assert!(Arc::ptr_eq(&io[&id].socket, &socket));
            assert_eq!(conns[0].connected, expected == Some(false));
            assert_eq!(resolver.calls(), 0);
        }
    }

    #[tokio::test]
    async fn pair_reg1_selection_uses_configured_receive_budget() {
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let remote = peer.local_addr().unwrap();
        let started = now_ms();
        let received = started + STARTUP_GRACE_MS + 1;
        for (fallback, age, expected) in [
            (false, 8_999, Some(1)),
            (false, 9_000, None),
            (true, 8_999, Some(2)),
            (true, 9_000, None),
        ] {
            let mut connections = [1, 2].map(|id| {
                SrtlaConnection::new_registering(id, format!("link {id}"), remote.ip(), started)
            });
            let mut reg = SrtlaRegistrationManager::new();
            assert_eq!(reg.start_probing(&mut connections, started).len(), 2);
            assert!(reg.check_probing_complete(started + 2_000));
            assert_eq!(reg.selected_conn_id(), Some(1));
            let id = if fallback { 2 } else { 1 };
            connections[usize::from(fallback)].note_packet_received(received);

            let socket = create_uplink_socket(remote.ip()).unwrap();
            socket
                .bind(&SocketAddr::new(remote.ip(), 0).into())
                .unwrap();
            socket.set_nonblocking(true).unwrap();
            let io = ConnIo::unmapped(
                Arc::new(BatchUdpSocket::new(socket, remote).unwrap()),
                Arc::new(SourceIpBinder),
                remote,
                remote.ip(),
            );
            let generation = key(id, &io);
            let map = [(id, io)].into_iter().collect();
            let inbox = PairInbox::default();
            let mut pair = PairRegistration::default();
            pair.settle_at(
                &inbox,
                &mut connections,
                &map,
                &mut reg,
                Cut {
                    tick: true,
                    receive_ms: 9_000,
                },
                || received + age,
            )
            .unwrap();
            assert_eq!(
                reg.pending_reg2_conn(),
                expected,
                "fallback={fallback} age={age}"
            );
            assert_eq!(inbox.lock().pending(generation), expected.is_some());
            assert!(pair.live.is_empty());
        }
    }

    #[tokio::test]
    async fn failed_first_reg1_does_not_hide_the_siblings_committed_group_miss() {
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let remote = peer.local_addr().unwrap();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut connections = Vec::new();
        let mut map = ConnIoMap::new();
        let mut reg = SrtlaRegistrationManager::new();
        let pair = &mut PairRegistration {
            has_group: true,
            fail_write: Some(1),
            ..Default::default()
        };
        let inbox = PairInbox::default();
        let at = now_ms();
        for id in [1, 2] {
            connections.push(SrtlaConnection::new_registering(
                id,
                format!("link {id}"),
                ip,
                at,
            ));
            let socket = create_uplink_socket(ip).unwrap();
            socket.bind(&SocketAddr::new(ip, 0).into()).unwrap();
            socket.set_nonblocking(true).unwrap();
            let socket = Arc::new(BatchUdpSocket::new(socket, remote).unwrap());
            let io = ConnIo::unmapped(socket, Arc::new(SourceIpBinder), remote, ip);
            let k = key(id, &io);
            let mut slots = inbox.lock();
            let pkt = reg.build_reg2(id);
            assert!(
                slots
                    .send(k, Request::Group(reg.srtla_id), at, at + 3000, || write(
                        &io, &pkt
                    ))
                    .unwrap()
            );
            let epoch = slots.epoch(k);
            assert!(slots.publish(
                k,
                epoch,
                SRTLA_TYPE_REG_NGP,
                &SRTLA_TYPE_REG_NGP.to_be_bytes(),
                || at
            ));
            map.insert(id, io);
        }
        pair.settle(&inbox, &mut connections, &map, &mut reg, WAKE)
            .unwrap();
        assert_eq!(reg.pending_reg2_conn(), Some(2));
        assert!(!inbox.lock().pending(key(1, &map[&1])));
        assert!(inbox.lock().pending(key(2, &map[&2])));
        let mut frame = [0; 300];
        let mut got_reg1 = 0;
        for _ in 0..3 {
            let (len, from) = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                peer.recv_from(&mut frame),
            )
            .await
            .unwrap()
            .unwrap();
            if ControlPacket::packet_type(&frame[..len]) == Some(SRTLA_TYPE_REG1) {
                got_reg1 += 1;
                assert_eq!(from, map[&2].socket.get_ref().local_addr().unwrap());
            }
        }
        assert_eq!(got_reg1, 1);
    }

    #[tokio::test]
    async fn replacing_a_socket_retires_its_old_group_grant_before_arming_the_new_one() {
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let remote = peer.local_addr().unwrap();
        let ip = remote.ip();
        let bind = || {
            let socket = create_uplink_socket(ip).unwrap();
            socket.bind(&SocketAddr::new(ip, 0).into()).unwrap();
            socket.set_nonblocking(true).unwrap();
            ConnIo::unmapped(
                Arc::new(BatchUdpSocket::new(socket, remote).unwrap()),
                Arc::new(SourceIpBinder),
                remote,
                ip,
            )
        };
        let mut reg = SrtlaRegistrationManager::new();
        let mut pair = PairRegistration {
            has_group: true,
            ..Default::default()
        };
        let inbox = PairInbox::default();
        let conn = SrtlaConnection::new_registering(1, "link".into(), ip, now_ms());
        let old = bind();
        let new = bind();
        pair.retry_on_rebuilt(&inbox, &conn, &old, &mut reg, WAKE.receive_ms);
        pair.retry_on_rebuilt(&inbox, &conn, &new, &mut reg, WAKE.receive_ms);
        let source = new.socket.get_ref().local_addr().unwrap();
        let mut buf = [0; SRTLA_TYPE_REG2_LEN];
        for io in [&old, &new] {
            let (_, from) =
                tokio::time::timeout(std::time::Duration::from_secs(1), peer.recv_from(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(from, io.socket.get_ref().local_addr().unwrap());
            assert_eq!(buf, RegPacket::reg2(&reg.srtla_id));
        }
        peer.send_to(&SRTLA_TYPE_REG3.to_be_bytes(), source)
            .await
            .unwrap();
        let mut batch = crate::net::RecvMmsgBuffer::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            std::future::poll_fn(|cx| inbox.receive(key(1, &new), &new.socket, cx, &mut batch)),
        )
        .await
        .unwrap()
        .unwrap();
        let mut connections = [conn];
        let map = [(1, new)].into_iter().collect();
        pair.settle(&inbox, &mut connections, &map, &mut reg, WAKE)
            .unwrap();
        assert!(connections[0].connected);
    }

    #[test]
    fn configured_idle_cut_moves_both_ways_without_a_fresh_receipt() {
        let inbox = PairInbox::default();
        let mut reg = SrtlaRegistrationManager::new();
        let map = ConnIoMap::new();
        let config = crate::config::DynamicConfig::new();
        let mut pair = PairRegistration::default();
        let key = (1, 4);
        pair.note_live(key, 100);
        reg.has_connected = true;
        let mut cut = |pair: &mut PairRegistration, now| {
            pair.settle_at(
                &inbox,
                &mut [],
                &map,
                &mut reg,
                Cut {
                    tick: false,
                    receive_ms: config.snapshot().conn_timeout_ms,
                },
                || now,
            )
        };
        assert_eq!(pair.window.deadline(5_000), Some(15_100));
        assert!(cut(&mut pair, 15_099).is_ok());
        assert_eq!(config.set_conn_timeout_ms(9_000), 9_000);
        assert!(cut(&mut pair, 19_099).is_ok());
        assert_eq!(config.set_conn_timeout_ms(9_000), 9_000);
        assert_eq!(pair.window.deadline(9_000), Some(19_100));
        assert_eq!(config.set_conn_timeout_ms(5_000), 5_000);
        let err = cut(&mut pair, 19_099).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ReceiverEndpointError>(),
            Some(ReceiverEndpointError::NoUsableLinks)
        ));
        assert_eq!(config.set_conn_timeout_ms(90_000), 60_000);
        assert!(cut(&mut pair, 19_100).is_err());
    }

    #[test]
    fn only_current_liveness_moves_a_bond_cutoff() {
        let inbox = PairInbox::default();
        let mut reg = SrtlaRegistrationManager::new();
        let map = ConnIoMap::new();
        let mut pair = PairRegistration {
            window: BondWindow::Initial(100),
            ..Default::default()
        };
        let cut = Cut {
            tick: false,
            receive_ms: 9_000,
        };
        assert!(
            pair.settle_at(&inbox, &mut [], &map, &mut reg, cut, || 99)
                .is_ok()
        );
        assert_eq!(pair.window.deadline(1_000), Some(100));
        assert_eq!(pair.window.deadline(60_000), Some(100));
        let err = pair
            .settle_at(&inbox, &mut [], &map, &mut reg, cut, || 100)
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ReceiverEndpointError>(),
            Some(ReceiverEndpointError::NoUsableLinks)
        ));
        assert!(matches!(pair.window, BondWindow::Terminal { .. }));
        assert!(!pair.window.allows(99, 9_000));
        let mut window = BondWindow::Initial(100);
        if window.allows(99, 9_000) {
            window.note_live(99);
        }
        assert_eq!(window.deadline(9_000), Some(19_099));
        window.invalidate(101);
        assert_eq!(window.deadline(60_000), Some(10_101));
        window.note_live(99);
        assert_eq!(window.deadline(60_000), Some(10_101));
    }

    #[test]
    fn expired_pair_cut_keeps_the_original_exclusive_reload_boundary() {
        let mut pair = PairRegistration {
            window: BondWindow::Initial(15_000),
            ..Default::default()
        };
        assert!(
            pair.settle_at(
                &PairInbox::default(),
                &mut [],
                &ConnIoMap::new(),
                &mut SrtlaRegistrationManager::new(),
                WAKE,
                || 15_009,
            )
            .is_err()
        );
        assert_eq!(
            pair.window.deadline(60_000),
            Some(15_000),
            "terminal arbitration lost the original cut and cannot decide queued eligibility"
        );
        assert!(!pair.window.allows(15_000, 60_000));
    }

    #[tokio::test]
    async fn committed_new_path_takes_over_a_retained_silent_reg1_once() {
        use super::super::connections;
        use super::super::receiver::ReceiverEndpoint;
        use super::super::sequence::SequenceTracker;
        use crate::net::{StubResolver, UplinkBinder, UplinkSpec};

        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let receiver =
            ReceiverEndpoint::parse("127.0.0.1", peer.local_addr().unwrap().port(), Some("::1"))
                .unwrap();
        let old = UplinkSpec::unmapped("127.0.0.1".parse().unwrap());
        let new = UplinkSpec::unmapped("127.0.0.2".parse().unwrap());
        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let mut io = ConnIoMap::new();
        let mut conns =
            connections::dial_links(std::slice::from_ref(&old), &[], receiver, &binder, &mut io)
                .await;
        let original = conns[0].conn_id;
        let old_key = key(original, &io[&original]);
        let original_socket = io[&original].socket.clone();
        let now = now_ms();
        let mut pair = PairRegistration {
            window: BondWindow::Initial(now),
            ..Default::default()
        };
        let mut reg = SrtlaRegistrationManager::new();
        let pkt = reg.build_reg1_for(original, now);
        let mut half = [0; SRTLA_ID_LEN / 2];
        half.copy_from_slice(&pkt[2..2 + SRTLA_ID_LEN / 2]);
        let inbox = PairInbox::default();
        assert!(
            inbox
                .lock()
                .send(old_key, Request::Reg1(half), now, now + 4000, || Ok(()))
                .unwrap()
        );
        conns[0].on_registered(now); // No current pair proof.
        assert!(
            pair.settle_at(&inbox, &mut conns, &io, &mut reg, WAKE, || now)
                .is_err()
        );
        assert_eq!(pair.take_handoff_cut(), Some(now));
        assert_eq!(reg.pending_reg2_conn(), Some(original));

        let resolver = StubResolver::new(vec![]);
        let mut tracker = SequenceTracker::new();
        // A same-key/reorder/weight-only proposal must not change the old
        // pool, and a new key behind an order veto must not appear either.
        let mut weight = old.clone();
        weight.weight = 3;
        let unbindable = UplinkSpec::unmapped("192.0.2.91".parse().unwrap());
        for (rows, fence) in [
            (vec![weight], true),
            (vec![], true),
            (vec![new.clone(), unbindable], true),
            (vec![old.clone(), new.clone()], false),
        ] {
            assert!(
                connections::apply_reload(
                    &mut conns,
                    &mut io,
                    &rows,
                    receiver,
                    &mut None,
                    &mut tracker,
                    &binder,
                    &*resolver,
                    &mut reg,
                    false,
                    || fence,
                    |_, _, _, new| if new {
                        Ok(true)
                    } else {
                        Err(anyhow::anyhow!("not a new path"))
                    },
                )
                .await
                .ok()
                .flatten()
                .is_none()
            );
            assert_eq!(io.len(), 1);
            assert_eq!(conns[0].link_weight, 1);
            assert_eq!(reg.pending_reg2_conn(), Some(original));
        }
        let commit = connections::apply_reload(
            &mut conns,
            &mut io,
            &[old, new],
            receiver,
            &mut None,
            &mut tracker,
            &binder,
            &*resolver,
            &mut reg,
            false,
            || true,
            |_, _, _, new| Ok(new),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(commit.handoff);
        assert!(commit.retired.is_empty());
        assert!(Arc::ptr_eq(&original_socket, &io[&original].socket));
        pair.reload_installed(
            &inbox,
            &mut conns,
            &io,
            &mut reg,
            &mut tracker,
            &commit.installed,
            true,
            WAKE.receive_ms,
        );
        assert!(!conns[0].connected);
        assert!(!inbox.lock().pending(old_key));
        assert_eq!(reg.pending_reg2_conn(), Some(conns[1].conn_id));
        let mut frame = [0; SRTLA_TYPE_REG2_LEN];
        let (_, source) = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            peer.recv_from(&mut frame),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(source.ip(), conns[1].local_ip);
        assert_eq!(ControlPacket::packet_type(&frame), Some(SRTLA_TYPE_REG1));
        assert_eq!(resolver.calls(), 0);

        let cutoff = pair.window.deadline(WAKE.receive_ms).unwrap();
        assert_ne!(cutoff, now);
        assert!(
            pair.settle_at(&inbox, &mut conns, &io, &mut reg, WAKE, || cutoff - 1)
                .is_ok()
        );
        assert!(
            pair.settle_at(&inbox, &mut conns, &io, &mut reg, WAKE, || cutoff)
                .is_err()
        );
        assert_eq!(pair.take_handoff_cut(), None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn handoff_only_renews_after_a_timely_reg3_on_the_installed_generation() {
        use super::super::connections;
        use super::super::receiver::ReceiverEndpoint;
        use super::super::sequence::SequenceTracker;
        use crate::bind_map::{IfaceName, LinkId};
        use crate::net::{StubResolver, UplinkBinder, UplinkSpec};

        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let receiver =
            ReceiverEndpoint::parse("127.0.0.1", peer.local_addr().unwrap().port(), Some("::1"))
                .unwrap();
        let row = |ip: &str| UplinkSpec {
            ip: ip.parse().unwrap(),
            iface: Some(IfaceName::parse("lo").unwrap()),
            link_id: Some(LinkId::parse("moving").unwrap()),
            weight: 1,
        };
        for at_deadline in [true, false] {
            let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
            let mut io = ConnIoMap::new();
            let mut conns =
                connections::dial_links(&[row("127.0.0.1")], &[], receiver, &binder, &mut io).await;
            let id = conns[0].conn_id;
            let old = key(id, &io[&id]);
            let cutoff = now_ms();
            let mut pair = PairRegistration {
                window: BondWindow::Initial(cutoff),
                has_group: true,
                ..Default::default()
            };
            let inbox = PairInbox::default();
            let mut reg = SrtlaRegistrationManager::new();
            assert!(
                pair.settle_at(&inbox, &mut conns, &io, &mut reg, WAKE, || cutoff)
                    .is_err()
            );
            assert_eq!(pair.take_handoff_cut(), Some(cutoff));
            // A response on the previous generation, published after the cut
            // was settled, must not become a receipt in the admitted window.
            reg.build_reg2(id);
            let epoch = {
                let mut slots = inbox.lock();
                assert!(
                    slots
                        .send(
                            old,
                            Request::Group(reg.srtla_id),
                            cutoff,
                            cutoff + 5_000,
                            || Ok(())
                        )
                        .unwrap()
                );
                slots.epoch(old)
            };
            let mut tracker = SequenceTracker::new();
            let commit = connections::apply_reload(
                &mut conns,
                &mut io,
                &[row("127.0.0.2")],
                receiver,
                &mut None,
                &mut tracker,
                &binder,
                &*StubResolver::new(vec![]),
                &mut reg,
                true,
                || true,
                |_, _, _, new| Ok(new),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(commit.handoff);
            assert_eq!(conns[0].conn_id, id);
            let new = key(id, &io[&id]);
            assert_ne!(old, new);
            pair.reload_installed(
                &inbox,
                &mut conns,
                &io,
                &mut reg,
                &mut tracker,
                &commit.installed,
                true,
                WAKE.receive_ms,
            );
            let mut frame = [0; SRTLA_TYPE_REG2_LEN];
            let (size, from) = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                peer.recv_from(&mut frame),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(size, frame.len());
            assert_eq!(frame, RegPacket::reg2(&reg.srtla_id));
            assert_eq!(from, io[&id].socket.get_ref().local_addr().unwrap());
            let until = pair.window.deadline(WAKE.receive_ms).unwrap();
            let published = if at_deadline { until } else { now_ms() };
            let reply = SRTLA_TYPE_REG3.to_be_bytes();
            {
                let mut slots = inbox.lock();
                assert!(!slots.publish(old, epoch, SRTLA_TYPE_REG3, &reply, || published));
                let armed = slots.epoch(new);
                assert!(armed.is_some());
                let accepted = slots.publish(new, armed, SRTLA_TYPE_REG3, &reply, || published);
                assert_eq!(accepted, !at_deadline);
            }
            let settled = pair.settle_at(&inbox, &mut conns, &io, &mut reg, WAKE, || until);
            assert_eq!(settled.is_ok(), !at_deadline);
            assert_eq!(conns[0].connected, !at_deadline);
            if !at_deadline {
                let renewed = published + WAKE.receive_ms + GLOBAL_TIMEOUT_MS;
                assert_eq!(pair.window.deadline(WAKE.receive_ms), Some(renewed));
                assert!(
                    pair.settle_at(&inbox, &mut conns, &io, &mut reg, WAKE, || renewed)
                        .is_err()
                );
                assert_eq!(pair.take_handoff_cut(), Some(renewed));
            } else {
                assert_eq!(pair.take_handoff_cut(), None);
            }
        }
    }

    #[tokio::test]
    async fn ordinary_install_leaves_a_surviving_group_grant_in_flight() {
        use super::super::connections;
        use super::super::receiver::ReceiverEndpoint;
        use super::super::sequence::SequenceTracker;
        use crate::net::{StubResolver, UplinkBinder, UplinkSpec};

        let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, Some("::1")).unwrap();
        let old = UplinkSpec::unmapped("127.0.0.1".parse().unwrap());
        let new = UplinkSpec::unmapped("127.0.0.2".parse().unwrap());
        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let mut io = ConnIoMap::new();
        let mut conns =
            connections::dial_links(std::slice::from_ref(&old), &[], receiver, &binder, &mut io)
                .await;
        let id = conns[0].conn_id;
        let generation = key(id, &io[&id]);
        let mut pair = PairRegistration {
            has_group: true,
            ..Default::default()
        };
        let mut reg = SrtlaRegistrationManager::new();
        let inbox = PairInbox::default();
        pair.retry_on_rebuilt(&inbox, &conns[0], &io[&id], &mut reg, WAKE.receive_ms);
        let epoch = inbox.lock().epoch(generation).unwrap();
        let mut tracker = SequenceTracker::new();
        let commit = connections::apply_reload(
            &mut conns,
            &mut io,
            &[new, old],
            receiver,
            &mut None,
            &mut tracker,
            &binder,
            &*StubResolver::new(vec![]),
            &mut reg,
            false,
            || true,
            |_, _, _, _| Ok(false),
        )
        .await
        .unwrap()
        .unwrap();
        pair.reload_installed(
            &inbox,
            &mut conns,
            &io,
            &mut reg,
            &mut tracker,
            &commit.installed,
            false,
            WAKE.receive_ms,
        );
        let joined = conns[0].conn_id;
        assert_ne!(id, joined);
        assert_eq!(key(id, &io[&id]), generation);
        let frame = SRTLA_TYPE_REG3.to_be_bytes();
        {
            let mut slots = inbox.lock();
            assert_eq!(slots.epoch(generation), Some(epoch));
            assert!(slots.pending(key(joined, &io[&joined])));
            assert!(slots.publish(generation, Some(epoch), SRTLA_TYPE_REG3, &frame, now_ms));
        }
        pair.settle(&inbox, &mut conns, &io, &mut reg, WAKE)
            .unwrap();
        assert!(conns[1].connected);
        assert!(!conns[0].connected);
        assert!(inbox.lock().pending(key(joined, &io[&joined])));
    }
}

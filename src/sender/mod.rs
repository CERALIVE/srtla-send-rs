mod client_dedup;
mod client_pin;
mod connections;
mod egress_tick;
mod housekeeping;
mod links;
mod no_link_log;
mod packet_handler;
mod pair_receipts;
mod pair_registration;
mod receiver;
mod rehome;
mod reload;
pub(crate) use reload::{normalise_link_weights, parse_ip_line};
mod sequence;
mod status;
mod uplink;
mod uplink_recv;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
pub(crate) use client_dedup::ClientDedup;
use client_pin::ClientPin;
use connections::dial_links;
// Re-export connection management functions for tests
pub use connections::{
    PendingConnectionChanges, apply_connection_changes, create_connections_from_ips,
    create_connections_from_links, recover_connection, specs_from_effective_links, specs_from_ips,
};
// Re-export public items used by tests
pub use housekeeping::GLOBAL_TIMEOUT_MS;
// ADR-003: where the uplink set comes from (legacy ips file, or the bind-map
// pair read).
#[allow(unused_imports)]
pub use links::{LinkSource, SenderPaths, read_bind_map};
use no_link_log::NoLinkLog;
// Re-exported so the ported DATA-padding test drives the same production flush
// path the send loop uses, not a mirrored copy.
#[cfg(test)]
pub(crate) use packet_handler::flush_all_batches;
// Re-exported so the ACK/NAK forward dedup tests drive the real receive path.
#[cfg(test)]
pub(crate) use packet_handler::handle_uplink_packet;
// Re-exported for the NAK-attribution conformance tests so they drive the real
// production path rather than a mirrored copy.
#[cfg(test)]
pub(crate) use packet_handler::{
    apply_link_feedback, attribute_nak, choose_link, note_srt_session_start,
    process_connection_events,
};
use packet_handler::{
    drain_packet_queue, flush_all_batches_at, handle_srt_datagram, handle_uplink_packet_at,
};
pub use receiver::{ReceiverEndpoint, ReceiverEndpointError, ReceiverPair};
pub use rehome::{REHOME_MIN_INTERVAL_MS, RehomeGate};
pub use sequence::{SEQ_TRACKING_SIZE, SEQUENCE_TRACKING_MAX_AGE_MS, SequenceTracker};
use smallvec::SmallVec;
use srtla_core::registration::SrtlaRegistrationManager;
use status::log_connection_status;
use tokio::net::UdpSocket;
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{self, Duration, Instant};
use tracing::{debug, info, warn};
// `ConnIo` is constructed only by tests (production builds it inside
// `connections::connect_uplink`); re-export it just for the test surface.
#[cfg(any(test, feature = "test-internals"))]
pub use uplink::ConnIo;
pub use uplink::ConnIoMap;
#[cfg(test)]
pub(crate) use uplink::UplinkPacket;
use uplink::{ConnectionId, ReaderHandle, create_uplink_channel, sync_readers};
// Re-exported so the handshake-sniffing tests drive the real receive path.
#[cfg(test)]
pub(crate) use uplink_recv::process_uplink_packet;

use crate::config::DynamicConfig;
pub use crate::net::ReceiverResolver;
// Scripted resolver seam for tests that drive the re-home trigger policy.
#[cfg(any(test, feature = "test-internals"))]
pub use crate::net::StubResolver;
use crate::net::resolve_remote_all;
use crate::stats::SharedStats;

pub const HOUSEKEEPING_INTERVAL_MS: u64 = 1000;
const STATUS_LOG_INTERVAL_MS: u64 = 30_000;

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn mapped_startup_publishes_only_after_bind_selection() {
    use std::sync::Mutex;

    use crate::net::{SourceIpBinder, UplinkBinder};

    struct ObserveBinds {
        stats: SharedStats,
        states: Arc<Mutex<Vec<&'static str>>>,
    }
    impl UplinkBinder for ObserveBinds {
        fn bind(&self, socket: &socket2::Socket, ip: IpAddr) -> anyhow::Result<()> {
            let mut states = self.states.lock().unwrap();
            states.push(self.stats.get().bind_map.bind_map_status.state);
            anyhow::ensure!(states.len() != 2, "scripted startup bind failure");
            SourceIpBinder.bind(socket, ip)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    let sidecar = dir.path().join("map");
    std::fs::write(&ips, "127.0.0.1\n127.0.0.2\n").unwrap();
    std::fs::write(&sidecar, "{").unwrap();
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = peer.local_addr().unwrap().port();
    let shared = SharedStats::new();
    let states = Arc::new(Mutex::new(Vec::new()));
    let binder = Arc::new(ObserveBinds {
        stats: shared.clone(),
        states: states.clone(),
    });
    let observed = shared.clone();
    let snapshot = {
        let sender = run_sender_with_receiver(
            0,
            "127.0.0.1".parse().unwrap(),
            ReceiverEndpoint::parse("127.0.0.1", port, Some("::1")).unwrap(),
            ips.to_str().unwrap(),
            sidecar.to_str(),
            DynamicConfig::new(),
            shared,
            srtla_core::priority::CriticalWindow::new(),
            crate::subscriptions::SubscriptionHub::new(),
            binder,
            ShutdownHooks::new(),
        );
        tokio::pin!(sender);
        let mut packet = [0; 300];
        let (_, from) = tokio::select! {
            result = &mut sender => panic!("sender returned before its first probe: {result:?}"),
            probe = time::timeout(Duration::from_secs(3), peer.recv_from(&mut packet)) => {
                probe.unwrap().unwrap()
            }
        };
        assert_eq!(from.ip(), std::net::Ipv4Addr::LOCALHOST);
        observed.get()
    };
    assert_eq!(*states.lock().unwrap(), ["absent", "absent"]);
    assert_eq!(snapshot.bind_map.bind_map_status.state, "degraded");
    assert_eq!(snapshot.total_links, 1);
    assert_eq!(snapshot.links[0].ip, std::net::Ipv4Addr::LOCALHOST);
}

/// Cleanup callbacks run exactly once when the sender returns.
///
/// The sender drains and runs every registered hook on its way out — on
/// SIGTERM/SIGINT, when the uplink packet channel closes, or on any early
/// return/error — so a caller can guarantee that a resource it created for the
/// run is released with the run. Hooks run in registration order, synchronously,
/// and at most once: [`run`](Self::run) drains the set, and [`Drop`] routes
/// through the same drain as a safety net for the error paths.
///
/// This is the registration point the `--stats-file` sink (a later port) uses
/// to unlink its telemetry file and `.tmp` sibling, so no stale snapshot
/// outlives the process even if the run ends by returning `Err`.
///
/// Hooks are infallible and take no arguments; handle a cleanup step's own
/// error inside the hook (e.g. ignore a failed `remove_file`). A panicking hook
/// is a bug — it will abort during unwinding.
#[derive(Default)]
pub struct ShutdownHooks {
    hooks: Vec<Box<dyn FnOnce() + Send>>,
}

impl ShutdownHooks {
    /// An empty hook set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a cleanup callback to run on shutdown. Later registrations run
    /// later.
    pub fn register(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.hooks.push(Box::new(hook));
    }

    /// Run every registered hook in registration order, exactly once.
    pub fn run(&mut self) {
        for hook in self.hooks.drain(..) {
            hook();
        }
    }
}

impl Drop for ShutdownHooks {
    fn drop(&mut self) {
        self.run();
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_sender_with_config(
    local_srt_port: u16,
    listen_addr: IpAddr,
    receiver_host: &str,
    receiver_port: u16,
    ips_file: &str,
    bind_map: Option<&str>,
    config: DynamicConfig,
    shared_stats: SharedStats,
    critical_window: srtla_core::priority::CriticalWindow,
    subscription_hub: crate::subscriptions::SubscriptionHub,
    binder: std::sync::Arc<dyn crate::net::UplinkBinder>,
    on_shutdown: ShutdownHooks,
) -> Result<()> {
    run_sender_with_receiver(
        local_srt_port,
        listen_addr,
        ReceiverEndpoint::Legacy {
            host: receiver_host,
            port: receiver_port,
        },
        ips_file,
        bind_map,
        config,
        shared_stats,
        critical_window,
        subscription_hub,
        binder,
        on_shutdown,
    )
    .await
}

/// Run the canonical sender loop with an already parsed receiver.
#[allow(clippy::too_many_arguments)]
pub async fn run_sender_with_receiver(
    local_srt_port: u16,
    listen_addr: IpAddr,
    receiver: ReceiverEndpoint<'_>,
    ips_file: &str,
    bind_map: Option<&str>,
    config: DynamicConfig,
    shared_stats: SharedStats,
    critical_window: srtla_core::priority::CriticalWindow,
    subscription_hub: crate::subscriptions::SubscriptionHub,
    binder: Arc<dyn crate::net::UplinkBinder>,
    mut on_shutdown: ShutdownHooks,
) -> Result<()> {
    let (receiver_host, receiver_port) = receiver.host_port();
    let legacy_host = receiver.legacy_host();
    info!(
        "starting srtla_send: local_srt_port={}, receiver={}:{}, ips_file={}, mode={}",
        local_srt_port,
        receiver_host,
        receiver_port,
        ips_file,
        config.mode()
    );
    // Install the signal handlers before anything that can take time. Until a
    // handler exists the default action applies, so a SIGHUP or SIGTERM from the
    // supervisor during startup (the IP-list read, the receiver lookup, the
    // uplink dials) would kill the process; registered here, it waits for the
    // main loop instead. SIGTERM/SIGINT drive a graceful `Ok(())` return so the
    // process exits 0 well inside CeraUI's 10s SIGKILL window and any registered
    // shutdown hooks (the `--stats-file` unlink, a later port) run instead of
    // being skipped by an abrupt default-action kill.
    #[cfg(unix)]
    let mut sighup = signal(SignalKind::hangup())?;
    #[cfg(unix)]
    let mut sigterm = signal(SignalKind::terminate())?;
    #[cfg(unix)]
    let mut sigint = signal(SignalKind::interrupt())?;
    // A slow startup step (the IP-list read, the receiver lookup) must not hold
    // SIGTERM/SIGINT past CeraUI's 10 s window: each step is raced against
    // them. The uplinks' local socket setup does not yield, so it finishes first.
    #[cfg(unix)]
    macro_rules! unless_shutdown {
        ($step:expr) => {
            tokio::select! {
                value = $step => value,
                _ = sigterm.recv() => {
                    info!("received SIGTERM during startup - shutting down");
                    on_shutdown.run();
                    return Ok(());
                }
                _ = sigint.recv() => {
                    info!("received SIGINT during startup - shutting down");
                    on_shutdown.run();
                    return Ok(());
                }
            }
        };
    }
    #[cfg(not(unix))]
    macro_rules! unless_shutdown {
        ($step:expr) => {
            $step.await
        };
    }

    // Bind the local SRT listener FIRST, ahead of reading the ips file and
    // dialing any uplink. An encoder is typically pointed at this port the
    // moment the process is spawned, with no readiness handshake, so every
    // await before the bind is a window where that connect finds a closed port.
    // Uplink setup is the worst offender: it resolves the receiver hostname once
    // and then dials each bonded link, so with a hostname receiver the window
    // spans an uncached DNS lookup. Binding a UDP port needs nothing from the
    // uplinks, so it belongs up here.
    //
    // It also removes a rare startup failure: an uplink's ephemeral source port
    // landing on `local_srt_port` used to make this wildcard bind fail with
    // AddrInUse.
    let listen = SocketAddr::new(listen_addr, local_srt_port);
    let local_listener = UdpSocket::bind(listen)
        .await
        .context("bind local SRT UDP listener")?;
    // The bound address: asked for port 0, the OS picks a free port at bind time.
    let bound = local_listener
        .local_addr()
        .context("read the local SRT listener address")?;
    info!("listening for SRT on {bound}");
    if listen_addr.is_unspecified() {
        info!(
            "the SRT listener accepts any interface; only the client pin guards it (use \
             --listen-addr 127.0.0.1 for an encoder on this device)"
        );
    }

    // Where the uplink set comes from. Without `--bind-map` this reads the ips
    // file exactly as it always has and every spec is unmapped, so the bind-map
    // module is never entered at all.
    let mut link_source = LinkSource::new(&SenderPaths { ips_file, bind_map });

    // A missing / empty / all-invalid ips file at startup is NOT fatal: bind no
    // uplinks, start with an EMPTY pool, and wait for a SIGHUP reload. CeraUI
    // writes the IP file and signals the sender only once interfaces appear, so
    // exiting here would crash-loop the device before the first modem is up.
    let startup = match unless_shutdown!(link_source.prepare_startup()) {
        Ok(startup) => startup,
        Err(e) => {
            warn!("ips file unreadable at startup ({e:#}); starting with an empty uplink pool");
            links::ResolvedLinks::default()
        }
    };
    let links = &startup.links;
    debug!(
        "uplinks loaded: {}",
        links
            .iter()
            .map(|spec| spec.origin())
            .collect::<SmallVec<_, 4>>()
            .join(", ")
    );
    if links.is_empty() {
        warn!("no valid source IPs at startup; waiting for SIGHUP reload");
    }

    // Shell-owned I/O half of every connection, keyed by conn_id (never by
    // index — so no lockstep with the connections vec through add/remove).
    let mut conn_io: ConnIoMap = std::collections::HashMap::new();
    // One answer for the whole bond, so every uplink in a family dials the same
    // receiver instance. A failed lookup is not fatal, for the same reason an
    // empty ips file is not: no uplink is dialed, and the next SIGHUP reload
    // looks the receiver up again.
    let answers = match receiver {
        ReceiverEndpoint::Legacy { host, port } if !links.is_empty() => {
            match unless_shutdown!(resolve_remote_all(host, port)) {
                Ok(answers) => answers,
                Err(e) => {
                    warn!(
                        "could not resolve receiver {receiver_host} at startup ({e:#}); no uplink \
                         dialed, waiting for SIGHUP reload"
                    );
                    SmallVec::new()
                }
            }
        }
        ReceiverEndpoint::Legacy { .. } | ReceiverEndpoint::Pair(_) => SmallVec::new(),
    };
    let mut connections =
        unless_shutdown!(dial_links(links, &answers, receiver, &binder, &mut conn_io));
    if matches!(receiver, ReceiverEndpoint::Pair(_)) && !links.is_empty() && connections.is_empty()
    {
        return Err(ReceiverEndpointError::NoUsableLinks.into());
    }
    if link_source.is_mapped() {
        link_source.commit(startup, installed_specs(&connections, &conn_io));
    }
    if link_source.is_mapped() || matches!(receiver, ReceiverEndpoint::Pair(_)) {
        shared_stats.publish(
            &connections,
            &config.snapshot(),
            None,
            None,
            |conn| link_publication(conn, &conn_io),
            Some(link_source.report()),
        );
    }
    connections
        .iter()
        .for_each(connections::log_installed_uplink);

    let mut reg = SrtlaRegistrationManager::new();
    let (mut packet_tx, mut packet_rx) = create_uplink_channel();
    let mut pair_registration = match receiver {
        ReceiverEndpoint::Legacy { .. } => None,
        ReceiverEndpoint::Pair(_) => {
            packet_tx.pair = Some(Arc::new(pair_receipts::PairInbox::default()));
            Some(pair_registration::PairRegistration::default())
        }
    };

    // Probing bootstraps the connection group. With an empty pool there is
    // nothing to probe, so it stays NotStarted and is restarted once a SIGHUP
    // reload populates the pool (see the queued-changes block in the main loop).
    if let Some(pair) = &mut pair_registration {
        pair.start_pool(
            packet_tx.pair.as_deref(),
            &mut connections,
            &conn_io,
            &mut reg,
        )
        .await;
    } else if !connections.is_empty() {
        let probes = reg.start_probing(&mut connections, srtla_core::utils::now_ms());
        for (conn_id, pkt) in probes {
            if let Some(io) = conn_io.get(&conn_id) {
                let _ = io.send_control_padded(&pkt).await;
            }
        }
    }

    let mut reader_handles: HashMap<ConnectionId, ReaderHandle> = HashMap::new();
    sync_readers(&connections, &conn_io, &mut reader_handles, &packet_tx);

    // Create instant ACK forwarding channel (sends client addr with packet)
    let (instant_tx, mut instant_rx) =
        tokio::sync::mpsc::unbounded_channel::<(SocketAddr, SmallVec<u8, 64>)>();

    // Wrap local_listener in Arc for sharing
    let local_listener = Arc::new(local_listener);

    // Spawn instant forwarding task
    {
        let local_listener_clone = local_listener.clone();
        tokio::spawn(async move {
            while let Some((client_addr, ack_packet)) = instant_rx.recv().await {
                let _ = local_listener_clone.send_to(&ack_packet, client_addr).await;
            }
        });
    }

    let mut local_recv_buf = crate::net::RecvMmsgBuffer::new();
    let mut housekeeping_timer = time::interval_at(
        Instant::now() + Duration::from_millis(HOUSEKEEPING_INTERVAL_MS),
        Duration::from_millis(HOUSEKEEPING_INTERVAL_MS),
    );
    housekeeping_timer.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

    // Batch flush timer (15ms interval like Moblin), armed only while at least
    // one connection has queued packets or pending NAKs.
    const BATCH_FLUSH_INTERVAL_MS: u64 = 15;
    let batch_flush_sleep = time::sleep(Duration::from_millis(BATCH_FLUSH_INTERVAL_MS));
    tokio::pin!(batch_flush_sleep);
    let mut batch_flush_armed = false;

    let mut status_elapsed_ms: u64 = 0;
    let mut client_pin = ClientPin::new();
    let mut last_session_isn: Option<u32> = None;
    let mut no_link_log = NoLinkLog::default();
    // Zero-allocation ring buffer for sequence tracking
    let mut seq_tracker = SequenceTracker::new();
    let mut client_dedup = ClientDedup::new();
    let mut last_selected_idx: Option<usize> = None;
    let mut all_failed_at: Option<u64> = None;
    // Whole-bond re-home: only ever consulted once every uplink has been down
    // past the all-failed window, and only then to follow the receiver hostname
    // to a genuinely new address. `--no-rehome` turns it off entirely.
    let mut rehome = RehomeGate::new(config.rehome_on_failure());
    let receiver_resolver = crate::net::DnsResolver;
    #[cfg(unix)]
    let mut pending_changes: Option<(u64, SmallVec<crate::net::UplinkSpec, 4>)> = None;
    // Weak-link classifier. Its per-link `weak` verdict is consumed by
    // Enhanced selection as an admission gate.
    let mut weak_link_filter = srtla_core::selection::classifier::WeakLinkFilter::new();
    // Per-link CC soft-cap controller. `cc_target_bps` feeds the soft-cap
    // multiplier and in-flight cap; `loss_degraded` feeds the loss gate.
    let mut link_cc_controller = srtla_core::selection::link_cc::LinkCcController::new();

    // Answers from the off-loop ADR-003 pair read a SIGHUP spawns.
    #[cfg(unix)]
    let (bind_map_tx, mut bind_map_rx) = tokio::sync::mpsc::unbounded_channel::<QueuedMap>();
    #[cfg(unix)]
    let mut pending_map = None;

    // Main loop - run housekeeping frequently like C version
    // Run housekeeping once before entering the main event loop so we start in a clean state.
    {
        let classic = config.mode().is_classic();
        if let Err(err) = housekeeping::handle_housekeeping_with_pair(
            &mut connections,
            &mut conn_io,
            &mut reg,
            &mut seq_tracker,
            legacy_host,
            classic,
            srtla_core::utils::now_ms(),
            &mut all_failed_at,
            &mut reader_handles,
            &packet_tx,
            &mut rehome,
            pair_registration.as_mut(),
            config.snapshot().conn_timeout_ms,
        )
        .await
        {
            if pair_registration.is_some() {
                on_shutdown.run();
                return Err(err);
            }
            warn!("initial housekeeping failed: {err}");
        }
    }

    // Both service cuts use the same transaction. A terminal cut may drain
    // completed reads, but may not wait for one or publish diagnostics alone.
    macro_rules! reconcile_reload {
        ($receive_ms:expr, $expired:expr) => {
            'reconcile: {
                let mut admit = |connections: &mut [srtla_core::connection::SrtlaConnection],
                                 io: &ConnIoMap,
                                 reg: &mut SrtlaRegistrationManager,
                                 resolved_at,
                                 has_new_path| {
                    if let (Some(pair), Some(inbox)) = (&mut pair_registration, &packet_tx.pair) {
                        pair.admit_reload_at(
                            inbox,
                            connections,
                            io,
                            reg,
                            $receive_ms,
                            resolved_at,
                            has_new_path,
                            srtla_core::utils::now_ms,
                        )
                    } else {
                        Ok(false)
                    }
                };
                #[cfg(unix)]
                collect_reload_reads(&mut pending_map, &mut bind_map_rx);
                #[cfg(unix)]
                let mut mapped_candidate = pending_map.take().and_then(|queued| {
                    let at = queued.resolved_at;
                    link_source
                        .prepare_reload(queued.order, queued.read)
                        .map(|candidate| (at, candidate))
                });
                #[cfg(not(unix))]
                let mut mapped_candidate: Option<(u64, links::ResolvedLinks)> = None;
                #[cfg(unix)]
                let queued = if let Some((at, candidate)) = &mapped_candidate {
                    Some((*at, candidate.links.clone()))
                } else if !link_source.is_mapped() {
                    pending_changes.take()
                } else {
                    None
                };
                #[cfg(not(unix))]
                let queued: Option<(u64, SmallVec<crate::net::UplinkSpec, 4>)> = None;
                if let Some((resolved_at, new_links)) = queued {
                    #[cfg(unix)]
                    let mut current_order = || {
                        reload_still_current(
                            link_source.reload_order(),
                            &mut pending_map,
                            &mut bind_map_rx,
                        )
                    };
                    #[cfg(not(unix))]
                    let current_order = || true;
                    if link_source.is_mapped() && new_links.is_empty() {
                        let current = current_order();
                        if let Err(err) =
                            admit(&mut connections, &conn_io, &mut reg, resolved_at, false)
                        {
                            break 'reconcile Err(err);
                        }
                        if current && let Some((_, candidate)) = mapped_candidate.take() {
                            link_source.publish_diagnostics(candidate);
                        }
                        break 'reconcile Ok(false);
                    }
                    shared_stats.bank_session_bytes(&connections);
                    let result = connections::apply_reload(
                        &mut connections,
                        &mut conn_io,
                        &new_links,
                        receiver,
                        &mut last_selected_idx,
                        &mut seq_tracker,
                        &binder,
                        &receiver_resolver,
                        &mut reg,
                        link_source.is_mapped(),
                        current_order,
                        |connections, io, reg, new| admit(connections, io, reg, resolved_at, new),
                    )
                    .await;
                    if let Ok(Some(result)) = result {
                        if let Some((_, candidate)) = mapped_candidate.take() {
                            link_source.commit(candidate, installed_specs(&connections, &conn_io));
                        }
                        for id in result.retired {
                            if let Some(reader) = reader_handles.remove(&id) {
                                reader.handle.abort();
                            }
                            weak_link_filter.forget_path(id);
                            link_cc_controller.forget_path(id);
                        }
                        info!("connection changes applied successfully");
                        sync_readers(&connections, &conn_io, &mut reader_handles, &packet_tx);
                        if let (Some(pair), Some(inbox)) = (&mut pair_registration, &packet_tx.pair)
                        {
                            if !pair
                                .start_pool(Some(inbox), &mut connections, &conn_io, &mut reg)
                                .await
                            {
                                pair.reload_installed(
                                    inbox,
                                    &mut connections,
                                    &conn_io,
                                    &mut reg,
                                    &mut seq_tracker,
                                    &result.installed,
                                    result.handoff,
                                    $receive_ms,
                                );
                            }
                        } else if !connections.is_empty() {
                            let probes =
                                reg.start_probing(&mut connections, srtla_core::utils::now_ms());
                            for (conn_id, pkt) in probes {
                                if let Some(io) = conn_io.get(&conn_id) {
                                    let _ = io.send_control_padded(&pkt).await;
                                }
                            }
                        }
                        break 'reconcile Ok(true);
                    } else if let Err(err) = result {
                        break 'reconcile Err(err);
                    }
                } else if !$expired {
                    break 'reconcile Ok(false);
                }
                admit(&mut connections, &conn_io, &mut reg, 0, false).map(|_| false)
            }
        };
    }

    // Use a macro to avoid duplicating the event loop for Unix/non-Unix
    // The only difference is SIGHUP handling on Unix
    macro_rules! event_loop {
        ($($sighup_branch:tt)*) => {
            loop {
                let needs_batch_timer = connections.iter().any(|c| c.needs_flush_timer());
                if needs_batch_timer && !batch_flush_armed {
                    batch_flush_sleep
                        .as_mut()
                        .reset(Instant::now() + Duration::from_millis(BATCH_FLUSH_INTERVAL_MS));
                    batch_flush_armed = true;
                } else if !needs_batch_timer && batch_flush_armed {
                    batch_flush_armed = false;
                }

                tokio::select! {
                    _ = pair_registration::wake(&packet_tx), if pair_registration.is_some() => {
                        let cut = pair_registration::Cut {
                            tick: false,
                            receive_ms: config.snapshot().conn_timeout_ms,
                        };
                        if let (Some(pair), Some(inbox)) = (&mut pair_registration, &packet_tx.pair)
                            && pair.settle(inbox, &mut connections, &conn_io, &mut reg, cut).is_err()
                        {
                            if let Err(err) = reconcile_reload!(cut.receive_ms, true) {
                                on_shutdown.run();
                                return Err(err);
                            }
                            shared_stats.publish(
                                &connections, &config.snapshot(), None, None,
                                |conn| link_publication(conn, &conn_io), Some(link_source.report()),
                            );
                        }
                    }
                    res = crate::net::recv_udp_batch(&local_listener, &mut local_recv_buf) => {
                        match res {
                            Ok(count) if count > 0 => {
                                let config_snap = config.snapshot();
                                for (src, pkt) in local_recv_buf.iter() {
                                    let Some(src) = src else {
                                        continue;
                                    };
                                    let packet_time_ms = srtla_core::utils::now_ms();
                                    handle_srt_datagram(
                                        pkt,
                                        src,
                                        &mut connections,
                                        &mut conn_io,
                                        &mut last_selected_idx,
                                        &mut seq_tracker,
                                        &mut client_pin,
                                        &mut no_link_log,
                                        &mut last_session_isn,
                                        reg.has_connected,
                                        &config_snap,
                                        &critical_window,
                                        packet_time_ms,
                                    )
                                    .await;
                                }
                                drain_packet_queue(
                                    &mut packet_rx,
                                    &mut connections,
                                    &conn_io,
                                    &mut reg,
                                    &instant_tx,
                                    &mut client_dedup,
                                    client_pin.addr(),
                                    &local_listener,
                                    &seq_tracker,
                                    &config_snap,
                                    &config,
                                )
                                .await;
                            }
                            Ok(_) => {}
                            Err(e) => warn!("error reading local SRT: {}", e),
                        }
                    }
                    packet = packet_rx.recv() => {
                        let config_snap = config.snapshot();
                        if let Some(packet) = packet {
                            let now_ms = srtla_core::utils::now_ms();
                            handle_uplink_packet_at(
                                packet,
                                &mut connections,
                                &conn_io,
                                &mut reg,
                                &instant_tx,
                                &mut client_dedup,
                                client_pin.addr(),
                                &local_listener,
                                &seq_tracker,
                                &config_snap,
                                &config,
                                now_ms,
                            ).await;
                            drain_packet_queue(
                                &mut packet_rx,
                                &mut connections,
                                &conn_io,
                                &mut reg,
                                &instant_tx,
                                &mut client_dedup,
                                client_pin.addr(),
                                &local_listener,
                                &seq_tracker,
                                &config_snap,
                                &config,
                            ).await;
                        } else {
                            on_shutdown.run();
                            return Ok(());
                        }
                    }
                    _ = housekeeping_timer.tick() => {
                        let classic = config.mode().is_classic();
                        let tick_now_ms = srtla_core::utils::now_ms();
                        let receive_ms = config.snapshot().conn_timeout_ms;
                        let settlement = housekeeping::handle_housekeeping_with_pair(
                            &mut connections,
                            &mut conn_io,
                            &mut reg,
                            &mut seq_tracker,
                            legacy_host,
                            classic,
                            tick_now_ms,
                            &mut all_failed_at,
                            &mut reader_handles,
                            &packet_tx,
                            &mut rehome,
                            pair_registration.as_mut(),
                            receive_ms,
                        ).await;
                        let expired = pair_registration.is_some() && settlement.is_err();
                        if pair_registration.is_none() && let Err(err) = settlement {
                            warn!("housekeeping failed: {err}");
                        }
                        if let Err(err) = reconcile_reload!(receive_ms, expired) {
                            on_shutdown.run();
                            return Err(err);
                        }

                        // Run the weak-link classifier and per-link CC
                        // controller, stamp results onto each connection
                        // for selection to consume, and surface via stats.
                        let housekeeping_snap = config.snapshot();
                        let classification = weak_link_filter
                            .classify(&connections, housekeeping_snap.negotiated_latency_ms);
                        let link_cc_snapshots = link_cc_controller
                            .tick_all(&connections, tick_now_ms);
                        for conn in connections.iter_mut() {
                            let entry = classification
                                .per_link
                                .iter()
                                .find(|e| e.conn_id == conn.conn_id);
                            let cc_snap = link_cc_snapshots.get(&conn.conn_id);
                            conn.apply_tick_signals(srtla_core::connection::TickSignals {
                                weak: entry.map(|e| e.weak).unwrap_or(false),
                                weak_for_delay: entry.is_some_and(|e| e.reason.is_delay()),
                                cc_backing_off: cc_snap
                                    .is_some_and(|s| s.state == srtla_core::selection::link_cc::CcState::BackingOff),
                                cc_target_bps: cc_snap.map(|s| s.target_bps).unwrap_or(0),
                                loss_degraded: cc_snap.map(|s| s.loss_degraded).unwrap_or(false),
                            });
                        }
                        shared_stats.publish(
                            &connections,
                            &housekeeping_snap,
                            Some(&classification),
                            Some(&link_cc_snapshots),
                            |conn| link_publication(conn, &conn_io),
                            Some(link_source.report()),
                        );

                        // Fan the fresh snapshot out to any `stats` subscribers
                        // on the async control socket; skip snapshot cloning
                        // and JSON serialization when nobody is subscribed.
                        if subscription_hub.has_subscribers() {
                            let snap = shared_stats.get();
                            subscription_hub.publish_serialize("stats", &snap).await;
                        }

                        status_elapsed_ms = status_elapsed_ms.saturating_add(HOUSEKEEPING_INTERVAL_MS);
                        if status_elapsed_ms >= STATUS_LOG_INTERVAL_MS {
                            log_connection_status(&connections, &conn_io, last_selected_idx, &config);
                            status_elapsed_ms = status_elapsed_ms.saturating_sub(STATUS_LOG_INTERVAL_MS);
                        }

                        sync_readers(&connections, &conn_io, &mut reader_handles, &packet_tx);
                        let config_snap = config.snapshot();
                        drain_packet_queue(
                            &mut packet_rx,
                            &mut connections,
                            &conn_io,
                            &mut reg,
                            &instant_tx,
                            &mut client_dedup,
                            client_pin.addr(),
                            &local_listener,
                            &seq_tracker,
                            &config_snap,
                            &config,
                        )
                        .await;
                    }
                    $($sighup_branch)*
                    _ = &mut batch_flush_sleep, if batch_flush_armed => {
                        batch_flush_armed = false;
                        let now = srtla_core::utils::now_ms();
                        flush_all_batches_at(&mut connections, &mut conn_io, &mut seq_tracker, now).await;
                        for c in connections.iter_mut() {
                            c.expire_pending_naks(now);
                        }
                    }
                }
            }
        };
    }

    #[cfg(unix)]
    event_loop! {
        _ = sighup.recv() => {
            info!("received SIGHUP - evaluating uplink IP reload from {}", ips_file);
            // With `--bind-map` the reload runs the ADR-003 pair protocol, whose
            // bounded hash-mismatch retry can take up to 2 s. Holding the event
            // loop for that long would stall packet forwarding, so the read goes
            // to a spawned task and answers back through `bind_map_rx`.
            if let Some(read) = link_source.begin_reload() {
                let tx = bind_map_tx.clone();
                tokio::spawn(async move {
                    let (order, read) = read.run().await;
                    let _ = tx.send(QueuedMap { order, read, resolved_at: srtla_core::utils::now_ms() });
                });
            } else {
                // Legacy reload guard: refuse a reload that resolves to zero
                // usable IPs (missing, empty, or all-garbage file) and keep the
                // current links up rather than queuing an empty list, which
                // would tear down every connection. Mirrors the C sender.
                match reload::analyze_ip_reload(ips_file) {
                    reload::IpReload::Apply { ips, weights, first_invalid_line } => {
                        if let Some(line) = first_invalid_line {
                            warn!(
                                "ips file has an invalid entry starting at line {line}; applying valid IPs only"
                            );
                        }
                        let links = specs_from_ips(&ips, &weights);
                        pending_changes = Some((srtla_core::utils::now_ms(), links));
                        info!(
                            "uplink IP changes queued for next processing cycle: {}",
                            describe_weights(&ips, &weights)
                        );
                    }
                    reload::IpReload::Refuse(reason) => {
                        warn!(
                            "refusing SIGHUP reload ({reason:?}); keeping current connections"
                        );
                    }

                }
            }
            let config_snap = config.snapshot();
            drain_packet_queue(
                &mut packet_rx,
                &mut connections,
                &conn_io,
                &mut reg,
                &instant_tx,
                &mut client_dedup,
                client_pin.addr(),
                &local_listener,
                &seq_tracker,
                &config_snap,
                &config,
            )
            .await;
        }
        Some(queued) = bind_map_rx.recv() => {
            queue_reload_read(&mut pending_map, queued);
        }
        _ = sigterm.recv() => {
            info!("received SIGTERM - shutting down");
            on_shutdown.run();
            return Ok(());
        }
        _ = sigint.recv() => {
            info!("received SIGINT - shutting down");
            on_shutdown.run();
            return Ok(());
        }
    }

    #[cfg(not(unix))]
    event_loop! {}
}

#[cfg(unix)]
struct QueuedMap {
    order: u64,
    read: links::PairReadResult,
    resolved_at: u64,
}

#[cfg(all(test, unix))]
impl QueuedMap {
    fn prepare(self, source: &mut LinkSource, cutoff: Option<u64>) -> Option<links::ResolvedLinks> {
        if cutoff.is_some_and(|until| self.resolved_at >= until) {
            return None;
        }
        source.prepare_reload(self.order, self.read)
    }
}

#[cfg(all(test, unix))]
#[test]
fn mapped_handoff_only_considers_reads_resolved_before_the_cut() {
    let mut source = LinkSource::new(&SenderPaths {
        ips_file: "ips",
        bind_map: Some("map"),
    });
    let queued = |resolved_at| QueuedMap {
        order: 1,
        resolved_at,
        read: Err(crate::bind_map::BindMapError::Unreadable {
            path: "ips".into(),
            detail: "fixture".into(),
        }),
    };
    assert!(queued(101).prepare(&mut source, Some(100)).is_none());
    assert!(queued(100).prepare(&mut source, Some(100)).is_none());
    assert_eq!(source.reload_order(), Some(0));
    assert!(queued(99).prepare(&mut source, Some(100)).is_some());
    assert_eq!(source.reload_order(), Some(1));
    assert!(queued(99).prepare(&mut source, Some(100)).is_none());
}

#[cfg(unix)]
fn queue_reload_read(pending: &mut Option<QueuedMap>, answer: QueuedMap) {
    if pending
        .as_ref()
        .is_none_or(|queued| queued.order < answer.order)
    {
        *pending = Some(answer);
    }
}

#[cfg(unix)]
fn collect_reload_reads(
    pending: &mut Option<QueuedMap>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<QueuedMap>,
) {
    while let Ok(answer) = rx.try_recv() {
        queue_reload_read(pending, answer);
    }
}

#[cfg(unix)]
fn reload_still_current(
    settled_order: Option<u64>,
    pending: &mut Option<QueuedMap>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<QueuedMap>,
) -> bool {
    collect_reload_reads(pending, rx);
    match (settled_order, pending) {
        (Some(order), Some(queued)) => queued.order <= order,
        _ => true,
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn queued_failed_read_vetoes_an_already_staged_pool() {
    use connections::apply_receiver_changes;
    use srtla_core::connection::SrtlaConnection;

    use crate::bind_map::BindMapError;
    use crate::net::{SourceIpBinder, UplinkBinder, UplinkSpec};

    let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, Some("::1")).unwrap();
    let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
    let mut io = ConnIoMap::new();
    let old = UplinkSpec::unmapped("127.0.0.1".parse().unwrap());
    let mut pool: SmallVec<SrtlaConnection, 4> =
        dial_links(&[old], &[], receiver, &binder, &mut io).await;
    let old_id = pool[0].conn_id;
    let old_socket = io[&old_id].socket.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut queued = None;
    let failure = || {
        Err(BindMapError::Unreadable {
            path: "ips".into(),
            detail: "scripted".into(),
        })
    };
    let mut checked = false;
    let (logs, _capture) = test_log::capture();
    let rejected = apply_receiver_changes(
        &mut pool,
        &mut io,
        &[UplinkSpec::unmapped("127.0.0.2".parse().unwrap())],
        receiver,
        &mut None,
        &mut SequenceTracker::new(),
        &binder,
        &*crate::net::StubResolver::new(vec![]),
        &mut SrtlaRegistrationManager::new(),
        true,
        || {
            // A newer failed read arrived while the old outcome was staging;
            // an even older completion arrives last.
            tx.send(QueuedMap {
                order: 3,
                read: failure(),
                resolved_at: 0,
            })
            .unwrap();
            tx.send(QueuedMap {
                order: 1,
                read: failure(),
                resolved_at: 0,
            })
            .unwrap();
            checked = true;
            reload_still_current(Some(2), &mut queued, &mut rx)
        },
    )
    .await;
    assert!(checked && rejected.is_none());
    assert_eq!(queued.unwrap().order, 3);
    assert_eq!(pool[0].conn_id, old_id);
    assert!(Arc::ptr_eq(&io[&old_id].socket, &old_socket));
    assert_eq!(io.len(), 1);
    let trace = logs.text();
    assert!(!trace.contains("added uplink"), "{trace}");
}

#[cfg(test)]
mod test_log;

#[cfg(all(test, target_os = "linux"))]
mod binding_stats_tests;

fn installed_specs(
    connections: &[srtla_core::connection::SrtlaConnection],
    conn_io: &ConnIoMap,
) -> SmallVec<crate::net::UplinkSpec, 4> {
    connections
        .iter()
        .filter_map(|conn| conn_io.get(&conn.conn_id).map(|io| io.spec.clone()))
        .collect()
}

/// Echo the identity and proof from the same installed I/O entry.
fn link_publication(
    conn: &srtla_core::connection::SrtlaConnection,
    conn_io: &ConnIoMap,
) -> crate::stats::LinkPublication {
    let Some(io) = conn_io.get(&conn.conn_id) else {
        return crate::stats::LinkPublication::default();
    };
    let identity = crate::stats::LinkIdentity {
        iface: io.spec.iface.as_ref().map(|i| i.as_str().to_string()),
        link_id: io.spec.link_id.as_ref().map(|i| i.as_str().to_string()),
    };
    let binding = if io.spec.ip == conn.local_ip
        && io.spec.link_id.is_some()
        && io.spec.iface.is_some()
        && io.spec.iface.as_ref() == io.egress.iface()
    {
        io.egress.proof().cloned()
    } else {
        None
    };
    crate::stats::LinkPublication { identity, binding }
}

pub async fn read_ip_list(path: &str) -> Result<SmallVec<IpAddr, 4>> {
    Ok(read_weighted_ip_list(path).await?.0)
}

/// `ip weight` pairs for a log line, e.g. `192.168.0.15 (weight 10), 192.168.0.2
/// (weight 1)`.
#[cfg(unix)]
fn describe_weights(ips: &[IpAddr], weights: &[u8]) -> String {
    ips.iter()
        .enumerate()
        .map(|(index, ip)| {
            format!(
                "{ip} (weight {})",
                weights
                    .get(index)
                    .copied()
                    .unwrap_or(srtla_core::connection::LINK_WEIGHT_MIN)
            )
        })
        .collect::<SmallVec<_, 4>>()
        .join(", ")
}

/// [`read_ip_list`] plus the normalised operator weight of each IP (same
/// order). An unweighted file yields all 1s.
pub async fn read_weighted_ip_list(path: &str) -> Result<(SmallVec<IpAddr, 4>, SmallVec<u8, 4>)> {
    // On the blocking pool: a read held up by slow storage must not stop the one
    // runtime thread, which also has to see a SIGTERM that arrives meanwhile.
    let owned = path.to_owned();
    let text = tokio::task::spawn_blocking(move || std::fs::read_to_string(Path::new(&owned)))
        .await
        .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
        .context("read IPs file")?;
    // Shares the SIGHUP reload guard's parser so startup and reload agree on what
    // counts as a valid IP. At startup an empty or all-invalid file is tolerated
    // (returns an empty list); the zero-valid-IP refusal only matters on reload,
    // where dropping every live link would be worse than ignoring a bad edit.
    match reload::analyze_ip_reload_text(&text) {
        reload::IpReload::Apply {
            ips,
            weights,
            first_invalid_line,
        } => {
            if let Some(line) = first_invalid_line {
                warn!("ips file has an invalid entry starting at line {line}; skipping it");
            }
            Ok((ips, weights))
        }
        reload::IpReload::Refuse(_) => Ok((SmallVec::new(), SmallVec::new())),
    }
}

#[cfg(test)]
mod shutdown_hook_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::ShutdownHooks;

    #[test]
    fn hooks_run_on_drop_in_registration_order() {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let mut hooks = ShutdownHooks::new();
            for n in 0..3 {
                let order = order.clone();
                hooks.register(move || order.lock().unwrap().push(n));
            }
        }
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2]);
    }

    #[test]
    fn explicit_run_then_drop_runs_each_hook_exactly_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        {
            let mut hooks = ShutdownHooks::new();
            let calls = calls.clone();
            hooks.register(move || {
                calls.fetch_add(1, Ordering::SeqCst);
            });
            hooks.run();
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "an explicit run drains the set, so Drop must not run the hook again"
        );
    }
}

use std::cell::Cell;

use super::*;
use crate::bind_map::{IfaceName, LinkId};
use crate::net::{IfaceResolver, SourceIpBinder, StubResolver};

thread_local! {
    static LOOPBACK_INDEX: Cell<Option<Option<u32>>> = const { Cell::new(None) };
}

// Only the transaction module sees this resolver in tests. The sockets still
// bind to the real loopback device; no host interface is changed.
pub(super) struct SystemIfaceResolver;

impl IfaceResolver for SystemIfaceResolver {
    fn ifindex(&self, iface: &str) -> Option<u32> {
        if iface == "lo"
            && let Some(index) = LOOPBACK_INDEX.get()
        {
            return index;
        }
        crate::net::SystemIfaceResolver.ifindex(iface)
    }
}

struct ResetIndex;

impl Drop for ResetIndex {
    fn drop(&mut self) {
        LOOPBACK_INDEX.set(None);
    }
}

fn mapped(id: &str, ip: &str) -> UplinkSpec {
    UplinkSpec {
        ip: ip.parse().unwrap(),
        iface: Some(IfaceName::parse("lo").unwrap()),
        link_id: Some(LinkId::parse(id).unwrap()),
        weight: 1,
    }
}

#[tokio::test]
async fn txn_mapped_legacy_survivor_that_lost_its_ifindex_vetoes_commit() {
    late_binding_loss(false, false).await;
}

#[tokio::test]
async fn txn_pair_staged_replacement_that_lost_its_ifindex_vetoes_commit() {
    late_binding_loss(true, false).await;
}

#[tokio::test]
async fn terminal_handoff_cannot_commit_a_stale_new_path() {
    late_binding_loss(true, true).await;
}

async fn late_binding_loss(pair: bool, handoff: bool) {
    let _reset = ResetIndex;
    let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, pair.then_some("::1")).unwrap();
    let remote = "127.0.0.1:9".parse().unwrap();
    let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
    let survivor = mapped("survivor", "127.0.0.1");
    let old = UplinkSpec::unmapped("127.0.0.2".parse().unwrap());
    let initial = if pair { &old } else { &survivor };
    let desired = if pair {
        [mapped("new", "127.0.0.3")]
    } else {
        [survivor.clone()]
    };
    let mut io = ConnIoMap::new();
    let mut pool = dial_links(
        std::slice::from_ref(initial),
        &[remote],
        receiver,
        &binder,
        &mut io,
    )
    .await;
    let id = pool[0].conn_id;
    let socket = io[&id].socket.clone();
    let epoch = pool[0].srtla_ack_epoch();
    let now = now_ms();
    pool[0].on_registered(now);
    pool[0].queue_data_packet(&[0; 64], Some(77), now);
    let mut selection = Some(0);
    let mut seq = SequenceTracker::new();
    seq.insert(77, id, now);
    let mut reg = SrtlaRegistrationManager::new();
    reg.build_reg1_for(id, now);
    let prior_index = crate::net::SystemIfaceResolver.ifindex("lo").unwrap();
    // For the survivor case, a new socket must stage too; the claimed mapped
    // survivor will be the only device-bound row in that plan.
    let mut desired = SmallVec::<UplinkSpec, 4>::from_iter(desired);
    if !pair {
        desired.push(old);
    }
    let mut reached_fence = false;
    let outcome = apply_reload(
        &mut pool,
        &mut io,
        &desired,
        receiver,
        &mut selection,
        &mut seq,
        &binder,
        &*StubResolver::new(vec![]),
        &mut reg,
        true,
        || {
            reached_fence = true;
            LOOPBACK_INDEX.set(Some(pair.then_some(prior_index + 1)));
            true
        },
        |_, _, _, _| Ok(handoff),
    )
    .await
    .unwrap();
    assert!(
        reached_fence,
        "all required dials must have staged before the cut"
    );
    assert!(
        outcome.is_none(),
        "accepted a stale {} at the commit cut",
        if pair {
            "staged replacement"
        } else {
            "survivor"
        }
    );
    assert_eq!(pool.len(), 1);
    assert_eq!(io.len(), 1, "a socket escaped private staging");
    assert_eq!(pool[0].conn_id, id);
    assert!(Arc::ptr_eq(&io[&id].socket, &socket));
    assert_eq!(pool[0].srtla_ack_epoch(), epoch);
    assert!(pool[0].connected);
    assert_eq!(pool[0].session_bytes_sent(), 64);
    assert_eq!(selection, Some(0));
    assert_eq!(seq.get(77, now), Some(id));
    assert_eq!(reg.pending_reg2_conn(), Some(id));
    assert!(!io[&id].egress.needs_rebind());
    assert!(!io[&id].egress.is_removed());
}

#[tokio::test]
async fn txn_mapped_legacy_replaces_an_already_invalid_binding() {
    let row = mapped("moving", "127.0.0.1");
    let remote = "127.0.0.1:9".parse().unwrap();
    let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, None).unwrap();
    let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
    let mut io = ConnIoMap::new();
    let mut pool = dial_links(
        std::slice::from_ref(&row),
        &[remote],
        receiver,
        &binder,
        &mut io,
    )
    .await;
    let id = pool[0].conn_id;
    let old = io.get_mut(&id).unwrap();
    old.egress.invalidate_binding();
    let socket = old.socket.clone();
    let epoch = pool[0].srtla_ack_epoch();
    let (logs, _capture) = super::super::test_log::capture();
    let retired = apply_receiver_changes(
        &mut pool,
        &mut io,
        &[row],
        receiver,
        &mut Some(0),
        &mut SequenceTracker::new(),
        &binder,
        &*StubResolver::new(vec![]),
        &mut SrtlaRegistrationManager::new(),
        true,
        || true,
    )
    .await
    .unwrap();

    assert!(
        !Arc::ptr_eq(&io[&id].socket, &socket),
        "reused an already invalid mapped socket"
    );
    assert_eq!(&retired[..], &[id]);
    assert_eq!(pool[0].conn_id, id);
    assert_ne!(pool[0].srtla_ack_epoch(), epoch);
    assert!(io[&id].egress.binding_is_current(&SystemIfaceResolver));
    assert!(
        logs.text().contains("added uplink"),
        "no installed-success diagnostic"
    );
}

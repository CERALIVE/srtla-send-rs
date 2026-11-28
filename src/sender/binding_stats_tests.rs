use std::io;
use std::net::IpAddr;

use serde_json::{Value, json};
use srtla_core::connection::SrtlaConnection;

use super::*;
use crate::bind_map::{BindMapDisposition, BindMapReport, BindMapStatus, IfaceName, LinkId};
use crate::net::{
    IfaceResolver, SourceIpBinder, StubResolver, SystemIfaceResolver, UplinkBinder, UplinkSpec,
};

const PROOF: &str = "socket_binding_current";

fn mapped(id: &str, ip: &str) -> UplinkSpec {
    UplinkSpec {
        ip: ip.parse().unwrap(),
        link_id: Some(LinkId::parse(id).unwrap()),
        iface: Some(IfaceName::parse("lo").unwrap()),
        weight: 1,
    }
}

fn publish(stats: &SharedStats, pool: &[SrtlaConnection], io: &ConnIoMap) {
    stats.publish(
        pool,
        &DynamicConfig::new().snapshot(),
        None,
        None,
        |conn| link_publication(conn, io),
        Some(&BindMapReport::new(
            BindMapStatus::Active,
            BindMapDisposition::Mapped,
            &[],
        )),
    );
}

async fn rpc(stats: &SharedStats) -> Value {
    let response = crate::control::dispatch_async(
        &DynamicConfig::new(),
        Some(stats),
        None,
        None,
        r#"{"jsonrpc":"2.0","method":"get_stats","id":1}"#,
    )
    .await
    .unwrap();
    let wire: Value = serde_json::from_str(&response.to_json()).unwrap();
    assert_eq!(wire["result"]["bind_map_status"]["state"], "active");
    wire["result"].clone()
}

fn row<'a>(value: &'a Value, id: &str, ip: &str) -> &'a Value {
    let links = value["links"].as_array().unwrap();
    let row = links.iter().find(|row| row["link_id"] == id).unwrap();
    assert_eq!(row["ip"], ip);
    assert_eq!(row["iface"], "lo");
    assert_eq!(row["connected"], false);
    row
}

struct Missing;

impl IfaceResolver for Missing {
    fn ifindex(&self, _: &str) -> Option<u32> {
        None
    }
}

struct FailedBind;

impl UplinkBinder for FailedBind {
    fn bind(&self, _: &socket2::Socket, _: IpAddr) -> anyhow::Result<()> {
        Err(io::Error::from(io::ErrorKind::AddrNotAvailable).into())
    }
}

#[tokio::test]
async fn binding_stats_revoke_only_the_observed_row_without_republishing() {
    let specs = [
        mapped("v6", "::1"),
        mapped("v4", "127.0.0.1"),
        UplinkSpec::unmapped("127.0.0.2".parse().unwrap()),
    ];
    let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, Some("::1")).unwrap();
    let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
    let mut io = ConnIoMap::new();
    let pool = connections::dial_links(&specs, &[], receiver, &binder, &mut io).await;
    let stats = SharedStats::new();
    publish(&stats, &pool, &io);
    let before = rpc(&stats).await;
    assert_eq!(before["links"].as_array().unwrap().len(), 3);
    assert_eq!(row(&before, "v6", "::1")[PROOF], json!(true));
    assert_eq!(row(&before, "v4", "127.0.0.1")[PROOF], json!(true));
    let legacy = &before["links"][2];
    assert_eq!(legacy["ip"], "127.0.0.2");
    assert!(legacy.get(PROOF).is_none());

    let v4 = io.get_mut(&pool[1].conn_id).unwrap();
    let old_socket = Arc::downgrade(&v4.socket);
    v4.egress.poll(&Missing);
    let after = rpc(&stats).await;
    assert_eq!(row(&after, "v6", "::1")[PROOF], json!(true));
    assert_eq!(row(&after, "v4", "127.0.0.1")[PROOF], json!(false));
    assert!(after["links"][2].get(PROOF).is_none());
    // Legacy can tolerate the interface becoming visible again. That does
    // not revive the published proof or authorize pair use of this socket.
    v4.egress.poll(&SystemIfaceResolver);
    assert!(!v4.egress.is_removed());
    assert!(!v4.egress.needs_rebind());
    assert!(!v4.egress.observe_pair_binding(&SystemIfaceResolver));
    assert_eq!(
        row(&rpc(&stats).await, "v4", "127.0.0.1")[PROOF],
        json!(false)
    );

    let baseline = serde_json::to_value(stats.get()).unwrap();
    for link in baseline["links"].as_array().unwrap() {
        assert!(link.get(PROOF).is_none());
    }
    let file = crate::telemetry_file::build_current_telemetry_json(&stats.get());
    let file: Value = serde_json::from_str(&file).unwrap();
    assert_eq!(file["schema_version"], 1);
    assert_eq!(file["connections"].as_array().unwrap().len(), 3);
    for connection in file["connections"].as_array().unwrap() {
        assert!(connection.get(PROOF).is_none());
    }

    drop(io);
    assert!(old_socket.upgrade().is_none(), "stats retained a socket");
    assert_eq!(row(&rpc(&stats).await, "v6", "::1")[PROOF], json!(false));
}

#[tokio::test]
async fn binding_stats_failed_rebuild_and_same_tuple_replacement_do_not_revive_old_rows() {
    let spec = mapped("same", "127.0.0.1");
    let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, None).unwrap();
    let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
    let mut io = ConnIoMap::new();
    let mut pool = connections::dial_links(
        &[spec],
        &["127.0.0.1:9".parse().unwrap()],
        receiver,
        &binder,
        &mut io,
    )
    .await;
    let id = pool[0].conn_id;
    let stale = SharedStats::new();
    publish(&stale, &pool, &io);
    assert_eq!(
        row(&rpc(&stale).await, "same", "127.0.0.1")[PROOF],
        json!(true)
    );

    let entry = io.get_mut(&id).unwrap();
    let old_socket = entry.socket.clone();
    let real_binder = std::mem::replace(&mut entry.binder, Arc::new(FailedBind));
    let mut seq = SequenceTracker::new();
    assert!(connections::rebuild_uplink_socket(&mut pool[0], entry, &mut seq, 1).is_err());
    assert!(Arc::ptr_eq(&entry.socket, &old_socket));
    assert_eq!(
        row(&rpc(&stale).await, "same", "127.0.0.1")[PROOF],
        json!(false)
    );

    entry.binder = real_binder;
    connections::rebuild_uplink_socket(&mut pool[0], entry, &mut seq, 2).unwrap();
    assert_eq!(pool[0].conn_id, id);
    assert_ne!(entry.socket.generation(), old_socket.generation());
    assert_eq!(
        row(&rpc(&stale).await, "same", "127.0.0.1")[PROOF],
        json!(false)
    );
    let current = SharedStats::new();
    publish(&current, &pool, &io);
    assert_eq!(
        row(&rpc(&current).await, "same", "127.0.0.1")[PROOF],
        json!(true)
    );

    // A source-only bind can succeed but cannot prove device binding.
    let entry = io.get_mut(&id).unwrap();
    entry.binder = binder;
    connections::rebuild_uplink_socket(&mut pool[0], entry, &mut seq, 3).unwrap();
    assert_eq!(
        row(&rpc(&current).await, "same", "127.0.0.1")[PROOF],
        json!(false)
    );
    publish(&current, &pool, &io);
    assert!(
        row(&rpc(&current).await, "same", "127.0.0.1")
            .get(PROOF)
            .is_none()
    );
}

#[tokio::test]
async fn binding_stats_pair_observation_revokes_the_same_ifindex_before_poll() {
    let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
    let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, Some("::1")).unwrap();
    let mut io = ConnIoMap::new();
    let pool = connections::dial_links(
        &[mapped("pair", "127.0.0.1")],
        &[],
        receiver,
        &binder,
        &mut io,
    )
    .await;
    let stats = SharedStats::new();
    publish(&stats, &pool, &io);
    let entry = &io[&pool[0].conn_id];
    assert!(!entry.egress.observe_pair_binding(&Missing));
    // No poll changed the legacy lifecycle; the same original index resolves.
    assert!(entry.egress.binding_is_current(&SystemIfaceResolver));
    assert!(!entry.egress.observe_pair_binding(&SystemIfaceResolver));
    assert_eq!(
        row(&rpc(&stats).await, "pair", "127.0.0.1")[PROOF],
        json!(false)
    );
}

#[tokio::test]
async fn binding_stats_failed_reload_keeps_current_proof_but_commit_retires_it() {
    let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
    let receiver = ReceiverEndpoint::parse("127.0.0.1", 9, Some("::1")).unwrap();
    let old = mapped("moving", "127.0.0.1");
    let keep = mapped("keep", "::1");
    let new = mapped("moving", "127.0.0.2");
    let mut unavailable = mapped("missing", "127.0.0.3");
    unavailable.iface = Some(IfaceName::parse("srtla-test-none").unwrap());
    assert_eq!(SystemIfaceResolver.ifindex("srtla-test-none"), None);
    let mut io = ConnIoMap::new();
    let mut pool =
        connections::dial_links(&[old, keep.clone()], &[], receiver, &binder, &mut io).await;
    let stale = SharedStats::new();
    publish(&stale, &pool, &io);
    let mut selection = None;
    let mut seq = SequenceTracker::new();
    let mut reg = SrtlaRegistrationManager::new();
    let resolver = StubResolver::new(vec![]);
    for (desired, commits) in [
        (vec![new.clone(), unavailable], false),
        (vec![keep, new], true),
    ] {
        let result = connections::apply_reload(
            &mut pool,
            &mut io,
            &desired,
            receiver,
            &mut selection,
            &mut seq,
            &binder,
            &*resolver,
            &mut reg,
            true,
            || true,
            |_, _, _, _| Ok(false),
        )
        .await
        .unwrap();
        assert_eq!(result.is_some(), commits);
        let old_rpc = rpc(&stale).await;
        assert_eq!(row(&old_rpc, "moving", "127.0.0.1")[PROOF], json!(!commits));
        assert_eq!(row(&old_rpc, "keep", "::1")[PROOF], json!(true));
    }
    let current = SharedStats::new();
    publish(&current, &pool, &io);
    let value = rpc(&current).await;
    assert_eq!(value["links"][0]["link_id"], "keep");
    assert_eq!(row(&value, "moving", "127.0.0.2")[PROOF], json!(true));
    assert_eq!(row(&value, "keep", "::1")[PROOF], json!(true));
}

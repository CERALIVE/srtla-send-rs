use std::fs;
use std::net::Ipv4Addr;

use serde_json::{Value, json};

use super::fixture::{Fixture, IPV4, IPV6, PAYLOAD};

const APPLIED: &str = "connection changes applied successfully";

fn one_link(f: &Fixture, packets: usize) -> Value {
    let sample = f.wait_stats(|s| {
        s["session_bytes_sent"] == packets * PAYLOAD
            && s["links"][0]["srtla_ack_entries_total"] == packets
    });
    assert_eq!(sample["sender_pid"], f.pid());
    assert_eq!(sample["total_links"], 1);
    assert_eq!(sample["active_links"], 1);
    assert_eq!(sample["links"][0]["bytes_sent_total"], packets * PAYLOAD);
    assert_eq!(sample["links"][0]["data_packets_queued_total"], packets);
    sample
}

fn refuse_replacement(f: Fixture, candidate: &str, mapped: bool) -> (Fixture, Value, Vec<u8>) {
    let (peer, group) = f.register_group();
    f.data(701, peer);
    let before = one_link(&f, 1);
    assert!(before["links"][0]["srtla_ack_epoch"].is_u64());
    fs::write(f.path("v4-only"), []).unwrap();
    if mapped {
        f.write_map(candidate, 3, &["unreachable"]);
    } else {
        f.write_ips(candidate);
    }
    f.hup();
    f.wait_log("fixture DNS enter 2");
    f.data(702, peer);
    f.release_dns();
    f.wait_log("fixture DNS return 2 rc=0");
    f.wait_log("receiver has no IPv6 address for source ::1");
    // A fresh push after the failed open, not the old cached RPC snapshot.
    let after = f.wait_next_stats(|_| true);
    let log = f.log();
    // Drop a falsely successful fixture before panic dumps a variable child log.
    let retained = (!log.contains(APPLIED)).then_some(f);
    assert!(!log.contains(APPLIED), "false success after failed opening");
    let f = retained.unwrap();
    assert!(!f.log().contains(APPLIED), "{}", f.log());
    assert_eq!(after["total_links"], 1);
    assert_eq!(after["active_links"], 1);
    if mapped {
        assert_eq!(after["bind_map_status"], json!({"state":"degraded"}));
        assert_eq!(after["disposition"]["state"], "retained_last_valid");
        assert_eq!(after["links"][0]["link_id"], "incumbent");
        // Decreasing generations are legal. Only the same digest and generation
        // with different rows prove that generation 1 is still the baseline.
        f.write_map(IPV4, 1, &["not-incumbent"]);
        f.hup();
        let conflict = f.wait_stats(|s| s["bind_map_status"]["reason"] == "malformed");
        assert_eq!(conflict["total_links"], 1);
        assert_eq!(conflict["active_links"], 1);
        assert_eq!(conflict["bind_map_status"]["state"], "degraded");
        assert_eq!(conflict["disposition"]["state"], "retained_last_valid");
        assert_eq!(conflict["links"][0]["link_id"], "incumbent");
        assert_eq!(conflict["links"][0]["weight"], 1);
        assert!(!f.log().contains(APPLIED));
    }
    f.data(703, peer);
    let live = one_link(&f, 3);
    for field in ["ip", "link_id", "conn_id", "weight", "srtla_ack_epoch"] {
        assert_eq!(
            live["links"][0][field], before["links"][0][field],
            "{field}"
        );
    }
    let file = f.file_stats(|s| s["bytes_sent_total"] == 3 * PAYLOAD);
    assert_eq!(file["connections"].as_array().unwrap().len(), 1);
    assert_eq!(file["connections"][0]["bytes_sent_total"], 3 * PAYLOAD);
    assert_eq!(file["disposition"], live["disposition"]);
    assert_eq!(file["bind_map_status"], live["bind_map_status"]);
    assert!(!f.log().contains(APPLIED));
    f.expect_no_data();
    (f, live, group)
}

#[test]
fn plain_refusal_keeps_data_and_accepts_the_next_replacement() {
    let f = Fixture::start(false, IPV4, None);
    let (f, live, _) = refuse_replacement(f, IPV6, false);
    assert_eq!(live["bind_map_status"], json!({"state":"absent"}));
    assert_eq!(live["disposition"], json!({"state":"legacy_unique_only"}));
    f.write_ips("127.0.0.2\n");
    f.hup();
    let applied = f.wait_stats(|s| s["links"][0]["ip"] == "127.0.0.2");
    assert_eq!(applied["total_links"], 1);
    assert_eq!(applied["session_bytes_sent"], 3 * PAYLOAD);
    assert_eq!(applied["links"][0]["bytes_sent_total"], 0);
    assert!(applied["links"][0]["srtla_ack_epoch"].is_u64());
    assert_ne!(
        applied["links"][0]["srtla_ack_epoch"],
        live["links"][0]["srtla_ack_epoch"]
    );
    assert_eq!(f.log().matches(APPLIED).count(), 1);
}

#[test]
fn failed_fallback_does_not_publish_uninstalled_collision_rows() {
    // Configured sidecar, no valid mapping yet. Both rows resolve to just
    // one legacy candidate, which cannot reach the IPv4-only receiver.
    let f = Fixture::start(true, IPV4, None);
    let (f, live, _) = refuse_replacement(f, "::1\n::1\n", false);
    assert!(f.log().contains("bind-map unusable: source IP ::1"));
    assert_eq!(live["disposition"], json!({"state":"legacy_unique_only"}));
    assert!(live["links"][0].get("link_id").is_none());
}

#[test]
fn mapped_refusal_does_not_adopt_the_failed_generation() {
    let f = Fixture::start(true, IPV4, Some("incumbent"));
    let (f, live, group) = refuse_replacement(f, IPV6, true);
    assert_eq!(live["links"][0]["link_id"], "incumbent");
    assert_eq!(live["bind_map_status"]["reason"], "malformed");
    assert_eq!(live["disposition"]["state"], "retained_last_valid");
    f.write_map("127.0.0.2\n", 2, &["replacement"]);
    f.hup();
    let new = f.replacement_reg2(&group, Ipv4Addr::new(127, 0, 0, 2));
    f.confirm(new);
    f.keepalive_peer(new);
    let applied = f.wait_stats(|s| s["links"][0]["link_id"] == "replacement");
    assert_eq!(applied["total_links"], 1);
    assert_eq!(applied["bind_map_status"]["state"], "active");
    assert_eq!(f.log().matches(APPLIED).count(), 1);
    f.data(704, new);
    let fresh = f.wait_stats(|s| s["session_bytes_sent"] == 4 * PAYLOAD);
    f.expect_no_data();
    assert_eq!(fresh["links"][0]["bytes_sent_total"], PAYLOAD);
}

#[test]
fn empty_plain_file_keeps_the_live_pool() {
    let f = Fixture::start(false, IPV4, None);
    let peer = f.register();
    f.data(711, peer);
    let before = one_link(&f, 1);
    f.write_ips("");
    f.hup();
    f.wait_log("refusing SIGHUP reload (Empty); keeping current connections");
    f.data(712, peer);
    let after = one_link(&f, 2);
    f.expect_no_data();
    assert_eq!(
        after["links"][0]["srtla_ack_epoch"],
        before["links"][0]["srtla_ack_epoch"]
    );
    assert!(!f.log().contains(APPLIED));
}

#[test]
fn partial_reload_applies_a_claim_or_an_opening() {
    for (ips, source) in [
        ("127.0.0.1 7\n::1\n", "127.0.0.1"),
        ("127.0.0.2 7\n::1\n", "127.0.0.2"),
    ] {
        let f = Fixture::start(false, IPV4, None);
        let peer = f.register();
        f.data(721, peer);
        let before = one_link(&f, 1);
        fs::write(f.path("v4-only"), []).unwrap();
        f.write_ips(ips);
        f.hup();
        f.wait_log("fixture DNS enter 2");
        f.release_dns();
        f.wait_log("receiver has no IPv6 address for source ::1");
        f.wait_log(APPLIED);
        let after = f.wait_stats(|s| s["links"][0]["weight"] == 7);
        assert_eq!(after["links"][0]["ip"], source);
        assert_eq!(after["total_links"], 1);
        assert_eq!(after["session_bytes_sent"], PAYLOAD);
        let old = &before["links"][0]["srtla_ack_epoch"];
        let current = &after["links"][0]["srtla_ack_epoch"];
        assert!(old.is_u64() && current.is_u64());
        if source == "127.0.0.1" {
            // Both staged entries are None, but the first row claims the live link.
            assert_eq!(current, old);
            f.data(722, peer);
            one_link(&f, 2);
            f.expect_no_data();
        } else {
            // No claims: one staged socket opened and the other family failed.
            assert_ne!(current, old);
            assert_eq!(after["links"][0]["bytes_sent_total"], 0);
        }
    }
}

//! The `--receiver-ipv6` pair (ADR-005) on the real sender over loopback.
//!
//! The positional host is the IPv4 literal and the flag adds the IPv6 one, so
//! no hostname exists: an IPv6 uplink reaches the receiver only through the
//! pinned pair. The fixture's IPv4 and IPv6 receivers share one port, like a
//! dual-stack `srtla_rec`.
#![cfg(target_os = "linux")]

#[path = "reload_dns/fixture.rs"]
#[allow(dead_code)] // tests/reload_dns.rs uses the rest of the fixture
mod fixture;

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use fixture::{Fixture, IPV4, IPV6, PAYLOAD, eventually, reg2_reply};
use srtla_protocol::{SRTLA_TYPE_REG1, SRTLA_TYPE_REG3};

const MIXED: &str = "127.0.0.1\n::1\n";
const CONN_TIMEOUT_MS: &str = "15000";
const REG3: [u8; 2] = SRTLA_TYPE_REG3.to_be_bytes();

#[test]
fn a_mixed_bond_joins_one_group_and_carries_data_through_both_literals() {
    let f = Fixture::pair(MIXED, &[], CONN_TIMEOUT_MS);
    let (ipv4_peer, group) = f.register_group();
    let (_, ipv6_peer) = f.recv_ipv6(|packet, _| packet == group.as_slice());
    assert_eq!(ipv6_peer.ip(), Ipv6Addr::LOCALHOST);
    f.send_ipv6(&REG3, ipv6_peer);

    let stats = f.wait_stats(|s| s["links"][1]["connected"] == true);
    let port = f.port();
    assert_eq!(stats["total_links"], 2);
    assert_eq!(
        stats["links"][0]["label"],
        format!("127.0.0.1:{port} via 127.0.0.1")
    );
    assert_eq!(stats["links"][1]["label"], format!("[::1]:{port} via ::1"));

    // Classic scheduling picks the link with the fewest unacknowledged packets,
    // the first on a tie, so two unacknowledged packets take one link each.
    f.set_mode("classic");
    let first = f.send_data(1);
    let (_, from) = f.recv_from(Duration::from_secs(2), |packet, _| packet == first);
    assert_eq!(from, ipv4_peer);
    let second = f.send_data(2);
    let (_, from) = f.recv_ipv6(|packet, _| packet == second);
    assert_eq!(from, ipv6_peer);
    f.wait_stats(|s| s["session_bytes_sent"] == 2 * PAYLOAD);
}

#[test]
fn an_ipv6_only_bond_registers_and_carries_data_at_the_ipv6_literal() {
    let f = Fixture::pair(IPV6, &[], CONN_TIMEOUT_MS);
    let (reg1, peer) = f.recv_ipv6(|packet, _| packet.starts_with(&SRTLA_TYPE_REG1.to_be_bytes()));
    let group = reg2_reply(reg1);
    f.send_ipv6(&group, peer);
    f.recv_ipv6(|packet, from| packet == group.as_slice() && from == peer);
    f.send_ipv6(&REG3, peer);
    f.wait_stats(|s| s["links"][0]["connected"] == true);

    let frame = f.send_data(1);
    let (_, from) = f.recv_ipv6(|packet, _| packet == frame.as_slice());
    assert_eq!(from, peer);
    f.expect_no_data();
}

/// A live map that adds the other family dials the pinned IPv6 literal. A
/// lookup of the positional IPv4 literal could never supply one.
#[test]
fn a_reload_adds_the_ipv6_family_at_the_pinned_literal() {
    let f = Fixture::pair(IPV4, &["modem-a"], CONN_TIMEOUT_MS);
    let (peer, group) = f.register_group();
    f.data(1, peer);

    f.write_map(MIXED, 2, &["modem-a", "modem-b"]);
    f.hup();
    let (_, ipv6_peer) = f.recv_ipv6(|packet, _| packet == group.as_slice());
    f.send_ipv6(&REG3, ipv6_peer);

    let stats = f.wait_stats(|s| s["links"][1]["connected"] == true);
    assert_eq!(stats["links"][0]["link_id"], "modem-a");
    assert_eq!(stats["links"][1]["link_id"], "modem-b");
    assert_eq!(stats["bind_map_status"]["state"], "active");
}

/// `modem-a` moves from IPv4 to IPv6 under its link id while `modem-b` keeps
/// its socket. A REG3 on the old IPv4 socket cannot confirm the move; the new
/// socket's own same-group join does, and the sent-byte count carries over.
#[test]
fn a_link_switches_family_under_its_link_id_while_the_survivor_stays() {
    let f = Fixture::pair(IPV4, &["modem-a"], CONN_TIMEOUT_MS);
    let (old, group) = f.register_group();
    f.data(1, old);
    f.write_map("127.0.0.1\n127.0.0.2\n", 2, &["modem-a", "modem-b"]);
    f.hup();
    let survivor = f.replacement_reg2(&group, Ipv4Addr::new(127, 0, 0, 2));
    f.confirm(survivor);
    let added = f.wait_stats(|s| {
        s["links"][1]["connected"] == true && !s["links"][1]["bind_observation"].is_null()
    });

    f.write_map("::1\n127.0.0.2\n", 3, &["modem-a", "modem-b"]);
    f.hup();
    let (_, new) = f.recv_ipv6(|packet, _| packet == group.as_slice());
    let refused = |log: &str| log.matches("no matching registration in flight").count();
    let before = refused(&f.log());
    f.confirm(old);
    eventually("stale REG3 refused", || {
        (refused(&f.log()) > before).then_some(())
    });
    let held = f.wait_next_stats(|_| true);
    assert_eq!(held["links"][0]["ip"], "127.0.0.1", "{held}");

    f.send_ipv6(&REG3, new);
    let moved =
        f.wait_stats(|s| s["links"][0]["ip"] == "::1" && s["links"][0]["connected"] == true);
    assert_eq!(moved["links"][0]["link_id"], "modem-a");
    assert_eq!(moved["links"][1]["link_id"], "modem-b");
    assert_eq!(moved["links"][1]["connected"], true);
    assert_eq!(moved["session_bytes_sent"], PAYLOAD);
    assert_eq!(
        moved["links"][1]["bind_observation"], added["links"][1]["bind_observation"],
        "the survivor kept its socket"
    );
}

/// A pair start that names uplinks but opens none of them exits with the
/// sender's typed status for that reason (ADR-005), not the generic 1.
#[test]
fn a_pair_start_that_opens_no_uplink_exits_unavailable() {
    let mut f = Fixture::pair("192.0.2.77\n2001:db8::77\n", &[], CONN_TIMEOUT_MS);
    let status = f.exit_status();
    let log = f.log();
    assert_eq!(status.code(), Some(69), "{log}");
    assert!(
        log.contains("receiver pair: no uplink could be opened (1 IPv4, 1 IPv6 configured)"),
        "the operator must see which families were tried: {log}"
    );
}

/// Without the flag the same unopenable list still starts and keeps serving
/// with no uplink, waiting for a reload.
#[test]
fn without_the_flag_a_start_that_opens_no_uplink_keeps_running() {
    let mut f = Fixture::spawn(false, "192.0.2.77\n", &[]);
    f.wait_next_stats(|s| s["total_links"] == 0);
    assert!(f.running(), "{}", f.log());
}

/// An empty list is still the supported early start: the pair sender waits for
/// a reload, then dials the pinned literal.
#[test]
fn an_empty_pair_start_waits_for_a_reload_then_dials_the_pinned_pair() {
    let f = Fixture::pair("", &[], CONN_TIMEOUT_MS);
    f.wait_log("no valid source IPs at startup; waiting for SIGHUP reload");
    f.write_ips(IPV6);
    f.hup();
    let (_, from) = f.recv_ipv6(|_, from| from.ip() == Ipv6Addr::LOCALHOST);
    assert_eq!(from.ip(), Ipv6Addr::LOCALHOST);
}

/// The IPv6 receiver never answers keepalives, so the link times out and its
/// socket is rebuilt. The rebuild rejoins at the same literal, and the
/// reconnect's drift check, which would look up the positional IPv4 literal
/// and report the IPv6 address as gone, never runs.
#[test]
fn a_rebuilt_socket_rejoins_the_pinned_literal_without_a_drift_lookup() {
    let f = Fixture::pair(IPV6, &[], "1000");
    let (reg1, first) = f.recv_ipv6(|packet, _| packet.starts_with(&SRTLA_TYPE_REG1.to_be_bytes()));
    let group = reg2_reply(reg1);
    f.send_ipv6(&group, first);
    f.recv_ipv6(|packet, from| packet == group.as_slice() && from == first);
    f.send_ipv6(&REG3, first);

    f.wait_log(&format!(
        "[::1]:{} via ::1 timed out; attempting full socket reconnection",
        f.port()
    ));
    let (_, rebuilt) =
        f.recv_ipv6(|packet, from| packet == group.as_slice() && from.port() != first.port());
    assert_eq!(rebuilt.ip(), first.ip());

    f.wait_next_stats(|_| true);
    let log = f.log();
    assert!(!log.contains("receiver DNS drift"), "{log}");
}

use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_srtla_send");
const IPV4_REQUIRED: &str = "receiver_pair_requires_ipv4_literal";
const IPV6_REQUIRED: &str = "receiver_pair_requires_native_ipv6_literal";
const NONZERO_PORT_REQUIRED: &str = "receiver_pair_requires_nonzero_port";
const NO_LINKS: &str = "receiver_pair_no_usable_ipv4_or_ipv6_links";

fn pair(host: &str, ipv6: &str, ips: &std::path::Path) -> Command {
    let mut command = Command::new(BIN);
    command
        .env("RUST_LOG", "error")
        .args(["0", host, "5001"])
        .arg(ips)
        .args(["--receiver-ipv6", ipv6]);
    command
}

fn refusal(output: Output, reason: &str) {
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(reason), "expected {reason}: {stderr}");
    assert!(output.stdout.is_empty(), "not a successful dry-run report");
}

fn report(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn invalid_pair_is_refused_before_socket_or_sidecar_setup() {
    let dir = tempfile::tempdir().unwrap();
    let held = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port().to_string();
    let ips = dir.path().join("missing-ips");
    let map = dir.path().join("missing-map");
    let stats = dir.path().join("stats.json");
    for (host, v6, expected) in [
        ("localhost", "::1", IPV4_REQUIRED),
        ("::ffff:127.0.0.1", "::1", IPV4_REQUIRED),
        ("::1", "::1", IPV4_REQUIRED),
        ("127.0.0.1", "127.0.0.1", IPV6_REQUIRED),
        ("127.0.0.1", "localhost", IPV6_REQUIRED),
        ("127.0.0.1", "[::1]:5001", IPV6_REQUIRED),
        ("127.0.0.1", "::1%lo", IPV6_REQUIRED),
        ("127.0.0.1", "::ffff:127.0.0.1", IPV6_REQUIRED),
    ] {
        refusal(
            Command::new(BIN)
                .env("RUST_LOG", "error")
                .args([&port, host, "5001"])
                .arg(&ips)
                .args(["--listen-addr", "127.0.0.1", "--receiver-ipv6", v6])
                .arg("--bind-map")
                .arg(&map)
                .arg("--stats-file")
                .arg(&stats)
                .output()
                .unwrap(),
            expected,
        );
        assert!(!stats.exists());
    }
}

#[test]
fn pair_dry_run_refuses_remote_port_zero() {
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    std::fs::write(&ips, "127.0.0.1\n::1\n").unwrap();

    refusal(
        Command::new(BIN)
            .args(["0", "127.0.0.1", "0"])
            .arg(ips)
            .args(["--receiver-ipv6", "::1", "--dry-run"])
            .output()
            .unwrap(),
        NONZERO_PORT_REQUIRED,
    );
}

#[test]
fn live_pair_refuses_remote_port_zero_before_listener_setup() {
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    std::fs::write(&ips, "127.0.0.1\n").unwrap();
    let held = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let local_port = held.local_addr().unwrap().port().to_string();

    refusal(
        Command::new(BIN)
            .args([&local_port, "127.0.0.1", "0"])
            .arg(ips)
            .args(["--receiver-ipv6", "::1", "--listen-addr", "127.0.0.1"])
            .output()
            .unwrap(),
        NONZERO_PORT_REQUIRED,
    );
}

#[test]
fn pair_dry_run_accepts_both_nonzero_port_boundaries_and_legacy_keeps_zero() {
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    std::fs::write(&ips, "127.0.0.1\n").unwrap();
    for port in ["1", "65535"] {
        let stdout = report(
            Command::new(BIN)
                .args(["0", "127.0.0.1", port])
                .arg(&ips)
                .args(["--receiver-ipv6", "::1", "--dry-run"])
                .output()
                .unwrap(),
        );
        assert!(
            stdout.contains(&format!("  127.0.0.1:{port}\n  [::1]:{port}\n")),
            "{stdout}"
        );
    }
    let legacy = report(
        Command::new(BIN)
            .args(["0", "127.0.0.1", "0"])
            .arg(ips)
            .arg("--dry-run")
            .output()
            .unwrap(),
    );
    assert_eq!(
        legacy,
        "dry-run: configuration valid; no sockets bound\nreceiver 127.0.0.1:0 resolves to 1 \
         address(es):\n  127.0.0.1:0\nsource uplink IPs (1):\n  127.0.0.1\n"
    );
}

#[test]
fn dry_run_without_sidecar_prints_same_port_literals_and_only_native_sources() {
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    for (contents, sources) in [
        ("127.0.0.2 3\n", "source uplink IPs (1):\n  127.0.0.2\n"),
        ("::1\n", "source uplink IPs (1):\n  ::1\n"),
        (
            "::1\n::ffff:127.0.0.1\n127.0.0.2\n::1\n",
            "source uplink IPs (3):\n  ::1\n  127.0.0.2\n  ::1\n",
        ),
    ] {
        std::fs::write(&ips, contents).unwrap();
        let stdout = report(
            pair("127.0.0.1", "::1", &ips)
                .arg("--dry-run")
                .output()
                .unwrap(),
        );
        assert!(
            stdout.contains("  127.0.0.1:5001\n  [::1]:5001\n"),
            "{stdout}"
        );
        assert!(stdout.ends_with(sources), "{stdout}");
    }
}

#[test]
fn mapped_source_is_ineligible_only_when_the_pair_flag_is_present() {
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    std::fs::write(&ips, "::ffff:127.0.0.1\n").unwrap();
    refusal(
        pair("127.0.0.1", "::1", &ips)
            .arg("--dry-run")
            .output()
            .unwrap(),
        NO_LINKS,
    );
    let legacy = report(
        Command::new(BIN)
            .args(["0", "127.0.0.1", "5001"])
            .arg(ips)
            .arg("--dry-run")
            .output()
            .unwrap(),
    );
    assert_eq!(
        legacy,
        "dry-run: configuration valid; no sockets bound\nreceiver 127.0.0.1:5001 resolves to 1 \
         address(es):\n  127.0.0.1:5001\nsource uplink IPs (1):\n  ::ffff:127.0.0.1\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn mapped_dry_run_checks_even_the_excluded_row_and_reports_validated_order() {
    use sha2::{Digest, Sha256};

    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    let map = dir.path().join("map");
    let contents = "::1\n::ffff:127.0.0.1\n127.0.0.2\n";
    std::fs::write(&ips, contents).unwrap();
    let dry_run = || {
        pair("127.0.0.1", "::1", &ips)
            .arg("--dry-run")
            .arg("--bind-map")
            .arg(&map)
            .output()
            .unwrap()
    };
    let mut doc = serde_json::json!({
        "schema_version": 1,
        "generation": 42,
        "ips_file_sha256": Sha256::digest(contents).iter().map(|b| format!("{b:02x}")).collect::<String>(),
        "links": [
            {"link_id":"native-six", "ip":"::1", "iface":"lo"},
            {"link_id":"mapped", "ip":"::ffff:127.0.0.9", "iface":"lo"},
            {"link_id":"native-four", "ip":"127.0.0.2", "iface":"lo"}
        ]
    });
    std::fs::write(&map, doc.to_string()).unwrap();
    refusal(dry_run(), "bind-map row 1 says ::ffff:127.0.0.9");

    doc["links"][1]["ip"] = "::ffff:127.0.0.1".into();
    std::fs::write(&map, doc.to_string()).unwrap();
    let stdout = report(dry_run());
    assert!(
        stdout.ends_with(
            "source uplink IPs (2):\n  ::1\n  127.0.0.2\nbind-map generation 42 maps 2 \
             uplink(s):\n  ::1 on lo [native-six]\n\x20\x20127.0.0.2 on lo [native-four]\n"
        ),
        "{stdout}"
    );
}

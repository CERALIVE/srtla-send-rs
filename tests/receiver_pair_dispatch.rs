//! Real unprivileged loopback dispatch, not receiver or media qualification.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, UdpSocket};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use srtla_protocol::{
    ControlPacket, RegPacket, SRTLA_ID_LEN, SRTLA_TYPE_REG_NGP, SRTLA_TYPE_REG1, SRTLA_TYPE_REG2,
    SRTLA_TYPE_REG2_LEN, SRTLA_TYPE_REG3,
};

const BIN: &str = env!("CARGO_BIN_EXE_srtla_send");
const BOUND: Duration = Duration::from_secs(5);

struct Sender {
    child: Child,
    logs: Receiver<std::io::Result<String>>,
    observed: Vec<String>,
}

impl Sender {
    fn spawn(command: &mut Command) -> Self {
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, logs) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            logs,
            observed: Vec::new(),
        }
    }

    fn wait_for_log(&mut self, needle: &str) {
        let deadline = Instant::now() + BOUND;
        while !self.observed.iter().any(|line| line.contains(needle)) {
            let line = self
                .logs
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| panic!("waiting for {needle:?}: {e}; {:?}", self.observed))
                .expect("read sender log");
            eprintln!("{line}");
            self.observed.push(line);
        }
    }

    fn signal(&self, name: &str) {
        assert!(
            Command::new("kill")
                .args([format!("-{name}"), self.child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
    }

    fn stop(&mut self) {
        self.signal("TERM");
        let deadline = Instant::now() + BOUND;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "SIGTERM shutdown: {status}");
                return;
            }
            assert!(Instant::now() < deadline, "sender did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        if self
            .child
            .try_wait()
            .expect("check sender cleanup")
            .is_none()
        {
            if let Err(error) = self.child.kill() {
                eprintln!("sender kill during cleanup: {error}");
            }
            self.child.wait().expect("reap sender");
        }
    }
}

fn registration_destination(receiver: &UdpSocket, source: &str) {
    let deadline = Instant::now() + BOUND;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "no REG2 for {source}");
        receiver.set_read_timeout(Some(remaining)).unwrap();
        let mut bytes = [0u8; 1500];
        let (len, from) = receiver.recv_from(&mut bytes).unwrap();
        if bytes[..len].starts_with(&SRTLA_TYPE_REG2.to_be_bytes()) {
            assert_eq!(from.ip(), source.parse::<IpAddr>().unwrap());
            eprintln!("REG2 {from} -> {}", receiver.local_addr().unwrap());
            return;
        }
    }
}

fn dispatch_pair(reload: bool) {
    let v6 = UdpSocket::bind("[::1]:0").unwrap();
    let port = v6.local_addr().unwrap().port();
    let v4 = UdpSocket::bind(("127.0.0.1", port)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    let socket = dir.path().join("control.sock");
    let mixed_ips = "127.0.0.1\n::ffff:127.0.0.2\n::1\n";
    std::fs::write(&ips, if reload { "" } else { mixed_ips }).unwrap();
    let probe = Command::new(BIN)
        .arg("--capabilities-json")
        .output()
        .unwrap();
    assert!(probe.status.success());
    let executable: Value = serde_json::from_slice(&probe.stdout).unwrap();

    let mut sender = Sender::spawn(
        Command::new(BIN)
            .args(["0", "127.0.0.1", &port.to_string()])
            .arg(&ips)
            .args(["--receiver-ipv6", "::1", "--listen-addr", "127.0.0.1"])
            .arg("--control-socket")
            .arg(&socket)
            .env("RUST_LOG", "info")
            .stdin(Stdio::null()),
    );
    // #48 installs the signal handlers before binding and logging the listener.
    sender.wait_for_log("listening for SRT");
    if reload {
        // The listener log alone precedes the read. Without this second event,
        // startup itself can consume the new list and make the HUP test pass.
        sender.wait_for_log("no valid source IPs at startup");
        std::fs::write(&ips, mixed_ips).unwrap();
        sender.signal("HUP");
        sender.wait_for_log("received SIGHUP");
    }
    registration_destination(&v4, "127.0.0.1");
    registration_destination(&v6, "::1");
    assert_eq!(
        v4.local_addr().unwrap().port(),
        v6.local_addr().unwrap().port()
    );
    sender.wait_for_log("unix control socket listening");
    let mut rpc = UnixStream::connect(&socket).unwrap();
    rpc.set_read_timeout(Some(BOUND)).unwrap();
    rpc.set_write_timeout(Some(BOUND)).unwrap();
    writeln!(
        rpc,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"get_capabilities"})
    )
    .unwrap();
    let mut line = String::new();
    BufReader::new(rpc).read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 1);
    let mut live = reply["result"].as_object().unwrap().clone();
    assert!(live.remove("methods").unwrap().is_array());
    assert_eq!(Value::Object(live), executable);
    eprintln!("get_capabilities reply: {line}");

    sender.stop();
}

#[test]
fn initial_pair_dispatches_to_both_pinned_families() {
    dispatch_pair(false);
}

#[test]
fn reload_from_empty_dispatches_to_both_pins_and_rpc_matches_executable() {
    dispatch_pair(true);
}

fn wait_frame(
    receiver: &UdpSocket,
    kind: u16,
) -> ([u8; SRTLA_TYPE_REG2_LEN], std::net::SocketAddr) {
    let deadline = Instant::now() + BOUND;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "no {kind:#x} on the receiver");
        receiver.set_read_timeout(Some(remaining)).unwrap();
        let mut buf = [0; 1500];
        let (len, peer) = receiver.recv_from(&mut buf).unwrap();
        if ControlPacket::packet_type(&buf[..len]) == Some(kind) {
            return (buf[..len].try_into().unwrap(), peer);
        }
    }
}

#[test]
fn normal_peer_registers_both_pinned_sockets_with_the_full_group() {
    let v6 = UdpSocket::bind("[::1]:0").unwrap();
    let port = v6.local_addr().unwrap().port();
    let v4 = UdpSocket::bind(("127.0.0.1", port)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    std::fs::write(&ips, "127.0.0.1\n::1\n").unwrap();
    let mut sender = Sender::spawn(
        Command::new(BIN)
            .args(["0", "127.0.0.1", &port.to_string()])
            .arg(&ips)
            .args(["--receiver-ipv6", "::1", "--listen-addr", "127.0.0.1"])
            .env("RUST_LOG", "info")
            .stdin(Stdio::null()),
    );
    let (probe4, src4) = wait_frame(&v4, SRTLA_TYPE_REG2);
    let (probe6, src6) = wait_frame(&v6, SRTLA_TYPE_REG2);
    assert_eq!(probe4, probe6);
    // Only v4 answers the probe so v4 wins RTT selection deterministically.
    v4.send_to(&SRTLA_TYPE_REG_NGP.to_be_bytes(), src4).unwrap();
    let (request, src) = wait_frame(&v4, SRTLA_TYPE_REG1);
    assert_eq!(src, src4);
    let mut group = [42; SRTLA_ID_LEN];
    group[..SRTLA_ID_LEN / 2].copy_from_slice(&request[2..2 + SRTLA_ID_LEN / 2]);
    let full = RegPacket::reg2(&group);
    assert_ne!(full, probe4);
    // Like an unconnected/multi-homed receiver, this endpoint replies from a
    // different local port without changing the sender's chosen destination.
    let alternate = UdpSocket::bind("127.0.0.1:0").unwrap();
    alternate.send_to(&full, src4).unwrap();
    for (peer, src) in [(&v4, src4), (&v6, src6)] {
        let (packet, from) = wait_frame(peer, SRTLA_TYPE_REG2);
        assert_eq!(from, src);
        assert_eq!(packet, full);
        peer.send_to(&SRTLA_TYPE_REG3.to_be_bytes(), src).unwrap();
    }
    sender.wait_for_log("connection established (active=2)");
    sender.stop();
}

#[test]
fn healthy_reload_joins_the_existing_group_from_the_added_family() {
    let v6 = UdpSocket::bind("[::1]:0").unwrap();
    let port = v6.local_addr().unwrap().port();
    let v4 = UdpSocket::bind(("127.0.0.1", port)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    std::fs::write(&ips, "127.0.0.1\n").unwrap();
    let mut sender = Sender::spawn(
        Command::new(BIN)
            .args(["0", "127.0.0.1", &port.to_string()])
            .arg(&ips)
            .args(["--receiver-ipv6", "::1", "--listen-addr", "127.0.0.1"])
            .env("RUST_LOG", "info")
            .stdin(Stdio::null()),
    );
    let (probe, original) = wait_frame(&v4, SRTLA_TYPE_REG2);
    v4.send_to(&SRTLA_TYPE_REG_NGP.to_be_bytes(), original)
        .unwrap();
    let (request, from) = wait_frame(&v4, SRTLA_TYPE_REG1);
    assert_eq!(from, original);
    let mut group = [51; SRTLA_ID_LEN];
    group[..SRTLA_ID_LEN / 2].copy_from_slice(&request[2..2 + SRTLA_ID_LEN / 2]);
    let full = RegPacket::reg2(&group);
    assert_ne!(probe, full);
    v4.send_to(&full, original).unwrap();
    assert_eq!(wait_frame(&v4, SRTLA_TYPE_REG2), (full, original));
    v4.send_to(&SRTLA_TYPE_REG3.to_be_bytes(), original)
        .unwrap();
    sender.wait_for_log("connection established (active=1)");

    std::fs::write(&ips, "127.0.0.1\n::1\n").unwrap();
    sender.signal("HUP");
    sender.wait_for_log("connection changes applied successfully");
    let (join, added) = wait_frame(&v6, SRTLA_TYPE_REG2);
    assert_eq!(join, full);
    assert_eq!(added.ip(), "::1".parse::<IpAddr>().unwrap());
    assert_eq!(v6.local_addr().unwrap().port(), port);
    v6.send_to(&SRTLA_TYPE_REG3.to_be_bytes(), added).unwrap();
    sender.wait_for_log("connection established (active=2)");
    sender.stop();
}

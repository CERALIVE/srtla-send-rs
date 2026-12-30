//! Basic connectivity integration tests.
//!
//! Validates that srtla_send completes registration through real srtla_rec
//! and delivers original SRT data to both receiver interfaces.

mod common;

use std::time::Duration;

#[test]
fn test_two_link_registration() {
    check_both_links("reg2", |stack| {
        common::inject_stream(stack, 400, Duration::from_secs(3)).expect("registration traffic");
    });
}

#[test]
fn test_data_forwarding() {
    check_both_links("fwd", |stack| {
        common::inject_packets(stack, 100).expect("inject packets");
        // Keep sending distinct sequences during the original three-second window.
        common::inject_stream(stack, 400, Duration::from_secs(3)).expect("steady traffic");
    });
}

fn check_both_links(name: &str, inject: impl FnOnce(&network_sim::SrtlaTestStack)) {
    if common::skip_without_deps() {
        return;
    }

    let mut stack = common::start_stack(name, 2, &[]).expect("start stack");
    common::wait_until_ready(&stack);
    let dir = tempfile::tempdir().expect("private capture directory");
    let captures = stack
        .start_link_captures(dir.path())
        .expect("start link captures");
    inject(&stack);

    let output = stack.stop();
    drop(captures);
    common::dump_output(&output);

    let all_stderr: String = output.srtla_send_stderr.join("\n");
    assert!(
        !all_stderr.contains("PANIC") && !all_stderr.contains("panic"),
        "srtla_send panicked"
    );

    // Registration, keepalives and duplicate probes do not prove forwarding.
    for link in 0..2 {
        let path = dir.path().join(format!("recv_{link}.pcap"));
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
        let packets = network_sim::srt_data_seqs_from_pcap(&bytes)
            .unwrap_or_else(|e| panic!("parse {path:?}: {e}"));
        eprintln!("link {link}: {} original data arrivals", packets.len());
        assert!(!packets.is_empty(), "no original data on link {link}");
    }
}

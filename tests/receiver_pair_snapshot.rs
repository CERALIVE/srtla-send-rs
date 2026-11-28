#![cfg(target_os = "linux")]

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use sha2::{Digest, Sha256};

#[test]
fn both_dry_run_lists_follow_the_generation_that_passes_hash_validation() {
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips");
    let next_ips = dir.path().join("next-ips");
    let map = dir.path().join("map");
    let next_map = dir.path().join("next-map");
    let old = "127.0.0.1\n::1\n";
    let new = "::1\n127.0.0.2\n";
    let sidecar = |generation, contents: &str, v4, v6_first| {
        let mut rows = [
            json!({"link_id":"v4", "ip":v4, "iface":"lo"}),
            json!({"link_id":"v6", "ip":"::1", "iface":"lo"}),
        ];
        if v6_first {
            rows.reverse();
        }
        json!({
            "schema_version": 1,
            "generation": generation,
            "ips_file_sha256": Sha256::digest(contents).iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "links": rows,
        })
        .to_string()
    };
    fs::write(&map, sidecar(6, old, "127.0.0.1", false)).unwrap();
    fs::write(&next_map, sidecar(7, new, "127.0.0.2", true)).unwrap();
    fs::write(&next_ips, new).unwrap();
    assert!(Command::new("mkfifo").arg(&ips).status().unwrap().success());

    let child = Command::new("timeout")
        .args(["--kill-after=1s", "7s"])
        .arg(env!("CARGO_BIN_EXE_srtla_send"))
        .args(["0", "127.0.0.1", "5001"])
        .arg(&ips)
        .args(["--receiver-ipv6", "::1", "--dry-run", "--bind-map"])
        .arg(&map)
        .env("RUST_LOG", "error")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Keep the first read parked on the old inode until both new paths are
    // published. A second independent read now sees different bytes and order.
    let deadline = Instant::now() + Duration::from_secs(4);
    let writer = loop {
        match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&ips)
        {
            Ok(file) => break Ok(file),
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => break Err(e),
        }
    };
    if let Ok(mut writer) = writer {
        fs::rename(next_ips, ips).unwrap();
        fs::rename(next_map, map).unwrap();
        writer.write_all(old.as_bytes()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.ends_with(concat!(
            "source uplink IPs (2):\n  ::1\n  127.0.0.2\n",
            "bind-map generation 7 maps 2 uplink(s):\n",
            "  ::1 on lo [v6]\n  127.0.0.2 on lo [v4]\n",
        )),
        "{stdout}"
    );
}

//! Where the sender's uplink set comes from, across startup and every reload.
//!
//! Two sources, and only one of them is new. Without `--bind-map` the sender
//! reads `BIND_IPS_FILE` exactly as it always has and every uplink is unmapped —
//! no hashing, no sidecar, no new failure mode. With `--bind-map` the same IP
//! file is read through the ADR-003 pair protocol, and the resolution decides
//! whether the mapping is in force, whether the last valid one is retained, or
//! whether the sender falls open to legacy behavior with the ambiguity named.
//!
//! This type owns the one piece of state that decision needs: the last mapping
//! actually applied. That is what distinguishes a startup degradation (nothing
//! to retain, so collisions are excluded and reported) from a reload degradation
//! (a live bond is already interface-pinned, so it is kept running).

use anyhow::Result;
use smallvec::SmallVec;
use tracing::{debug, info, warn};

use super::connections::{specs_from_effective_links, specs_from_ips};
use crate::bind_map::{
    BindMapDisposition, BindMapError, BindMapPaths, BindMapReport, MappedPool, PairRead,
    ResolvePhase, SystemIfaces, ValidateCtx, check_generation, read_pair, resolve,
};
use crate::net::UplinkSpec;
use crate::sender::read_weighted_ip_list;

/// The two file paths the sender's link set is derived from.
#[derive(Debug, Clone, Copy)]
pub struct SenderPaths<'a> {
    pub ips_file: &'a str,
    /// `None` means legacy: the bind-map module is never entered.
    pub bind_map: Option<&'a str>,
}

/// The outcome of one bind-map pair read: the IP file that was hashed, plus the
/// mapping derived from exactly those bytes.
///
/// Unix-only because its sole consumer is the `SIGHUP` reload channel, and
/// `SIGHUP` does not exist on Windows.
#[cfg(unix)]
pub type PairReadResult = Result<PairRead, BindMapError>;

/// Read the `(ips_file, sidecar)` pair off disk.
///
/// Free-standing and owning its arguments so a `SIGHUP` can run it on a spawned
/// task: the read is bounded but not instant (a hash mismatch is retried for up
/// to 2 s), and stalling the packet-forwarding loop for that long would be a
/// worse regression than a slightly later reload.
///
/// The file reads themselves are synchronous and the sender runs on one runtime
/// thread, so the pair is read on the blocking pool: a read held up by slow
/// storage would otherwise stop forwarding with it. The retry sleep still runs
/// on the runtime's timer, which the thread running the runtime keeps driving.
pub async fn read_bind_map(
    ips_file: String,
    sidecar: String,
    prior: Option<MappedPool>,
) -> Result<PairRead, BindMapError> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let oracle = SystemIfaces;
        runtime.block_on(read_pair(
            BindMapPaths {
                ips_file: std::path::Path::new(&ips_file),
                sidecar: std::path::Path::new(&sidecar),
            },
            ValidateCtx {
                ifaces: &oracle,
                prior: prior.as_ref(),
            },
        ))
    })
    .await
    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
}

/// One `SIGHUP` reload read for a spawned task, numbered in the order the reads
/// were started.
///
/// It carries no prior mapping: the generation rule is checked when the read
/// is adopted, against the mapping applied by then (ADR-003 §4.3).
#[cfg(unix)]
pub struct ReloadRead {
    order: u64,
    ips_file: String,
    sidecar: String,
}

#[cfg(unix)]
impl ReloadRead {
    /// Run the read, answering with its order number.
    pub async fn run(self) -> (u64, Result<PairRead, BindMapError>) {
        (
            self.order,
            read_bind_map(self.ips_file, self.sidecar, None).await,
        )
    }
}

pub struct LinkSource {
    ips_file: String,
    sidecar: Option<String>,
    last_valid: Option<MappedPool>,
    installed: SmallVec<UplinkSpec, 4>,
    report: BindMapReport,
    /// Reload reads can finish out of order, so each is numbered and an older
    /// one is never adopted after a newer one.
    #[cfg(unix)]
    reads_started: u64,
    #[cfg(unix)]
    newest_adopted: u64,
}

#[derive(Default)]
pub(super) struct ResolvedLinks {
    pub links: SmallVec<UplinkSpec, 4>,
    mapping: Option<MappedPool>,
    report: BindMapReport,
}

impl LinkSource {
    #[must_use]
    pub fn new(paths: &SenderPaths<'_>) -> Self {
        Self {
            ips_file: paths.ips_file.to_string(),
            sidecar: paths.bind_map.map(ToString::to_string),
            last_valid: None,
            installed: SmallVec::new(),
            // A legacy run never resolves, so the default is what it reports for
            // its whole lifetime: absent, running legacy, nothing excluded.
            report: BindMapReport::default(),
            #[cfg(unix)]
            reads_started: 0,
            #[cfg(unix)]
            newest_adopted: 0,
        }
    }

    #[must_use]
    pub fn is_mapped(&self) -> bool {
        self.sidecar.is_some()
    }

    /// The last resolution's telemetry projection (ADR-003 §6.4).
    #[must_use]
    pub fn report(&self) -> &BindMapReport {
        &self.report
    }

    #[cfg(unix)]
    pub(super) fn reload_order(&self) -> Option<u64> {
        self.is_mapped().then_some(self.newest_adopted)
    }

    /// What a degradation leaves running: a live bond keeps its last valid
    /// mapped pool, a startup that never had one falls open to legacy.
    fn retention(&self) -> BindMapDisposition {
        if self.last_valid.is_some() {
            BindMapDisposition::RetainedLastValid
        } else {
            BindMapDisposition::LegacyUniqueOnly
        }
    }

    /// The arguments a pair read needs.
    #[must_use]
    pub fn read_args(&self) -> Option<(String, String, Option<MappedPool>)> {
        let sidecar = self.sidecar.clone()?;
        Some((self.ips_file.clone(), sidecar, self.last_valid.clone()))
    }

    /// Start a `SIGHUP` reload read, numbered after every read started before it.
    #[must_use]
    #[cfg(unix)]
    pub fn begin_reload(&mut self) -> Option<ReloadRead> {
        let sidecar = self.sidecar.clone()?;
        self.reads_started += 1;
        Some(ReloadRead {
            order: self.reads_started,
            ips_file: self.ips_file.clone(),
            sidecar,
        })
    }

    /// Adopt a finished reload read, or `None` when a newer one was already
    /// adopted: applying it then would put an older uplink set back. A newer
    /// read counts even when it failed (ADR-003 §4.3).
    #[cfg(unix)]
    pub(super) fn prepare_reload(
        &mut self,
        order: u64,
        read: Result<PairRead, BindMapError>,
    ) -> Option<ResolvedLinks> {
        if order <= self.newest_adopted {
            return None;
        }
        self.newest_adopted = order;
        let mut candidate = self.resolve_read(read);
        if candidate.mapping.is_none() && !self.installed.is_empty() {
            // Diagnostics only: even a degraded fallback may not replace an
            // installed pool or redial rows that never made it into that pool.
            if self.last_valid.is_none() {
                candidate.report.disposition = self.report.disposition.clone();
            }
            candidate.links.clear();
        }
        Some(candidate)
    }

    /// The uplink set to start with.
    ///
    /// The `Err` arm is reserved for an unreadable `BIND_IPS_FILE`, matching the
    /// legacy contract: an empty start is not fatal, it waits for a `SIGHUP`.
    pub(super) async fn prepare_startup(&self) -> Result<ResolvedLinks> {
        let Some((ips_file, sidecar, prior)) = self.read_args() else {
            let (ips, weights) = read_weighted_ip_list(&self.ips_file).await?;
            return Ok(ResolvedLinks {
                links: specs_from_ips(&ips, &weights),
                mapping: None,
                report: BindMapReport::default(),
            });
        };
        let read = read_bind_map(ips_file, sidecar, prior).await;
        Ok(self.resolve_read(read))
    }

    fn resolve_read(&self, read: Result<PairRead, BindMapError>) -> ResolvedLinks {
        let pair = match read {
            Ok(pair) => pair,
            Err(err) => {
                debug!("bind-map read failed: {err}");
                // The outer Err means BIND_IPS_FILE itself was unusable, so no
                // resolution ran. Report the degradation anyway — leaving the
                // previous status standing would tell a UI the map is still
                // active while the sender is running on nothing new.
                return ResolvedLinks {
                    links: SmallVec::new(),
                    mapping: None,
                    report: BindMapReport::degraded(err.reason(), self.retention()),
                };
            }
        };
        // Judged against the mapping applied now, not the one current when the
        // read started: overlapping reads can be adopted in between.
        let map = pair
            .map
            .and_then(|pool| check_generation(&pool, self.last_valid.as_ref()).map(|()| pool));
        let phase = match self.last_valid.as_ref() {
            Some(last_valid) => ResolvePhase::Reload { last_valid },
            None => ResolvePhase::Startup,
        };
        let resolution = resolve(map, &pair.ips, phase);
        ResolvedLinks {
            links: specs_from_effective_links(&resolution.links),
            report: BindMapReport::from(&resolution),
            mapping: resolution.applied,
        }
    }

    /// Only an installed pool advances the coherent mapping watermark. At
    /// startup the digest and rows of the *input* remain intact even when the
    /// installed subset is smaller.
    pub(super) fn commit(&mut self, candidate: ResolvedLinks, installed: SmallVec<UplinkSpec, 4>) {
        if installed.is_empty() && candidate.mapping.is_some() {
            return;
        }
        if let Some(mapping) = candidate.mapping {
            self.last_valid = Some(mapping);
        }
        self.installed = installed;
        self.report = candidate.report;
        log_outcome(&self.report);
        for group in &self.report.disposition.collisions {
            let ip = group.ip.parse::<std::net::IpAddr>().ok();
            if self.installed.iter().any(|spec| Some(spec.ip) == ip) {
                warn!(
                    "bind-map unusable: source IP {}; installed line {}, excluding line(s) {:?}",
                    group.ip, group.effective_index, group.excluded_indices
                );
            } else {
                warn!(
                    "bind-map unusable: source IP {}; no representative installed, excluding \
                     line(s) {:?}",
                    group.ip, group.excluded_indices
                );
            }
        }
    }

    /// An unusable read can change diagnostics, but never the installed pool.
    pub(super) fn publish_diagnostics(&mut self, candidate: ResolvedLinks) {
        if candidate.mapping.is_none() {
            self.report = candidate.report;
            log_outcome(&self.report);
        }
    }

    #[cfg(test)]
    pub async fn startup(&mut self) -> Result<SmallVec<UplinkSpec, 4>> {
        let candidate = self.prepare_startup().await?;
        let links = candidate.links.clone();
        self.commit(candidate, links.clone());
        Ok(links)
    }

    #[cfg(test)]
    pub fn adopt(&mut self, read: Result<PairRead, BindMapError>) -> SmallVec<UplinkSpec, 4> {
        let candidate = self.resolve_read(read);
        if candidate.mapping.is_none() && !self.installed.is_empty() {
            let retained = self.installed.clone();
            self.publish_diagnostics(candidate);
            return retained;
        }
        let links = candidate.links.clone();
        self.commit(candidate, links.clone());
        links
    }

    #[cfg(all(test, unix))]
    pub fn adopt_reload(
        &mut self,
        order: u64,
        read: Result<PairRead, BindMapError>,
    ) -> Option<SmallVec<UplinkSpec, 4>> {
        let unreadable = read.is_err();
        let candidate = self.prepare_reload(order, read)?;
        if candidate.links.is_empty() {
            self.publish_diagnostics(candidate);
            return Some(if unreadable {
                SmallVec::new()
            } else {
                self.installed.clone()
            });
        }
        let links = candidate.links.clone();
        self.commit(candidate, links.clone());
        Some(links)
    }
}

fn log_outcome(report: &BindMapReport) {
    let disposition = report.disposition.state;
    if let Some(reason) = report.bind_map_status.reason {
        warn!("bind-map degraded: {reason} ({disposition})");
    } else {
        info!("bind-map {} ({disposition})", report.bind_map_status.state);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::OpenOptions;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::read_bind_map;

    const BOUND: Duration = Duration::from_secs(5);

    #[test]
    fn retained_degraded_startup_logs_the_installed_disposition_not_the_proposal() {
        use super::{LinkSource, SenderPaths};
        use crate::bind_map::{BindMapError, IpsFile, PairRead};

        let mut source = LinkSource::new(&SenderPaths {
            ips_file: "ips",
            bind_map: Some("map"),
        });
        let read = |text: &str| {
            Ok(PairRead {
                ips: IpsFile::from_bytes(text.as_bytes()).unwrap(),
                map: Err(BindMapError::Unreadable {
                    path: "map".into(),
                    detail: "fixture".into(),
                }),
            })
        };
        let initial = source.resolve_read(read("127.0.0.1\n"));
        let installed = initial.links.clone();
        source.commit(initial, installed);
        let (logs, _capture) = super::super::test_log::capture();
        let discarded = source
            .prepare_reload(2, read("127.0.0.2\n127.0.0.2\n"))
            .unwrap();
        assert!(discarded.links.is_empty());
        source.publish_diagnostics(discarded);
        assert_eq!(
            source.installed[0].ip,
            "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
        );
        let trace = logs.text();
        assert!(!trace.contains("running line"), "{trace}");
        assert!(!trace.contains("127.0.0.2"), "{trace}");
        assert!(
            trace.contains("bind-map degraded: unreadable (legacy_unique_only)"),
            "{trace}"
        );
    }

    #[tokio::test]
    async fn rejected_newer_outcome_fences_old_reads_without_adopting_its_map() {
        use super::{LinkSource, SenderPaths};
        use crate::bind_map::{
            BindMapError, BindMapRow, IfaceName, IpsFile, LinkId, MappedPool, PairRead,
        };

        let row = |id: &str, ip: &str| BindMapRow {
            link_id: LinkId::parse(id).unwrap(),
            ip: ip.parse().unwrap(),
            iface: IfaceName::parse("lo").unwrap(),
            id_path: None,
            weight: 1,
        };
        let read = |generation, rows: Vec<BindMapRow>| {
            let ip_text = rows
                .iter()
                .map(|r| format!("{}\n", r.ip))
                .collect::<String>();
            let ips = IpsFile::from_bytes(ip_text.as_bytes()).unwrap();
            let ips_file_sha256 = ips.sha256().to_owned();
            Ok(PairRead {
                ips,
                map: Ok(MappedPool {
                    generation,
                    ips_file_sha256,
                    rows,
                }),
            })
        };
        let a = row("installed", "127.0.0.1");
        let b = row("startup-bind-failed", "127.0.0.2");
        let mut source = LinkSource::new(&SenderPaths {
            ips_file: "ips",
            bind_map: Some("sidecar"),
        });
        let start = source.resolve_read(read(1, vec![a.clone(), b.clone()]));
        let installed = start.links.iter().take(1).cloned().collect();
        source.commit(start, installed);
        let committed_report = source.report().clone();
        let rejected = source
            .prepare_reload(2, read(2, vec![row("rejected", "127.0.0.3")]))
            .unwrap();
        assert!(!rejected.links.is_empty());
        drop(rejected); // Required binds did not all succeed.
        assert!(source.prepare_reload(1, read(1, vec![a.clone()])).is_none());
        assert_eq!(source.last_valid.as_ref().unwrap().generation, 1);
        assert_eq!(source.report(), &committed_report);

        let mut changed = b.clone();
        changed.link_id = LinkId::parse("changed-unbound-row").unwrap();
        let stale = source.prepare_reload(3, read(1, vec![a, changed])).unwrap();
        assert!(stale.links.is_empty());
        source.publish_diagnostics(stale);
        assert_eq!(source.report().bind_map_status.reason, Some("malformed"));
        assert_eq!(source.installed.len(), 1);
        assert_eq!(source.last_valid.as_ref().unwrap().rows[1], b);
        let empty = source.prepare_reload(4, read(4, vec![])).unwrap();
        assert!(empty.links.is_empty());
        let degraded = source.report().clone();
        source.publish_diagnostics(empty);
        assert_eq!(source.report(), &degraded);
        let unreadable = source
            .prepare_reload(
                5,
                Err(BindMapError::Unreadable {
                    path: "ips".into(),
                    detail: "test read failure".into(),
                }),
            )
            .unwrap();
        assert!(unreadable.links.is_empty());
        source.publish_diagnostics(unreadable);
        assert_eq!(source.report().disposition.state, "retained_last_valid");
        assert_eq!(
            source.installed[0].link_id.as_ref().unwrap().as_str(),
            "installed"
        );
    }

    /// The IP file is a FIFO. The read opens it and then waits for data that only
    /// comes when the writer closes its end, and the sender's one runtime thread
    /// has to keep running while that read waits.
    #[test]
    fn a_pending_pair_read_leaves_the_runtime_thread_free() {
        let dir = tempfile::tempdir().unwrap();
        let ips = dir.path().join("ips.txt");
        let fifo = std::ffi::CString::new(ips.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path and a plain permission mode.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

        let (read_opened_tx, read_opened_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let writer_path = ips.clone();
        // A blocking open of the write end returns only once the read has opened
        // the FIFO, so it marks the read as started. Holding the write end keeps
        // the read waiting until the test releases it or the bound runs out.
        let writer = std::thread::spawn(move || {
            let write_end = OpenOptions::new().write(true).open(&writer_path).unwrap();
            let _ = read_opened_tx.send(());
            let _ = release_rx.recv_timeout(BOUND);
            drop(write_end);
        });

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (read_started, read_was_pending) = runtime.block_on(async {
            let read = tokio::spawn(read_bind_map(
                ips.display().to_string(),
                dir.path().join("bind-map.json").display().to_string(),
                None,
            ));
            let started = tokio::time::timeout(BOUND, read_opened_rx).await.is_ok();
            let pending = started && !read.is_finished();
            let _ = release_tx.send(());
            let _ = tokio::time::timeout(BOUND, read).await;
            (started, pending)
        });
        runtime.shutdown_timeout(Duration::from_secs(1));
        // Satisfies the writer's open if the read never got that far. Held until
        // the writer is joined, so a writer that reaches its open late still
        // finds a reader instead of blocking forever.
        let fallback_reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&ips)
            .unwrap();
        writer.join().unwrap();
        drop(fallback_reader);

        assert!(
            read_started,
            "the bind-map pair read never opened the IP file"
        );
        assert!(
            read_was_pending,
            "the bind-map pair read held the runtime thread while it waited"
        );
    }
}

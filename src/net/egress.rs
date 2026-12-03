//! Per-interface egress lifecycle: ifindex staleness, removal, and rebinding.
//!
//! `SO_BINDTODEVICE` resolves an interface *name* to an ifindex **once**, at
//! `setsockopt` time. After an unplug/replug the socket still holds the old
//! ifindex, and the kernel answers every `sendto` with `ENODEV` (the device is
//! gone) or `ENETUNREACH` (it is down). Neither error heals: the socket can
//! never be made to work again, so it must be recreated and the name
//! re-resolved.
//!
//! That is the whole reason this type exists separately from the socket. The
//! decisions — "re-resolve before every bind", "an `ENODEV` send invalidates
//! this socket", "a changed ifindex is a re-enumeration, not a no-op" — are pure
//! state transitions, so they are unit-testable against an injected resolver
//! without a real interface disappearing under the test.
//!
//! An **unmapped** link (no `--bind-map` row) has no interface at all. Every
//! method below is then a no-op that reports `Ok(None)` / `Unchanged`, which is
//! what keeps the legacy `SourceIpBinder` path byte-identical.

use std::io;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex, Weak};

use crate::bind_map::IfaceName;

/// Resolves an interface name to its current kernel ifindex.
///
/// Injected rather than called directly so the staleness transitions can be
/// driven deterministically in tests — a real interface cannot be made to
/// disappear mid-test without privileges.
pub trait IfaceResolver {
    /// The interface's current ifindex, or `None` if no such interface exists.
    fn ifindex(&self, iface: &str) -> Option<u32>;
}

/// The live host, via `if_nametoindex(3)`.
///
/// Never caches: a cached answer would authorize a bind against hardware that
/// is already gone, which is precisely the failure this module exists to catch.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemIfaceResolver;

#[cfg(unix)]
impl IfaceResolver for SystemIfaceResolver {
    fn ifindex(&self, iface: &str) -> Option<u32> {
        let name = std::ffi::CString::new(iface).ok()?;
        // SAFETY: `name` is a valid NUL-terminated C string that outlives the
        // call, and `if_nametoindex` only reads through it. It returns 0 on
        // failure, which is never a valid interface index.
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        (index != 0).then_some(index)
    }
}

#[cfg(not(unix))]
impl IfaceResolver for SystemIfaceResolver {
    fn ifindex(&self, _iface: &str) -> Option<u32> {
        None
    }
}

/// A send/bind failure that means the socket's egress binding is unusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressFault {
    /// `ENODEV` — the bound interface no longer exists.
    InterfaceGone,
    /// `ENETUNREACH` — the bound interface exists but has no usable route.
    NetworkUnreachable,
}

impl EgressFault {
    /// The operator-facing token for this fault.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InterfaceGone => "interface_gone",
            Self::NetworkUnreachable => "network_unreachable",
        }
    }
}

/// Classify an I/O error as an egress fault, if it is one.
///
/// Anything else (`EAGAIN`, `EMSGSIZE`, a peer-side refusal) is an ordinary
/// send error the existing recovery path already handles; only these two mean
/// the *binding* is dead.
#[cfg(unix)]
#[must_use]
pub fn classify_egress_fault(err: &io::Error) -> Option<EgressFault> {
    match err.raw_os_error() {
        Some(libc::ENODEV) => Some(EgressFault::InterfaceGone),
        Some(libc::ENETUNREACH) => Some(EgressFault::NetworkUnreachable),
        _ => None,
    }
}

/// Non-Unix hosts have no `SO_BINDTODEVICE`, so no send can carry an egress
/// fault: every error stays an ordinary send error.
#[cfg(not(unix))]
#[must_use]
pub fn classify_egress_fault(_err: &io::Error) -> Option<EgressFault> {
    None
}

/// Whether this link currently has a usable egress interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// The interface resolves (or the link is unmapped and needs none).
    Active,
    /// The named interface is gone. No socket is bound for this link until the
    /// name resolves again or a reload names one that exists — reconnecting on
    /// a name the kernel does not know would just burn the backoff.
    Removed,
}

/// What a periodic re-resolution found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressPoll {
    /// Same ifindex as the bound socket was created with.
    Unchanged,
    /// The interface re-enumerated under the same name — the socket holds a
    /// stale ifindex and must be recreated.
    Reenumerated { from: u32, to: u32 },
    /// The interface disappeared.
    Removed,
}

/// The egress-binding half of an uplink's lifecycle.
///
/// Owns exactly two facts: which interface this link egresses through (if any),
/// and whether the socket currently bound to it is still trustworthy.
#[derive(Debug)]
pub struct EgressLifecycle {
    iface: Option<IfaceName>,
    state: LinkState,
    /// ifindex the current socket was bound against. `None` before the first
    /// successful resolution, or while removed.
    bound_ifindex: Option<u32>,
    rebind_requested: bool,
    #[cfg(target_os = "linux")]
    observation: Option<InstalledObservation>,
    #[cfg(target_os = "linux")]
    birth_map: Option<u64>,
}

#[cfg(target_os = "linux")]
type ProcKey = (u64, u64);

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct ObservedBind {
    generation: u64,
    key: ProcKey,
    ifindex: u32,
    iface: IfaceName,
    retired: Mutex<bool>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct InstalledObservation(Arc<ObservedBind>);

#[cfg(target_os = "linux")]
impl Drop for InstalledObservation {
    fn drop(&mut self) {
        *self
            .0
            .retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(crate) struct ObservationSample(Weak<ObservedBind>, pub(crate) Option<u64>);

#[cfg(target_os = "linux")]
impl ObservationSample {
    #[cfg(test)]
    pub(crate) fn confirm(&self, generation: u64, key: ProcKey) -> bool {
        self.0.upgrade().is_some_and(|state| {
            state.generation == generation
                && state.key == key
                && state.retired.lock().is_ok_and(|retired| !*retired)
        })
    }

    pub(crate) fn with_current<T>(&self, emit: impl FnOnce(u64, ProcKey, u32) -> T) -> Option<T> {
        let bind = self.0.upgrade()?;
        if read_proc_key(&bind.iface) != Some(bind.key) {
            return None;
        }
        let retired = bind.retired.lock().ok()?;
        (!*retired).then(|| emit(bind.generation, bind.key, bind.ifindex))
    }

    pub(crate) fn with_hint<T>(&self, emit: impl FnOnce(u64, ProcKey, u32) -> T) -> Option<T> {
        let bind = self.0.upgrade()?;
        let retired = bind.retired.lock().ok()?;
        (!*retired).then(|| emit(bind.generation, bind.key, bind.ifindex))
    }
}

#[cfg(target_os = "linux")]
fn read_proc_key(iface: &IfaceName) -> Option<ProcKey> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    let path = Path::new("/proc/thread-self/net/dev_snmp6").join(iface.as_str());
    match std::fs::metadata(path) {
        Ok(metadata) => Some((metadata.dev(), metadata.ino())),
        Err(error) => {
            tracing::trace!(%error, "bind observation unavailable");
            None
        }
    }
}

// Manual so a copy never carries the proof of a socket it does not own.
impl Clone for EgressLifecycle {
    fn clone(&self) -> Self {
        Self {
            iface: self.iface.clone(),
            state: self.state,
            bound_ifindex: self.bound_ifindex,
            rebind_requested: self.rebind_requested,
            #[cfg(target_os = "linux")]
            observation: None,
            #[cfg(target_os = "linux")]
            birth_map: None,
        }
    }
}

impl Default for EgressLifecycle {
    fn default() -> Self {
        Self::unmapped()
    }
}

impl EgressLifecycle {
    /// A link with no bind-map row: legacy source-IP binding only.
    #[must_use]
    pub fn unmapped() -> Self {
        Self {
            iface: None,
            state: LinkState::Active,
            bound_ifindex: None,
            rebind_requested: false,
            #[cfg(target_os = "linux")]
            observation: None,
            #[cfg(target_os = "linux")]
            birth_map: None,
        }
    }

    /// A link pinned to `iface` via `SO_BINDTODEVICE`.
    #[must_use]
    pub fn for_iface(iface: IfaceName) -> Self {
        Self {
            iface: Some(iface),
            ..Self::unmapped()
        }
    }

    /// The lifecycle an uplink spec calls for: pinned when the bind-map named an
    /// interface, unmapped otherwise.
    #[must_use]
    pub fn for_spec(iface: Option<&IfaceName>) -> Self {
        match iface {
            Some(iface) => Self::for_iface(iface.clone()),
            None => Self::unmapped(),
        }
    }

    #[must_use]
    pub fn iface(&self) -> Option<&IfaceName> {
        self.iface.as_ref()
    }

    #[must_use]
    pub fn state(&self) -> LinkState {
        self.state
    }

    #[must_use]
    pub fn is_removed(&self) -> bool {
        self.state == LinkState::Removed
    }

    /// True once something invalidated the current socket (a fatal send error
    /// or a re-enumeration). The socket must be recreated, never reused.
    #[must_use]
    pub fn needs_rebind(&self) -> bool {
        self.rebind_requested
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn proc_key(&self) -> Option<ProcKey> {
        self.iface.as_ref().and_then(read_proc_key)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn install_observation(&mut self, generation: u64, key: ProcKey) {
        // `bound_ifindex` was resolved before the bind: a replug in between leaves
        // a number that no longer names the interface, which a consumer rejects.
        self.observation = self
            .iface
            .as_ref()
            .zip(self.bound_ifindex)
            .map(|(iface, ifindex)| {
                InstalledObservation(Arc::new(ObservedBind {
                    generation,
                    key,
                    ifindex,
                    iface: iface.clone(),
                    retired: Mutex::new(false),
                }))
            });
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn observation_sample(&self) -> Option<ObservationSample> {
        self.observation
            .as_ref()
            .map(|installed| ObservationSample(Arc::downgrade(&installed.0), self.birth_map))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn set_birth_map(&mut self, generation: u64) {
        self.birth_map = Some(generation);
    }

    fn retire_observation(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.observation = None;
        }
    }

    /// Re-resolve the interface by name. **Call this before every socket
    /// creation** — that is what keeps a replugged device from inheriting the
    /// previous ifindex.
    ///
    /// Returns the ifindex the new socket will bind against (`None` for an
    /// unmapped link).
    pub fn resolve_for_bind(
        &mut self,
        resolver: &dyn IfaceResolver,
    ) -> Result<Option<u32>, EgressFault> {
        self.retire_observation();
        let Some(iface) = self.iface.as_ref() else {
            self.state = LinkState::Active;
            self.rebind_requested = false;
            return Ok(None);
        };
        match resolver.ifindex(iface.as_str()) {
            Some(index) => {
                self.state = LinkState::Active;
                self.bound_ifindex = Some(index);
                self.rebind_requested = false;
                Ok(Some(index))
            }
            None => {
                self.state = LinkState::Removed;
                self.bound_ifindex = None;
                // Nothing to rebind to; its return or a reload, not a retry, is the way out.
                self.rebind_requested = false;
                Err(EgressFault::InterfaceGone)
            }
        }
    }

    /// Retire the old receipt, but leave a resolved replacement private until
    /// its socket opens. A failed open must not clear a pending rebind.
    pub(crate) fn prepare_rebind(
        &mut self,
        resolver: &dyn IfaceResolver,
    ) -> Result<Self, EgressFault> {
        self.retire_observation();
        let mut replacement = Self::for_spec(self.iface.as_ref());
        #[cfg(target_os = "linux")]
        {
            replacement.birth_map = self.birth_map;
        }
        match replacement.resolve_for_bind(resolver) {
            Ok(index) => {
                self.state = replacement.state;
                self.rebind_requested |= self.bound_ifindex != index;
                Ok(replacement)
            }
            Err(fault) => {
                // No device to retry against until the name returns.
                *self = replacement;
                Err(fault)
            }
        }
    }

    /// Re-resolve without binding, to catch a replug the send path has not hit
    /// yet. A changed ifindex requests a rebind; a vanished interface removes
    /// the link, and its return requests a rebind.
    pub fn poll(&mut self, resolver: &dyn IfaceResolver) -> EgressPoll {
        let Some(iface) = self.iface.as_ref() else {
            return EgressPoll::Unchanged;
        };
        match resolver.ifindex(iface.as_str()) {
            Some(index) => match self.bound_ifindex {
                Some(bound) if bound != index => {
                    self.retire_observation();
                    self.state = LinkState::Active;
                    self.rebind_requested = true;
                    EgressPoll::Reenumerated {
                        from: bound,
                        to: index,
                    }
                }
                bound => {
                    self.state = LinkState::Active;
                    // No bound index: the interface was seen missing, so the
                    // socket in hand still names the departed one.
                    self.rebind_requested |= bound.is_none();
                    EgressPoll::Unchanged
                }
            },
            None => {
                self.retire_observation();
                self.state = LinkState::Removed;
                self.bound_ifindex = None;
                self.rebind_requested = false;
                EgressPoll::Removed
            }
        }
    }

    /// Record a send failure. Returns the fault when the socket is now unusable,
    /// so the caller can recreate it instead of retrying on a dead binding.
    pub fn note_send_error(&mut self, err: &io::Error) -> Option<EgressFault> {
        // An unmapped link's socket is not device-bound, so these errno values
        // carry no ifindex meaning for it — leave the legacy path untouched.
        self.iface.as_ref()?;
        let fault = classify_egress_fault(err)?;
        self.retire_observation();
        match fault {
            EgressFault::InterfaceGone => {
                self.state = LinkState::Removed;
                self.bound_ifindex = None;
                self.rebind_requested = false;
            }
            EgressFault::NetworkUnreachable => self.rebind_requested = true,
        }
        Some(fault)
    }

    /// Adopt the interface a reload names for this link. Returns true when the
    /// binding changed, which obliges the caller to recreate the socket rather
    /// than carry ifindex-scoped state across.
    pub fn adopt(&mut self, iface: Option<IfaceName>) -> bool {
        let changed = self.iface != iface;
        if changed {
            self.retire_observation();
            self.iface = iface;
            self.bound_ifindex = None;
            self.rebind_requested = false;
        }
        // A reload is the sanctioned way out of `Removed`, even when the name
        // is unchanged: the operator may have replugged the device.
        self.state = LinkState::Active;
        changed
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// A resolver whose answers the test rewrites between calls, standing in for
    /// an interface being replugged or removed under a live socket.
    #[derive(Default)]
    struct ScriptedResolver(HashMap<String, u32>);

    impl ScriptedResolver {
        fn with(name: &str, index: u32) -> Self {
            let mut map = HashMap::new();
            map.insert(name.to_string(), index);
            Self(map)
        }

        fn set(&mut self, name: &str, index: Option<u32>) {
            match index {
                Some(index) => {
                    self.0.insert(name.to_string(), index);
                }
                None => {
                    self.0.remove(name);
                }
            }
        }
    }

    impl IfaceResolver for ScriptedResolver {
        fn ifindex(&self, iface: &str) -> Option<u32> {
            self.0.get(iface).copied()
        }
    }

    fn wwan0() -> IfaceName {
        IfaceName::parse("wwan0").expect("fixture name")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_changed_proc_entry_is_withheld_from_a_fresh_reply_only() {
        let lo = IfaceName::parse("lo").unwrap();
        let (dev, inode) = read_proc_key(&lo).expect("loopback proc entry");
        let mut egress = EgressLifecycle::for_iface(lo);
        egress
            .resolve_for_bind(&ScriptedResolver::with("lo", 1))
            .unwrap();
        egress.install_observation(5, (dev, inode));
        let sample = egress.observation_sample().unwrap();
        assert!(sample.with_current(|_, _, _| ()).is_some());

        // An adapter replaced under the same name answers with another entry.
        egress.install_observation(6, (dev, inode + 1));
        let sample = egress.observation_sample().unwrap();
        assert!(sample.with_current(|_, _, _| ()).is_none());
        assert!(sample.with_hint(|_, _, _| ()).is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn every_socket_retirement_path_revokes_the_bind_observation() {
        type Retire = fn(&mut EgressLifecycle, &mut ScriptedResolver);
        let paths: [(&str, Retire); 5] = [
            ("next bind", |egress, resolver| {
                let _ = egress.resolve_for_bind(resolver);
            }),
            ("re-enumerated", |egress, resolver| {
                resolver.set("wwan0", Some(12));
                egress.poll(resolver);
            }),
            ("removed", |egress, resolver| {
                resolver.set("wwan0", None);
                egress.poll(resolver);
            }),
            ("send fault", |egress, _| {
                egress.note_send_error(&io::Error::from_raw_os_error(libc::ENODEV));
            }),
            ("moved", |egress, _| {
                egress.adopt(Some(IfaceName::parse("wwan1").unwrap()));
            }),
        ];
        for (path, retire) in paths {
            let mut resolver = ScriptedResolver::with("wwan0", 7);
            let mut egress = EgressLifecycle::for_iface(wwan0());
            assert_eq!(egress.resolve_for_bind(&resolver), Ok(Some(7)));
            egress.install_observation(5, (1, 2));
            let sample = egress.observation_sample().unwrap();
            assert!(sample.confirm(5, (1, 2)), "{path}: fresh proof");
            assert_eq!(sample.with_hint(|_, _, index| index), Some(7), "{path}");
            assert!(
                egress.clone().observation_sample().is_none(),
                "{path}: clone"
            );
            retire(&mut egress, &mut resolver);
            assert!(!sample.confirm(5, (1, 2)), "{path}: survived retirement");
        }
    }

    #[test]
    fn an_unmapped_link_never_resolves_an_interface() {
        // Given: a link with no bind-map row, i.e. every legacy link.
        let mut egress = EgressLifecycle::unmapped();
        let resolver = ScriptedResolver::default();

        // When/Then: the whole module is a no-op for it, which is what keeps
        // the SourceIpBinder path byte-identical.
        assert_eq!(egress.resolve_for_bind(&resolver), Ok(None));
        assert_eq!(egress.poll(&resolver), EgressPoll::Unchanged);
        assert!(!egress.is_removed());
    }

    #[test]
    fn a_replugged_interface_is_caught_by_re_resolution_not_by_a_send() {
        // Given: a socket bound while wwan0 was ifindex 7.
        let mut resolver = ScriptedResolver::with("wwan0", 7);
        let mut egress = EgressLifecycle::for_iface(wwan0());
        assert_eq!(egress.resolve_for_bind(&resolver), Ok(Some(7)));

        // When: the device is replugged and re-enumerates under the same name.
        resolver.set("wwan0", Some(12));

        // Then: the tick sees it, and the stale socket must be recreated —
        // SO_BINDTODEVICE froze ifindex 7 and nothing else would notice.
        assert_eq!(
            egress.poll(&resolver),
            EgressPoll::Reenumerated { from: 7, to: 12 }
        );
        assert!(egress.needs_rebind());
        assert!(!egress.is_removed());
    }

    #[test]
    fn a_vanished_interface_removes_the_link_instead_of_asking_for_a_rebind() {
        // Given: a link bound to an interface that then disappears.
        let mut resolver = ScriptedResolver::with("wwan0", 7);
        let mut egress = EgressLifecycle::for_iface(wwan0());
        let _ = egress.resolve_for_bind(&resolver);
        resolver.set("wwan0", None);

        // When: the tick re-resolves.
        assert_eq!(egress.poll(&resolver), EgressPoll::Removed);

        // Then: there is nothing to rebind to, so the link waits for the
        // interface or a reload rather than burning the reconnect backoff on a
        // name the kernel does not know.
        assert!(egress.is_removed());
        assert!(!egress.needs_rebind());
    }

    #[cfg(unix)]
    #[test]
    fn an_enodev_send_removes_the_link_the_same_way_the_tick_would() {
        // Given: a device-bound link whose interface has gone.
        let resolver = ScriptedResolver::with("wwan0", 7);
        let mut egress = EgressLifecycle::for_iface(wwan0());
        let _ = egress.resolve_for_bind(&resolver);

        // When: the data path hits ENODEV before the next tick.
        let fault = egress.note_send_error(&io::Error::from_raw_os_error(libc::ENODEV));

        // Then: same verdict, reached from the other direction.
        assert_eq!(fault, Some(EgressFault::InterfaceGone));
        assert!(egress.is_removed());
    }

    #[cfg(unix)]
    #[test]
    fn an_ordinary_send_error_does_not_touch_the_binding() {
        // Given: a healthy device-bound link.
        let resolver = ScriptedResolver::with("wwan0", 7);
        let mut egress = EgressLifecycle::for_iface(wwan0());
        let _ = egress.resolve_for_bind(&resolver);

        // When: an everyday transient send error arrives.
        let fault = egress.note_send_error(&io::Error::from_raw_os_error(libc::EAGAIN));

        // Then: the existing recovery path owns it; the binding is still good.
        assert_eq!(fault, None);
        assert!(!egress.is_removed());
        assert!(!egress.needs_rebind());
    }

    #[cfg(unix)]
    #[test]
    fn an_unmapped_link_ignores_errno_values_that_only_mean_something_when_bound() {
        // Given: a legacy link, whose socket is not device-bound at all.
        let mut egress = EgressLifecycle::unmapped();

        // When/Then: ENODEV carries no ifindex meaning for it, so the legacy
        // recovery path is left exactly as it was.
        assert_eq!(
            egress.note_send_error(&io::Error::from_raw_os_error(libc::ENODEV)),
            None
        );
        assert!(!egress.is_removed());
    }

    #[test]
    fn a_reload_is_the_way_out_of_removed_even_when_the_name_is_unchanged() {
        // Given: a removed link whose operator has just replugged the modem.
        let mut resolver = ScriptedResolver::with("wwan0", 7);
        let mut egress = EgressLifecycle::for_iface(wwan0());
        let _ = egress.resolve_for_bind(&resolver);
        resolver.set("wwan0", None);
        let _ = egress.poll(&resolver);
        assert!(egress.is_removed());

        // When: a reload names the same interface again.
        let changed = egress.adopt(Some(wwan0()));

        // Then: the binding did not change, but the link is eligible again.
        assert!(!changed);
        assert!(!egress.is_removed());
    }

    #[cfg(unix)]
    #[test]
    fn an_interface_that_returns_is_rebound_however_it_was_seen_missing() {
        for route in ["tick", "send fault", "tick then same-name reload"] {
            // Given: a bound link whose interface was seen missing.
            let mut resolver = ScriptedResolver::with("wwan0", 7);
            let mut egress = EgressLifecycle::for_iface(wwan0());
            assert_eq!(egress.resolve_for_bind(&resolver), Ok(Some(7)));
            if route == "send fault" {
                egress.note_send_error(&io::Error::from_raw_os_error(libc::ENODEV));
            } else {
                resolver.set("wwan0", None);
                assert_eq!(egress.poll(&resolver), EgressPoll::Removed);
            }

            // When: the interface is there again, even under its old index.
            resolver.set("wwan0", Some(7));
            if route == "tick then same-name reload" {
                assert!(!egress.adopt(Some(wwan0())));
            }
            assert_eq!(egress.poll(&resolver), EgressPoll::Unchanged, "{route}");

            // Then: the socket in hand is not trusted again.
            assert!(egress.needs_rebind(), "{route}");
            assert!(!egress.is_removed(), "{route}");
        }
    }

    #[test]
    fn adopting_a_different_interface_reports_the_change_so_the_socket_is_recreated() {
        // Given: a link currently pinned to wwan0.
        let mut egress = EgressLifecycle::for_iface(wwan0());

        // When: a reload moves this link_id onto another interface.
        let changed = egress.adopt(Some(IfaceName::parse("wwan1").expect("fixture name")));

        // Then: the caller is told, because every byte of ifindex-scoped state
        // the old socket held describes an interface this link no longer uses.
        assert!(changed);
        assert_eq!(egress.iface().map(IfaceName::as_str), Some("wwan1"));
    }
}

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A control snapshot can retain this observation, never its socket.
#[derive(Clone, Debug)]
pub(crate) struct BindingProof {
    current: Arc<AtomicBool>,
}

impl BindingProof {
    pub(crate) fn is_current(&self) -> bool {
        self.current.load(Ordering::Acquire)
    }
}

/// The sole owner of the proof for one successfully bound socket generation.
#[derive(Debug)]
pub(super) struct InstalledBinding {
    observation: BindingProof,
    known: bool,
}

impl InstalledBinding {
    #[cfg(target_os = "linux")]
    pub(super) fn new(known: bool) -> Self {
        Self {
            observation: BindingProof {
                current: Arc::new(AtomicBool::new(true)),
            },
            known,
        }
    }

    pub(super) fn proof(&self) -> Option<&BindingProof> {
        self.known.then_some(&self.observation)
    }

    pub(super) fn invalidated(&self) -> bool {
        !self.observation.is_current()
    }

    pub(super) fn revoke(&self) {
        self.observation.current.store(false, Ordering::Release);
    }
}

impl Drop for InstalledBinding {
    fn drop(&mut self) {
        self.revoke();
    }
}

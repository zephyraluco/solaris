//! Execution state shared by an agent and its delegated jobs.
pub(crate) mod jobs;
use std::sync::Arc;
/// The executor owns the session until its task retires.
pub(crate) struct TurnLease {
    active: Arc<std::sync::atomic::AtomicBool>,
}

impl TurnLease {
    pub(crate) fn acquire(active: Arc<std::sync::atomic::AtomicBool>) -> Option<Self> {
        active
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()?;
        Some(Self { active })
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        self.active
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

pub(crate) mod agent;
pub(crate) mod connection;
pub(crate) mod event;
pub(crate) mod input;
pub(crate) mod mode;
pub(crate) mod queue;
pub(crate) mod services;

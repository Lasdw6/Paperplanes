use pp_vmm::VmmError;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

pub(crate) const MAX_GUEST_WORKERS: usize = 128;

/// Keeps guest work below Tokio's blocking pool capacity and allows one operation per VM.
#[derive(Default)]
pub(crate) struct GuestSlots(Mutex<HashSet<Uuid>>);

impl GuestSlots {
    pub(crate) fn acquire(self: &Arc<Self>, id: Uuid) -> Result<GuestPermit, VmmError> {
        let mut active = self
            .0
            .lock()
            .map_err(|_| VmmError::Driver("guest slot lock was poisoned".into()))?;
        if active.len() >= MAX_GUEST_WORKERS || !active.insert(id) {
            return Err(VmmError::GuestBusy);
        }
        Ok(GuestPermit(Arc::clone(self), id))
    }
}

pub(crate) struct GuestPermit(Arc<GuestSlots>, Uuid);

impl Drop for GuestPermit {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.0.lock() {
            active.remove(&self.1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_guest_work_cannot_queue_or_hold_other_sandboxes() {
        let slots = Arc::new(GuestSlots::default());
        let id = Uuid::new_v4();
        let permit = slots.acquire(id).unwrap();
        assert!(matches!(slots.acquire(id), Err(VmmError::GuestBusy)));
        assert!(slots.acquire(Uuid::new_v4()).is_ok());
        drop(permit);
        assert!(slots.acquire(id).is_ok());
    }
}

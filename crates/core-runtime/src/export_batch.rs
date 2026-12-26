//! Job-specific cancellation for hosts that submit the members of a batch separately.
//! Register before enqueueing. Ending the batch retires the ID, so a late command
//! cannot obtain a fresh, uncancelled flag for an old job.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

#[derive(Default)]
pub struct ExportBatches(Mutex<Registry>);

#[derive(Default)]
struct Registry {
    next: u32,
    active: HashMap<u32, Arc<AtomicBool>>,
}

impl ExportBatches {
    pub fn begin(&self) -> Result<u32, String> {
        let mut jobs = self.0.lock().map_err(|e| e.to_string())?;
        let id = jobs.next.checked_add(1).ok_or("Export IDs exhausted")?;
        jobs.next = id;
        jobs.active.insert(id, Arc::default());
        Ok(id)
    }

    pub fn flag(&self, id: u32) -> Result<Arc<AtomicBool>, String> {
        self.0
            .lock()
            .map_err(|e| e.to_string())?
            .active
            .get(&id)
            .cloned()
            .ok_or_else(|| "Export cancelled".to_string())
    }

    pub fn end(&self, id: u32) -> Result<(), String> {
        let mut jobs = self.0.lock().map_err(|e| e.to_string())?;
        if let Some(flag) = jobs.active.remove(&id) {
            flag.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reaches_active_and_queued_work_but_never_another_batch() {
        let jobs = ExportBatches::default();
        let a = jobs.begin().unwrap();
        let b = jobs.begin().unwrap();
        let active = jobs.flag(a).unwrap();
        let queued = jobs.flag(a).unwrap();
        assert!(!active.load(Ordering::SeqCst));
        jobs.end(a).unwrap();
        assert!(active.load(Ordering::SeqCst));
        assert!(queued.load(Ordering::SeqCst));
        assert!(jobs.flag(a).is_err());
        let next = jobs.begin().unwrap();
        jobs.end(a).unwrap();
        for id in [b, next] {
            assert!(!jobs.flag(id).unwrap().load(Ordering::SeqCst));
            jobs.end(id).unwrap();
            assert!(jobs.flag(id).is_err());
        }
    }
}

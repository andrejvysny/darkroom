//! Shared background rename recovery for both desktop hosts.
use crate::publication::{PublicationGate, SourceKey};
use core_db::Db;
use core_model::identity::ImageId;
use std::sync::Mutex;

pub fn recover(
    db: &Mutex<Db>,
    gate: &PublicationGate,
    stop: &dyn Fn() -> bool,
) -> Result<usize, String> {
    let epoch = gate.epoch();
    let snapshot = {
        let db = db.lock().map_err(|e| e.to_string())?;
        core_library::relink::Snapshot::capture(&db.conn).map_err(|e| e.to_string())?
    };
    let plan = snapshot.discover(stop).map_err(|e| e.to_string())?;
    if !plan.ambiguous.is_empty() {
        tracing::warn!(images=?plan.ambiguous,"Multiple matches or conflicting metadata. Relink explicitly.");
    }
    if stop() {
        return Ok(0);
    }
    let mut guard = gate
        .commit_guard(epoch)
        .map_err(|_| "Catalog changed".to_string())?;
    let changed = {
        let db = db.lock().map_err(|e| e.to_string())?;
        if stop() {
            return Ok(0);
        }
        plan.apply(&db.conn).map_err(|e| e.to_string())?
    };
    let count = changed.len();
    for row in changed {
        guard.replace_source(
            ImageId(row.id),
            SourceKey {
                hash: row.hash_hex,
                path: row.path,
            },
        );
    }
    Ok(count)
}

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{sync_channel, RecvTimeoutError, SyncSender},
    Arc,
};
use std::time::Duration;

/// One cancellable scanner. Coalesce focus notifications and release the
/// catalog handle between scans, including while the catalog is closed.
pub struct Watch {
    trigger: SyncSender<()>,
    stop: Arc<AtomicBool>,
    changed: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watch {
    pub fn start(
        catalog: Arc<crate::catalog::CatalogAdapter>,
        wake: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (trigger, rx) = sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let changed = Arc::new(AtomicBool::new(false));
        let quit = stop.clone();
        let refresh = changed.clone();
        let thread = std::thread::Builder::new()
            .name("photo-relink".into())
            .spawn(move || {
                while !quit.load(Ordering::Acquire) {
                    if let Ok((generation, db)) = catalog.shared() {
                        let result = recover(&db, &catalog.publications(), &|| {
                            quit.load(Ordering::Acquire) || !catalog.is_current(generation)
                        });
                        match result {
                            Ok(n) if n > 0 => {
                                refresh.store(true, Ordering::Release);
                                wake();
                            }
                            Err(error) => tracing::warn!(%error,"Photo relink deferred"),
                            _ => {}
                        }
                    }
                    if let Err(RecvTimeoutError::Disconnected) =
                        rx.recv_timeout(Duration::from_secs(30))
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            trigger,
            stop,
            changed,
            thread: Some(thread),
        })
    }
    pub fn notify(&self) {
        let _ = self.trigger.try_send(());
    }
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.notify();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

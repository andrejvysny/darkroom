//! Sequential full-resolution export worker.
//!
//! One background thread runs one [`ExportJob`] at a time, photo by photo: decode -> GPU render ->
//! border composite -> encode -> never-overwrite write. Cancel is checked between photos and
//! between the stages of a photo; a failing photo is counted and the batch continues. The
//! production body (`export_one`) is injected into the loop so tests drive ordering, cancel and
//! failure handling without a GPU.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;

use core_app::export::{ExportFormat, ExportResult, ExportStatus};
use core_model::identity::ImageId;
use core_model::DevelopParams;

#[path = "export_worker/render.rs"]
mod render;

pub use render::ExportDeps;

/// One photo of a job with its already de-duplicated output file name.
#[derive(Clone, Debug)]
pub struct ExportItem {
    pub image: ImageId,
    pub file_name: String,
    pub expected: Option<core_runtime::publication::SourceKey>,
    pub frozen: Option<Result<FrozenInput, String>>,
}

/// Captured together under one catalog lock. Interpretation and all pixel work
/// remain on the worker. A missing edit is distinct from a failed read.
#[derive(Clone, Debug)]
pub struct FrozenInput {
    generation: u64,
    source: core_runtime::publication::SourceKey,
    stored: Option<(String, i64, i64)>, // raw document, process version, catalog revision
}

#[derive(Clone, Debug)]
pub struct ExportJob {
    pub items: Vec<ExportItem>,
    pub dir: PathBuf,
    pub format: ExportFormat,
    pub quality: u8,
    /// The photo open in Develop with its in-memory (possibly unsaved) edit: exported as shown.
    pub open_doc: Option<(ImageId, Arc<DevelopParams>)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Written,
    /// Cancel was seen at a stage boundary; nothing was written.
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportEvent {
    /// One photo finished (written or failed).
    Progress {
        done: usize,
        failed: usize,
        total: usize,
    },
    Finished {
        done: usize,
        failed: usize,
        report: Vec<ExportResult>,
        dir: PathBuf,
    },
}

/// One photo's work; the production body renders on the GPU, tests inject their own.
pub type ExportBody =
    dyn Fn(&ExportJob, &ExportItem, &AtomicBool) -> Result<Outcome, String> + Send + Sync + 'static;

pub struct ExportWorker {
    catalog: Option<Arc<core_runtime::catalog::CatalogAdapter>>,
    jobs: Option<Sender<(ExportJob, Arc<AtomicBool>)>>,
    events: Receiver<ExportEvent>,
    pending: Mutex<Vec<Weak<AtomicBool>>>,
    thread: Option<JoinHandle<()>>,
}

impl ExportWorker {
    pub fn production(deps: ExportDeps, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let catalog = Arc::clone(&deps.catalog);
        let body: Arc<ExportBody> =
            Arc::new(move |job, item, cancel| render::export_one(&deps, job, item, cancel));
        let mut worker = Self::start(body, wake)?;
        worker.catalog = Some(catalog);
        Ok(worker)
    }

    pub fn start(body: Arc<ExportBody>, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let (jobs, job_rx) = mpsc::channel::<(ExportJob, Arc<AtomicBool>)>();
        let (tx, events) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("export".into())
            .spawn(move || {
                for (job, worker_cancel) in job_rx {
                    run_job(&job, &*body, &worker_cancel, &tx, &*wake);
                }
            })
            .map_err(|error| format!("could not start the export worker: {error}"))?;
        Ok(Self {
            catalog: None,
            jobs: Some(jobs),
            events,
            pending: Mutex::default(),
            thread: Some(thread),
        })
    }

    /// Queue a job. The host starts one at a time (its view is `Running` until `Finished`).
    pub fn start_job(&self, mut job: ExportJob) -> Result<(), String> {
        if let Some(catalog) = &self.catalog {
            render::freeze(catalog, &mut job)?;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        // Register before enqueue. A stop that races dequeue must remain latched.
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.retain(|job| job.strong_count() > 0);
        pending.push(Arc::downgrade(&cancel));
        self.jobs
            .as_ref()
            .ok_or_else(|| "the export worker has stopped".to_owned())?
            .send((job, cancel))
            .map_err(|_| "the export worker has stopped".to_owned())
    }

    /// Skip every photo not yet started and stop the running one at its next stage boundary.
    pub fn cancel(&self) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for job in pending.drain(..).filter_map(|weak| weak.upgrade()) {
            job.store(true, Ordering::SeqCst);
        }
    }

    pub fn drain(&self) -> Vec<ExportEvent> {
        self.events.try_iter().collect()
    }

    pub fn shutdown(&mut self) -> Result<(), String> {
        self.cancel();
        self.jobs = None;
        match self.thread.take().map(JoinHandle::join) {
            Some(Err(_)) => Err("the export worker thread panicked".into()),
            _ => Ok(()),
        }
    }
}

impl Drop for ExportWorker {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("{error}");
        }
    }
}

fn run_job(
    job: &ExportJob,
    body: &ExportBody,
    cancel: &AtomicBool,
    tx: &Sender<ExportEvent>,
    wake: &(dyn Fn() + Send + Sync),
) {
    let total = job.items.len();
    let (mut done, mut failed) = (0, 0);
    let mut report: Vec<_> = job
        .items
        .iter()
        .map(|item| ExportResult {
            image: item.image,
            source: item.expected.as_ref().map(|k| k.path.clone()),
            intended: job.dir.join(&item.file_name),
            format: job.format,
            status: ExportStatus::NotStarted,
        })
        .collect();
    for (item, result) in job.items.iter().zip(&mut report) {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(job, item, cancel)))
                .unwrap_or_else(|payload| {
                    Err(format!(
                        "export panicked: {}",
                        crate::photo_worker::panic_text(&*payload)
                    ))
                });
        match outcome {
            Ok(Outcome::Written) => {
                done += 1;
                result.status = ExportStatus::Written(result.intended.clone());
            }
            Ok(Outcome::Cancelled) => {
                result.status = ExportStatus::Cancelled;
                break;
            }
            Err(error) => {
                failed += 1;
                result.status = ExportStatus::Failed(error);
            }
        }
        if tx
            .send(ExportEvent::Progress {
                done,
                failed,
                total,
            })
            .is_err()
        {
            return; // host gone
        }
        wake();
    }
    let _ = tx.send(ExportEvent::Finished {
        done,
        failed,
        report,
        dir: job.dir.clone(),
    });
    wake();
}

#[cfg(test)]
#[path = "export_worker/tests.rs"]
mod tests;

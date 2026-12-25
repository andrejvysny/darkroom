use super::*;
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn job(count: i64) -> ExportJob {
    ExportJob {
        items: (1..=count)
            .map(|id| ExportItem {
                image: ImageId(id),
                expected: Some(core_runtime::publication::SourceKey {
                    path: format!("/src/{id}.CR3"),
                    hash: format!("{id:064x}"),
                }),
                frozen: None,
                file_name: format!("{id}.jpg"),
            })
            .collect(),
        dir: PathBuf::from("/out"),
        format: ExportFormat::Jpeg,
        quality: 92,
        open_doc: None,
    }
}

fn finished(worker: &ExportWorker) -> (Vec<ExportEvent>, ExportEvent) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    loop {
        seen.extend(worker.drain());
        if let Some(ExportEvent::Finished { .. }) = seen.last() {
            let last = seen.pop().unwrap();
            return (seen, last);
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn photos_run_sequentially_in_order_with_progress() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let body: Arc<ExportBody> = {
        let order = Arc::clone(&order);
        Arc::new(move |_, item, _| {
            order.lock().unwrap().push(item.image.0);
            Ok(Outcome::Written)
        })
    };
    let worker = ExportWorker::start(body, Arc::new(|| {})).unwrap();
    worker.start_job(job(3)).unwrap();
    let (progress, last) = finished(&worker);
    assert_eq!(*order.lock().unwrap(), [1, 2, 3]);
    assert_eq!(progress.len(), 3);
    assert_eq!(
        progress[2],
        ExportEvent::Progress {
            done: 3,
            failed: 0,
            total: 3
        }
    );
    let ExportEvent::Finished {
        done,
        failed,
        report,
        dir,
    } = last
    else {
        panic!("missing report")
    };
    assert_eq!(dir, PathBuf::from("/out"));
    assert_eq!((done, failed), (3, 0));
    assert_eq!(report.len(), 3);
    for (i, row) in report.iter().enumerate() {
        assert_eq!(row.image, ImageId(i as i64 + 1));
        assert_eq!(row.intended, dir.join(format!("{}.jpg", i + 1)));
        assert_eq!(row.status, ExportStatus::Written(row.intended.clone()));
        assert!(!row.retryable());
    }
}

#[test]
fn a_failing_photo_is_counted_and_the_batch_continues() {
    let body: Arc<ExportBody> = Arc::new(|_, item, _| match item.image.0 {
        2 => Err("boom".into()),
        3 => panic!("kaput"),
        _ => Ok(Outcome::Written),
    });
    let worker = ExportWorker::start(body, Arc::new(|| {})).unwrap();
    worker.start_job(job(4)).unwrap();
    let (_, last) = finished(&worker);
    let ExportEvent::Finished {
        done,
        failed,
        report,
        dir,
    } = last
    else {
        panic!("missing report")
    };
    assert_eq!(dir, PathBuf::from("/out"));
    assert_eq!((done, failed), (2, 2));
    assert_eq!(report.len(), 4);
    assert_eq!(report[1].status, ExportStatus::Failed("boom".into()));
    assert!(matches!(&report[2].status,ExportStatus::Failed(message) if message.contains("kaput")));
    assert!(report[1].retryable() && report[2].retryable());
    assert!(!report[0].retryable() && !report[3].retryable());
}

#[test]
fn cancel_lets_the_current_photo_finish_and_skips_the_rest() {
    let started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let ran = Arc::new(Mutex::new(Vec::new()));
    let body: Arc<ExportBody> = {
        let (started, release, ran) =
            (Arc::clone(&started), Arc::clone(&release), Arc::clone(&ran));
        Arc::new(move |_, item, _| {
            ran.lock().unwrap().push(item.image.0);
            started.store(true, Ordering::SeqCst);
            while !release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(Outcome::Written)
        })
    };
    let worker = ExportWorker::start(body, Arc::new(|| {})).unwrap();
    worker.start_job(job(5)).unwrap();
    while !started.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1));
    }
    worker.cancel();
    release.store(true, Ordering::SeqCst);
    let (_, last) = finished(&worker);
    assert_eq!(*ran.lock().unwrap(), [1]);
    let ExportEvent::Finished {
        done,
        failed,
        report,
        dir,
    } = last
    else {
        panic!("missing report")
    };
    assert_eq!(dir, PathBuf::from("/out"));
    assert_eq!((done, failed), (1, 0));
    assert_eq!(report.len(), 5);
    assert!(report[1..]
        .iter()
        .all(|r| r.status == ExportStatus::NotStarted && r.retryable()));
}

#[test]
fn a_new_job_after_a_cancelled_one_runs_normally() {
    let body: Arc<ExportBody> = Arc::new(|_, _, _| Ok(Outcome::Written));
    let worker = ExportWorker::start(body, Arc::new(|| {})).unwrap();
    worker.cancel();
    worker.start_job(job(2)).unwrap();
    let (_, last) = finished(&worker);
    assert!(matches!(last, ExportEvent::Finished { done: 2, .. }));
}

#[test]
fn open_doc_params_apply_to_the_open_image_only() {
    let edited = DevelopParams {
        exposure: 1.5,
        ..Default::default()
    };
    let open = (ImageId(1), Arc::new(edited.clone()));
    let stored = || {
        Ok(Some(DevelopParams {
            exposure: -2.0,
            ..Default::default()
        }))
    };
    let same = render::resolve_params(Some(&open), ImageId(1), || {
        panic!("stored edit must not be read for the open image")
    })
    .unwrap();
    assert_eq!(same, edited);
    let other = render::resolve_params(Some(&open), ImageId(2), stored).unwrap();
    assert_eq!(other.exposure, -2.0);
    let none = render::resolve_params(None, ImageId(2), || Ok(None)).unwrap();
    assert_eq!(none, DevelopParams::default());
    assert!(render::resolve_params(None, ImageId(2), || Err("bad".into())).is_err());
}

#[test]
fn cancel_is_latched_before_dequeue_and_does_not_leak_into_the_next_batch() {
    use std::sync::Barrier;
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let body: Arc<ExportBody> = {
        let (entered, release, calls) = (entered.clone(), release.clone(), calls.clone());
        Arc::new(move |_, _, cancel| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                entered.wait();
                release.wait();
                assert!(cancel.load(Ordering::SeqCst));
                return Ok(Outcome::Cancelled);
            }
            Ok(Outcome::Written)
        })
    };
    let mut worker = ExportWorker::start(body, Arc::new(|| {})).unwrap();
    worker.start_job(job(1)).unwrap();
    entered.wait();
    worker.start_job(job(3)).unwrap();
    worker.cancel();
    worker.cancel();
    worker.start_job(job(1)).unwrap();
    release.wait();
    let mut outcomes = vec![];
    while outcomes.len() < 3 {
        if let ExportEvent::Finished { done, .. } =
            worker.events.recv_timeout(Duration::from_secs(10)).unwrap()
        {
            outcomes.push(done);
        }
    }
    worker.shutdown().unwrap();
    assert_eq!(outcomes, [0, 0, 1]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn cancelled_render_is_distinct_from_unstarted_and_retains_all_failures() {
    let body: Arc<ExportBody> = Arc::new(|_, item, _| match item.image.0 {
        1 => Ok(Outcome::Written),
        2 => Err("destination already exists".into()),
        3 => Err("source changed".into()),
        4 => Err("invalid edit".into()),
        5 => Err("decode failed".into()),
        6 => Err("no space".into()),
        7 => Err("permission denied".into()),
        8 => Ok(Outcome::Cancelled),
        _ => panic!("rendered after cancellation"),
    });
    let worker = ExportWorker::start(body, Arc::new(|| {})).unwrap();
    worker.start_job(job(9)).unwrap();
    let (_, last) = finished(&worker);
    let ExportEvent::Finished {
        done,
        failed,
        report,
        ..
    } = last
    else {
        panic!("missing report")
    };
    assert_eq!((done, failed, report.len()), (1, 6, 9));
    assert!(report[1..7]
        .iter()
        .all(|r| matches!(r.status, ExportStatus::Failed(_))));
    assert_eq!(report[7].status, ExportStatus::Cancelled);
    assert_eq!(report[8].status, ExportStatus::NotStarted);
    assert_eq!(
        report.iter().map(|r| r.image.0).collect::<Vec<_>>(),
        (1..=9).collect::<Vec<_>>()
    );
}

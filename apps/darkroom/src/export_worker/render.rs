//! The production export body: one photo through the develop pipeline to a new file.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{ExportItem, ExportJob, FrozenInput, Outcome};
use crate::photo_worker::unsupported_reason;
use core_app::export::ExportFormat;
use core_model::document::{EditDocument, ReadStatus};
use core_model::identity::{ImageId, CURRENT_PROCESS_VERSION};
use core_model::DevelopParams;
use core_pipeline::{DevelopPipeline, GpuContext};
use core_runtime::catalog::CatalogAdapter;
use core_runtime::export_io::{ensure_not_source, publish_verified};

/// What the production body needs.
pub struct ExportDeps {
    pub catalog: Arc<CatalogAdapter>,
    pub ctx: GpuContext,
    pub pipeline: Arc<DevelopPipeline>,
}

/// Edit values for `image`: the open document's when it is that image (unsaved edits export as
/// shown), else the stored edit, else defaults when none was ever saved. `stored` is only called
/// for the latter.
pub(super) fn resolve_params(
    open_doc: Option<&(ImageId, Arc<DevelopParams>)>,
    image: ImageId,
    stored: impl FnOnce() -> Result<Option<DevelopParams>, String>,
) -> Result<DevelopParams, String> {
    if let Some((open, params)) = open_doc {
        if *open == image {
            return Ok((**params).clone());
        }
    }
    Ok(stored()?.unwrap_or_default())
}

fn stored_params(json: String, version: i64) -> Result<DevelopParams, String> {
    let document = EditDocument::read(json, version);
    match (document.status(), document.preview()) {
        (ReadStatus::Supported, Some(params)) => Ok(params.clone()),
        _ => Err("the stored edit cannot be interpreted by this build".into()),
    }
}

/// Capture every requested row before the first render. A stale selection or missing
/// photo belongs to its own result and must not suppress the rest of the batch.
pub(super) fn freeze(catalog: &CatalogAdapter, job: &mut ExportJob) -> Result<(), String> {
    let (generation, database) = catalog.shared().map_err(|e| e.to_string())?;
    let db = database.try_lock().map_err(|_| {
        "The catalog is busy. Retry export when the current operation finishes.".to_string()
    })?;
    let mut query = db
        .conn
        .prepare(
            "SELECT i.path, lower(hex(i.content_hash)), e.params, e.process_version, e.revision
         FROM images i LEFT JOIN edits e ON e.image_id=i.id WHERE i.id=?1",
        )
        .map_err(|e| e.to_string())?;
    for item in &mut job.items {
        let captured = query
            .query_row([item.image.0], |r| {
                let source = core_runtime::publication::SourceKey {
                    path: r.get(0)?,
                    hash: r.get(1)?,
                };
                let stored = match r.get::<_, Option<String>>(2)? {
                    Some(json) => Some((json, r.get(3)?, r.get(4)?)),
                    None => None,
                };
                Ok(FrozenInput {
                    generation,
                    source,
                    stored,
                })
            })
            .map_err(|e| format!("Cannot capture the requested photo. {e}"))
            .and_then(|input| {
                if item.expected.as_ref() != Some(&input.source) {
                    Err(
                        "The selected source changed. Reselect the photo before exporting."
                            .to_string(),
                    )
                } else {
                    Ok(input)
                }
            });
        item.frozen = Some(captured);
    }
    Ok(())
}

fn frozen_params(
    job: &ExportJob,
    item: &ExportItem,
    input: &FrozenInput,
) -> Result<DevelopParams, String> {
    // Check the disk document even when Develop has a preview. An unsupported
    // field must never disappear silently from a rendered deliverable.
    let stored = input
        .stored
        .as_ref()
        .map(|(json, version, revision)| {
            stored_params(json.clone(), *version)
                .map_err(|e| format!("Edit revision {revision} cannot be exported. {e}"))
        })
        .transpose()?;
    resolve_params(job.open_doc.as_ref(), item.image, || Ok(stored))
}

pub(super) fn export_one(
    deps: &ExportDeps,
    job: &ExportJob,
    item: &ExportItem,
    cancel: &AtomicBool,
) -> Result<Outcome, String> {
    let stopped = || cancel.load(Ordering::SeqCst);
    if stopped() {
        return Ok(Outcome::Cancelled);
    }
    let gate = deps.catalog.publications();
    let sequence = gate.sequence();
    let (generation, database) = deps
        .catalog
        .shared()
        .map_err(|error| format!("the catalog is not open: {error}"))?;
    let input = item
        .frozen
        .as_ref()
        .ok_or("Missing export snapshot")?
        .as_ref()
        .map_err(Clone::clone)?;
    if generation != input.generation {
        return Err("The catalog changed after this batch was queued.".into());
    }
    let path = &input.source.path;
    let expected_hash = &input.source.hash;
    let token = gate
        .capture_at(item.image, input.source.clone(), sequence)
        .map_err(|_| "Source changed before export".to_string())?;
    let mut params = frozen_params(job, item, input)?;
    let dest = job.dir.join(&item.file_name);
    let sources = {
        let db = database.lock().map_err(|e| e.to_string())?;
        core_library::index::all_image_paths(&db.conn).map_err(|e| e.to_string())?
    };
    ensure_not_source(&dest, &sources)?;
    if let Some(reason) = unsupported_reason(&params) {
        return Err(format!(
            "{reason} edits cannot be exported by this build yet"
        ));
    }
    params.display_referred = core_raw::is_display(Path::new(path));
    if stopped() {
        return Ok(Outcome::Cancelled);
    }

    let linear = crate::render_source::decode_checked(Path::new(path), expected_hash)?;
    // Full-res export needs a source-sized GPU texture; fail with a clear message instead of an
    // opaque pipeline error.
    let max_edge = deps.ctx.max_texture_dim;
    if linear.width > max_edge || linear.height > max_edge {
        return Err(format!(
            "image is {}×{} but this GPU supports at most {max_edge}px per side for export",
            linear.width, linear.height
        ));
    }
    if stopped() {
        return Ok(Outcome::Cancelled);
    }
    let (rgba, cw, ch) = deps
        .pipeline
        .render_cropped_with_ai_coverages(&deps.ctx, &linear, &params, &[])
        .map_err(|e| e.to_string())?;
    if stopped() {
        return Ok(Outcome::Cancelled);
    }
    let (rgba, width, height) = if params.border.is_active() {
        core_pipeline::frame_rgba8(
            &rgba,
            cw,
            ch,
            params.border.color_rgba8(),
            params.border.size,
            params.border.aspect(),
        )
    } else {
        (rgba, cw, ch)
    };
    let quality = job.quality.clamp(1, 100);
    let bytes = match job.format {
        ExportFormat::Png => core_pipeline::rgba8_to_png(&rgba, width, height),
        ExportFormat::Jpeg => core_pipeline::rgba8_to_jpeg(&rgba, width, height, quality),
    }
    .map_err(|e| e.to_string())?;

    // Re-checked after the render: a long render is a window for the catalog to change.
    if !deps.catalog.is_current(generation) {
        return Err("the catalog was closed during the export".into());
    }
    if !publish_verified(&gate, &token, &database, &dest, &bytes, stopped)? {
        return Ok(Outcome::Cancelled);
    }
    log_export(&database, item.image, &params, job.format, quality);
    Ok(Outcome::Written)
}

/// Export is the strongest edit-quality endorsement (legacy `develop.export`); best-effort.
fn log_export(
    database: &core_runtime::catalog::SharedDb,
    image: ImageId,
    params: &DevelopParams,
    format: ExportFormat,
    quality: u8,
) {
    let format = match format {
        ExportFormat::Jpeg => "jpeg",
        ExportFormat::Png => "png",
    };
    let event = core_library::Event {
        ts_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)),
        session_id: "native".into(),
        app_version: env!("CARGO_PKG_VERSION").into(),
        event_type: "develop.export".into(),
        image_id: Some(image.0),
        process_version: Some(CURRENT_PROCESS_VERSION.0),
        params_after: serde_json::to_string(params).ok(),
        context: Some(serde_json::json!({ "format": format, "quality": quality }).to_string()),
        ..Default::default()
    };
    let db = database.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(error) = core_library::append_event(&db.conn, &event) {
        eprintln!("export event not logged: {error}");
    }
}

#[cfg(test)]
fn export_fixture(color: [u8; 3]) -> Option<(tempfile::TempDir, ExportDeps, ExportJob)> {
    use core_db::{rusqlite::params, Db};
    use std::{
        fs,
        sync::{Arc, Mutex},
    };
    let ctx = match GpuContext::new() {
        Ok(ctx) => ctx,
        Err(core_pipeline::PipelineError::NoAdapter)
            if std::env::var_os("DARKROOM_REQUIRE_GPU").is_none() =>
        {
            eprintln!("No GPU available for export test");
            return None;
        }
        Err(e) => panic!("GPU initialization failed. {e}"),
    };
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_path_buf();
    let path = dir.join("source.png");
    let write = |color: [u8; 3]| {
        image::RgbImage::from_pixel(32, 32, image::Rgb(color))
            .save(&path)
            .unwrap()
    };
    write(color);
    let original = fs::read(&path).unwrap();
    let hash = core_raw::content_hash(&original);
    let db = Db::open_in_memory().unwrap();
    db.conn
        .execute(
            "INSERT INTO images(content_hash,file_size,path,original_filename,status,imported_at)
        VALUES(?1,?2,?3,'source.png','present',0)",
            params![&hash[..], original.len() as i64, path.to_str().unwrap()],
        )
        .unwrap();
    let image = ImageId(db.conn.last_insert_rowid());
    let item = ExportItem {
        image,
        file_name: "out.png".into(),
        expected: Some(core_runtime::publication::SourceKey {
            path: path.display().to_string(),
            hash: core_raw::hex(&hash),
        }),
        frozen: None,
    };
    let job = ExportJob {
        dir: dir.clone(),
        items: vec![item.clone()],
        quality: 95,
        format: ExportFormat::Png,
        open_doc: None,
    };
    let catalog = Arc::new(CatalogAdapter::from_shared(Arc::new(Mutex::new(db))));
    let pipeline = Arc::new(DevelopPipeline::new(&ctx));
    let deps = ExportDeps {
        catalog,
        ctx,
        pipeline,
    };
    Some((temp, deps, job))
}

#[test]
fn export_refuses_replaced_source_bytes() {
    use std::fs;
    let Some((temp, deps, mut job)) = export_fixture([255, 0, 0]) else {
        return;
    };
    let dir = temp.path();
    freeze(&deps.catalog, &mut job).unwrap();
    let item = &job.items[0];
    let cancel = AtomicBool::new(false);
    let out = dir.join(&item.file_name);
    let pixel = || image::open(&out).unwrap().to_rgb8().get_pixel(16, 16).0;
    assert_eq!(
        export_one(&deps, &job, item, &cancel).unwrap(),
        Outcome::Written
    );
    let control = pixel();
    assert!(control[0] > 240 && control[1] < 15);
    fs::remove_file(&out).unwrap();
    image::RgbImage::from_pixel(32, 32, image::Rgb([0u8, 255, 0]))
        .save(dir.join("source.png"))
        .unwrap();
    let result = export_one(&deps, &job, item, &cancel);
    assert!(result.unwrap_err().contains("no longer matches"));
    assert!(!out.exists());
    let (_, db) = deps.catalog.shared().unwrap();
    assert_eq!(
        core_library::events::event_count(&db.lock().unwrap().conn).unwrap(),
        1
    );
}

#[test]
fn queued_photo_uses_original_edit_revision_and_rejects_an_unreadable_document() {
    use core_db::Db;
    use std::sync::Mutex;
    let db = Db::open_in_memory().unwrap();
    let mut job = ExportJob {
        dir: "/unused".into(),
        items: vec![],
        quality: 95,
        format: ExportFormat::Png,
        open_doc: None,
    };
    for (i, path) in ["a.png", "b.png"].iter().enumerate() {
        let hash = core_raw::content_hash(path.as_bytes());
        db.conn.execute("INSERT INTO images(content_hash,file_size,path,original_filename,status,imported_at) VALUES(?1,3,?2,?2,'present',0)",core_db::rusqlite::params![&hash[..],path]).unwrap();
        let image = ImageId(db.conn.last_insert_rowid());
        job.items.push(ExportItem {
            image,
            file_name: format!("out{i}.png"),
            expected: Some(core_runtime::publication::SourceKey {
                hash: core_raw::hex(&hash),
                path: path.to_string(),
            }),
            frozen: None,
        });
    }
    let id = job.items[1].image.0;
    let catalog = CatalogAdapter::from_shared(Arc::new(Mutex::new(db)));
    let (_, shared) = catalog.shared().unwrap();
    let save =
        |json: &str| core_library::set_edit(&shared.lock().unwrap().conn, id, 6, json, 42).unwrap();
    save(r#"{"exposure":1.5}"#);
    freeze(&catalog, &mut job).unwrap();
    save(r#"{"exposure":-2.0}"#);
    let params = |job: &ExportJob| {
        let item = &job.items[1];
        frozen_params(job, item, item.frozen.as_ref().unwrap().as_ref().unwrap())
    };
    assert_eq!(params(&job).unwrap().exposure, 1.5);
    for bad in ["{bad", r#"{"unknownFutureEdit":4}"#] {
        save(bad);
        freeze(&catalog, &mut job).unwrap();
        assert!(params(&job).is_err());
        assert_eq!(
            core_library::get_edit(&shared.lock().unwrap().conn, id)
                .unwrap()
                .as_deref(),
            Some(bad)
        );
    }
    shared
        .lock()
        .unwrap()
        .conn
        .execute("UPDATE images SET path='relinked.png' WHERE id=?1", [id])
        .unwrap();
    freeze(&catalog, &mut job).unwrap();
    assert!(job.items[1].frozen.as_ref().unwrap().is_err());
}

#[test]
fn frozen_edit_matches_develop_pixels_including_crop_and_local_mask() {
    use core_pipeline::{ComponentKind, LocalAdjust, Mask, MaskComponent, MaskOp};
    let Some((dir, deps, mut job)) = export_fixture([140, 112, 90]) else {
        return;
    };
    let mut edit = DevelopParams::default();
    edit.crop.hw = 0.25;
    edit.crop.hh = 0.375;
    edit.masks.push(Mask {
        name: "darken center".into(),
        components: vec![MaskComponent {
            kind: ComponentKind::Radial {
                center: [0.5, 0.5],
                radius: [0.18, 0.18],
                angle: 0.0,
                feather: 0.0,
            },
            op: MaskOp::Add,
            invert: false,
            feather: false,
        }],
        adjust: LocalAdjust {
            exposure: -2.0,
            ..Default::default()
        },
        opacity: 1.0,
        enabled: true,
    });
    let id = job.items[0].image.0;
    let (_, db) = deps.catalog.shared().unwrap();
    let save = |json: &str, time| {
        core_library::set_edit(&db.lock().unwrap().conn, id, 6, json, time).unwrap()
    };
    save(&serde_json::to_string(&edit).unwrap(), 1);
    freeze(&deps.catalog, &mut job).unwrap();
    // The catalog changes while an earlier batch member is rendering.
    save(r#"{"exposure":2.0}"#, 2);
    let item = &job.items[0];
    let input = item.expected.as_ref().unwrap();
    let source = crate::render_source::decode_checked(Path::new(&input.path), &input.hash).unwrap();
    let prepared = deps.pipeline.prepare(&deps.ctx, &source).unwrap();
    let view = crate::photo_worker::fit_view(16, 24);
    edit.display_referred = true;
    let render = |params: &DevelopParams| {
        deps.pipeline
            .render_view(&deps.ctx, &prepared, params, &view)
            .unwrap()
    };
    let expected = render(&edit);
    edit.masks.clear();
    assert_ne!(
        expected,
        render(&edit),
        "the mask must actually affect these pixels"
    );
    assert_eq!(
        export_one(&deps, &job, item, &AtomicBool::new(false)).unwrap(),
        Outcome::Written
    );
    let actual = image::open(dir.path().join(&item.file_name))
        .unwrap()
        .to_rgba8();
    assert_eq!(actual.dimensions(), (16, 24));
    assert_eq!(actual.into_raw(), expected);
}

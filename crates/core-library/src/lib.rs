//! core-library — watched-root indexing, thumbnail cache, and catalog queries.

pub mod analysis;
pub mod collections;
pub mod cull;
pub mod decode_failure;
pub mod edits;
pub mod error;
pub mod events;
pub mod face;
pub mod face_cluster;
pub mod features;
pub mod index;
pub mod keywords;
pub mod maintenance;
pub mod merge;
pub mod outbox;
pub mod pairs;
pub mod pano_detect;
pub mod presets;
pub mod query;
pub mod reconcile;
pub mod reject;
pub mod relink;
pub mod remove;
pub mod settings;
pub mod sidecar;
pub mod snapshots;
pub mod suggest;
pub mod thumbs;
pub mod trash;

pub use analysis::{
    analysis_facets, caption_for_image, detections_for_image, embedding_for_image,
    existing_analysis, image_scan_state, insert_analysis, labeled_images, presence_for_image,
    present_image_count, present_images, present_targets_after, present_targets_in,
    record_attempts, scope_image_ids, set_user_label, set_user_label_many, stale_count,
    stale_count_in, stale_targets, stale_targets_in, user_labels, AnalysisInput, AnalyzeTarget,
    CaptionRow, DetectionRow, FacetRow, ImageScanState, LabeledImage, PresenceRow, ScanScope,
    ScopeCounts, StageAttempt, StageId, StagePending, StageSpec, StageState, StaleTarget,
    UserLabels, CLIP_EMBEDDING_ID, FACE_DETECTION_ID, PANORAMA_STAGE_ID, SCOPE_CHUNK,
};
pub use collections::{
    add_images_to_collection, collections_for_image, create_collection, delete_collection,
    list_collections, remove_images_from_collection, rename_collection, CollectionRow,
};
pub use cull::{set_flag, set_flag_many, set_label, set_label_many, set_rating, set_rating_many};
pub use decode_failure::{
    clear_decode_failure, decode_failure_counts, forget_decode_failures, list_decode_failures,
    record_decode_failure, record_failure_facts, skippable_failures, DecodeFailureCounts,
    DecodeFailureRow, FailureFacts,
};
pub use edits::{
    get_edit, get_edit_with_process_version, get_edit_with_version, save_edit_expecting_source,
    save_edit_with_intent, set_edit, thumb_precheck,
};
pub use error::LibError;
pub use events::{append_event, context_with_suggested, event_count, ids_json, Event};
pub use face::{
    assign_face_person, confirm_face, create_person, delete_all_face_data, faces_for_clustering,
    faces_summary, image_faces, list_people, merge_people, person_faces, prune_empty_unnamed,
    reconcile_faces, reject_face, set_person_cover, set_person_hidden, set_person_name, FaceInput,
    ImageFaceRow, PersonFaceRow, PersonRow,
};
pub use face_cluster::{
    apply_cluster_plan, cluster_assign, cluster_snapshot, has_dirty_faces, plan_clusters,
    ungrouped_face_count, ClusterParams, ClusterPlan, ClusterSnapshot, ClusterStats,
};
pub use features::{
    compute_features, count_images_missing_features, has_features, images_missing_features,
    images_missing_features_after, set_image_features, ImageFeatures,
};
pub use index::{
    add_root, enumerate_raws, existing_paths, image_kind, insert_image, now_epoch, process_bytes,
    process_file, relink_missing_image, scan_root, IndexStats, ProcessedImage, SUPPORTED_EXT,
    THUMB_SIZE,
};
pub use keywords::{
    add_keyword_to_image, add_keyword_to_images, create_or_get_keyword, delete_keyword,
    keywords_for_image, list_keywords, remove_keyword_from_image, KeywordRow,
};
pub use maintenance::reap_dangling_import_sessions;
pub use merge::insert_hdr_image;
pub use outbox::{
    complete_outbox, defer_outbox, fail_outbox, mirror_state, mirrored_revision, next_outbox_due,
    pending_outbox, pending_outbox_keyed, reset_outbox_schedule, MirrorState, OutboxCompletion,
    OutboxCursor, OutboxItem,
};
pub use pairs::{link_pair, pair_info, primary_of, secondaries_of, unlink_pair, PairInfo};
pub use presets::{
    delete_preset, get_preset, insert_preset, is_builtin, list_presets, seed_builtin_preset,
    unique_name, update_preset, PresetFull, PresetSummary,
};
pub use query::{
    count_images, date_tree, image_by_id, list_folders, merge_sources, present_image_ids,
    query_images, rejected_ids, DateNode, DateTreeYear, FolderRow, ImageRow, MergeSources,
    QueryParams, SourceRow,
};
pub use reconcile::{reconcile, ReconcileStats};
pub use reject::{
    delete_rejected, delete_rejected_with, finalize_delete_rejected, plan_delete_rejected,
    summarize_rejected, RejectDeleteResult, RejectPlan, RejectSummary,
};
pub use remove::{remove_from_catalog, RemoveResult};
pub use settings::{
    animal_detector_size, default_scan_stages, face_stage_enabled, get_meta, library_root,
    mask_ai_tier, preview_edge, scan_stages, set_animal_detector_size, set_face_stage_enabled,
    set_library_root, set_mask_ai_tier, set_meta, set_preview_edge, set_scan_stages,
    set_thumb_cache_cap, thumb_cache_cap, DEFAULT_ANIMAL_DETECTOR_SIZE, DEFAULT_THUMB_CACHE_CAP,
    PREVIEW_EDGE_MAX, PREVIEW_EDGE_MIN,
};
pub use sidecar::{
    hydrate_if_blank, rebuild_from_sidecars, sidecar_snapshot, staging_path, write_all_sidecars,
    write_sidecar, write_snapshot, write_staged, Sidecar, SidecarWrite,
};
pub use snapshots::{
    create_snapshot, delete_snapshot, get_snapshot_params, list_snapshots, rename_snapshot,
    unique_snapshot_name, SnapshotSummary,
};
pub use suggest::{
    assemble_samples, current_model, label_count_delta, score_all, suggest_status, train_and_store,
    LabelCounts, SuggestStatus, TrainOutcome,
};
pub use thumbs::ThumbCache;

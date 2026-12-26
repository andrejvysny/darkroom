import { beginExportBatch, developGetEdit, endExportBatch, exportImage, type ImageRow } from "./ipc";
import { developPersistence } from "./developPersistence";
import { useAppStore } from "../store/app";

/** One image queued for export. `captureDate` feeds the `{date}` token. */
export interface ExportTarget {
  id: number;
  path: string;
  contentHash: string;
  filename: string;
  captureDate: number | null;
  importedAt: number;
}

export type ExportFormat = "jpeg" | "png";

/** Session report. Preserve the source identity when preparing an explicit retry. */
export interface ExportResult {
  target: ExportTarget;
  format: ExportFormat;
  intended: string;
  actual: string | null;
  status: "written" | "failed" | "cancelled" | "not started";
  reason: string | null;
}

export interface ExportOptions {
  /** Destination folder (absolute). */
  dir: string;
  /** Filename template with {original} {date} {seq} tokens (no extension). */
  template: string;
  format: ExportFormat;
  /** JPEG quality 1..100 (ignored for PNG). */
  quality: number;
}

export function toExportTarget(row: ImageRow): ExportTarget {
  return {
    id: row.id,
    path: row.path,
    contentHash: row.contentHash,
    filename: row.filename,
    captureDate: row.captureDate,
    importedAt: row.importedAt,
  };
}

/**
 * Open the Export modal for the given image ids (resolved against the shared library set). Used by
 * the TopBar button, command palette, ⌘⇧E and the Library selection bar. No-op toast if none resolve.
 */
export function openExport(ids: number[]): void {
  const st = useAppStore.getState();
  const byId = new Map(st.libraryImages.map((r) => [r.id, r]));
  const targets = ids
    .map((id) => byId.get(id))
    .filter((r): r is ImageRow => r != null)
    .map(toExportTarget);
  if (targets.length === 0) {
    st.setToast("Select a photo to export");
    return;
  }
  st.setExportTargets(targets);
}

/** epoch seconds → UTC `YYYY-MM-DD`. */
function ymd(epochSec: number): string {
  const d = new Date(epochSec * 1000);
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getUTCFullYear()}-${p(d.getUTCMonth() + 1)}-${p(d.getUTCDate())}`;
}

// Characters illegal in a filename on macOS/Windows → replaced with '_'.
const ILLEGAL = /[/\\:*?"<>|]/g;

/**
 * Resolve a filename template against one image's tokens, returning the base name (no extension),
 * sanitized. `{original}` = source basename sans ext, `{date}` = YYYY-MM-DD, `{seq}` = 1-based
 * zero-padded index.
 */
export function applyTemplate(
  template: string,
  vars: { original: string; dateStr: string; seq: number },
): string {
  const base = vars.original.replace(/\.[^.]+$/, "");
  const out = template
    .replace(/\{original\}/g, base)
    .replace(/\{date\}/g, vars.dateStr)
    .replace(/\{seq\}/g, String(vars.seq).padStart(3, "0"))
    .replace(ILLEGAL, "_")
    .trim();
  return out || base || "image";
}

/** The base name a target resolves to under `template` at position `seq` (1-based). For live preview. */
export function previewName(
  target: ExportTarget,
  template: string,
  seq: number,
): string {
  return applyTemplate(template, {
    original: target.filename,
    dateStr: target.captureDate == null ? "unknown" : ymd(target.captureDate),
    seq,
  });
}

/**
 * Export a batch of images (1 or many) to `opts.dir` using their saved develop params. Names come
 * from the template; collisions are de-duplicated case-insensitively (macOS APFS default) with a
 * `-N` suffix. Toasts progress + result.
 */
export async function runExportBatch(
  targets: ExportTarget[],
  opts: ExportOptions,
  signal?: AbortSignal,
  onProgress?: (label: string) => void,
): Promise<ExportResult[]> {
  const setToast = useAppStore.getState().setToast;
  if (targets.length === 0) {
    setToast("Select photos to export");
    return [];
  }
  const ext = opts.format === "png" ? "png" : "jpg";
  const used = new Set<string>();
  // Freeze all requested edits before the first render.
  // Failed saves remain dirty even when flush() resolves.
  const inputs = await Promise.allSettled(targets.map(async (t) => {
    await developPersistence.flush(t.id);
    if (developPersistence.isDirty(t.id)) {
      throw new Error("The current edit could not be saved. Retry the save first.");
    }
    return developGetEdit(t.id, true);
  }));
  const report: ExportResult[] = [];
  let batchId: number | undefined;
  let startError: unknown;
  if (!signal?.aborted) {
    try {
      batchId = await beginExportBatch();
    } catch (error) {
      startError = error;
    }
  }
  // The token exists before enqueue. A stop racing the IPC reply still
  // respects the worker's outcome for a file that has already been published.
  let ending: Promise<void> | undefined;
  const stop = () => {
    if (batchId == null) return;
    ending ??= endExportBatch(batchId).catch((error: unknown) => {
      setToast(`Could not confirm Stop. ${String(error)}`);
      ending = undefined;
    });
  };
  signal?.addEventListener("abort", stop, { once: true });
  try {
    for (const [i, target] of targets.entries()) {
      const name = previewName(target, opts.template, i + 1);
      let unique = name;
      for (let n = 1; used.has(unique.toLowerCase()); n++) unique = `${name}-${n}`;
      used.add(unique.toLowerCase());
      const intended = `${opts.dir}/${unique}.${ext}`;
      const item: ExportResult = {
        target, format: opts.format, intended, actual: null, status: "not started", reason: null,
      };
      report.push(item);
      if (signal?.aborted) {
        item.reason = "Batch stopped";
        continue;
      }
      try {
        const input = inputs[i];
        if (input.status === "rejected") throw input.reason;
        if (batchId == null) throw startError;
        const progress = `${target.filename} · ${i} complete · ${targets.length - i} remaining`;
        onProgress?.(progress);
        await exportImage(target.id, input.value, opts.format, intended, opts.quality,
          [target.path, target.contentHash], batchId);
        item.status = "written";
        item.actual = intended;
      } catch (error) {
        item.reason = error instanceof Error ? error.message : String(error);
        item.status = item.reason === "Export cancelled" ? "cancelled" : "failed";
      }
    }
  } finally {
    signal?.removeEventListener("abort", stop);
    stop();
    await ending;
  }
  useAppStore.getState().setExportReport(report);
  const done = report.filter((r) => r.actual !== null).length;
  const failures = report.filter((r) => r.status === "failed");
  const cancelled = report.filter((r) => r.status === "cancelled").length;
  const skipped = report.length - done - failures.length - cancelled;
  const where = opts.dir.split(/[\\/]/).pop();
  const first = failures[0];
  const summary = first
    ? `Exported ${done}, ${failures.length} failed → ${where} — ${first.target.filename} — ${first.reason}`
    : `Exported ${done} → ${where}`;
  setToast([summary, cancelled && `${cancelled} cancelled`, skipped && `${skipped} not started`]
    .filter(Boolean).join(" · "));
  return report;
}

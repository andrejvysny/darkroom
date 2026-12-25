import { open } from "@tauri-apps/plugin-dialog";
import { listen } from "@tauri-apps/api/event";
import { useAppStore } from "../store/app";
import {
  appLibraryRoot,
  importCommit,
  type ImportMode,
  type ImportOptions,
  type ImportStats,
  type Pairing,
} from "./ipc";

/** Open the native folder picker; returns the chosen path (or null if cancelled). */
export async function pickFolder(title: string): Promise<string | null> {
  const picked = await open({ directory: true, title });
  return typeof picked === "string" ? picked : null;
}

/** The configured library root, if any (the default copy/move destination). */
export function resolveDest(): Promise<string | null> {
  return appLibraryRoot();
}

/**
 * Commit a staged import: copy/move/reference only the `selected` source paths, then apply the
 * on-import `options`. Subscribes to progress/done toasts; calls `onComplete` to refresh the library.
 */
export async function commitImport(
  source: string,
  mode: ImportMode,
  dest: string,
  selected: string[],
  options: ImportOptions,
  pairing: Pairing = "standalone",
  onComplete?: () => void,
): Promise<void> {
  const { setToast } = useAppStore.getState();

  // Subscribe before invoking so we don't miss early emissions.
  const unProgress = await listen<{ done: number; total: number }>(
    "import:progress",
    (ev) => setToast(`Importing ${ev.payload.done} / ${ev.payload.total}…`),
  );
  const unDone = await listen<ImportStats>("import:done", (ev) => {
    unProgress();
    unDone();
    const { added, skipped, sourceRetained, paired, unsupported, failed, failures } = ev.payload;
    const retained =
      sourceRetained > 0
        ? `, ${sourceRetained} original(s) retained`
        : "";
    const errors = (failed ? `, ${failed} failed` : "") + (failures?.length ? ` — ${failures[0]}` : "");
    const pairs = paired > 0 ? `, ${paired} paired` : "";
    // Unsupported files were never copied — say so rather than leaving them silently absent.
    const bad = unsupported > 0 ? `, ${unsupported} unsupported` : "";
    setToast(
      `Imported: added ${added}, skipped ${skipped}${pairs}${bad}${retained}${errors}`,
    );
    onComplete?.();
  });

  try {
    await importCommit(source, mode, dest, selected, options, pairing);
  } catch (err) {
    unProgress();
    unDone();
    setToast(`Import failed: ${String(err)}`);
  }
}

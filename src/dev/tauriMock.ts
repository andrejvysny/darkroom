// Dev-only mock Tauri backend — lets the frontend run (and be Playwright-tested) in a plain
// Chromium browser, where there is no Tauri runtime and `invoke` would otherwise throw.
//
// Activated from main.tsx ONLY when `import.meta.env.DEV && !("__TAURI_INTERNALS__" in window)`,
// so it is tree-shaken from production builds and stays inert inside the real `tauri dev` shell
// (which injects `__TAURI_INTERNALS__` before our code runs).
//
// What it provides:
//   • mockIPC handlers for the full ipc.ts command surface (returns fixture data)
//   • a fixture library of ImageRows + working filter/sort/paging + persistent cull edits
//   • thumb:// interception (rewrites <img> srcs to generated SVG placeholders)
//   • canvas-generated JPEG bytes for develop/loupe renders (responds to exposure/temp/tint)
//   • mocked windows + events (shouldMockEvents) so listen()/getCurrentWindow() don't hang
//
// See .claude/skills/darkroom-ui-testing for how this is driven via playwright-cli.

import {
  mockIPC,
  mockWindows,
  mockConvertFileSrc,
} from "@tauri-apps/api/mocks";
import type { InvokeArgs } from "@tauri-apps/api/core";
import { emit } from "@tauri-apps/api/event";
import {
  DEFAULT_PARAMS,
  LABEL_NONE,
  type ImageRow,
  type QueryParams,
  type PanoGroupRow,
  type PanoMemberRow,
  type BackupStatus,
} from "../lib/ipc";

const LIB_ROOT = "/Users/you/Pictures/Darkroom";
const FIXTURE_COUNT = 48;

let mockBackupStatus: BackupStatus = {
  lastMs: Date.now() - 2 * 60 * 60 * 1000,
  count: 3,
  dir: `${LIB_ROOT}/../../Library/Application Support/com.andrejvysny.darkroom/backups`,
};

// ── Fixture dataset ──────────────────────────────────────────────────────────

const FLAGS: ImageRow["flag"][] = ["none", "none", "pick", "none", "reject"];

/** Model badges over the fixture set. Only unflagged rows get one (the grid hides a suggestion once
 *  the user has decided), and the cycle leaves most rows un-badged — matching a real library, where
 *  a badge is the exception. Index 0 = suggested pick, index 3 = suggested reject. */
const SUGGESTED: ImageRow["suggested"][] = [
  "pick",
  null,
  null,
  "reject",
  null,
  null,
  null,
  null,
];
const SUGGESTION_SCORES: Record<string, number> = { pick: 0.91, reject: 0.07 };

function makeRows(n: number): ImageRow[] {
  const base = Math.floor(Date.UTC(2026, 4, 1) / 1000); // capture dates in epoch seconds
  return Array.from({ length: n }, (_, i): ImageRow => {
    const num = String(i + 1).padStart(4, "0");
    const flag = FLAGS[i % FLAGS.length];
    const suggested = flag === "none" ? SUGGESTED[i % SUGGESTED.length] : null;
    return {
      id: i + 1,
      contentHash: `mockhash${num}`,
      path: `${LIB_ROOT}/2026/2026-05-01/IMG_${num}.CR3`,
      filename: `IMG_${num}.CR3`,
      captureDate: base - i * 3600,
      cameraMake: "Canon",
      cameraModel: "Canon EOS R7",
      lens: "RF24-105mm F4 L IS USM",
      iso: 100 * (1 + (i % 6)),
      shutter: `1/${[125, 250, 500, 1000][i % 4]}`,
      aperture: [2.8, 4, 5.6, 8][i % 4],
      focalLength: [24, 35, 50, 85, 105][i % 5],
      width: 6960,
      height: 4640,
      orientation: 1,
      stars: i % 6,
      flag,
      colorLabel: null,
      editedAt: null,
      importedAt: base - i * 3600,
      format: "raw",
      // Every 7th fixture stands in for a RAW+JPEG shot, so the pair badge is exercisable.
      pairedCount: i % 7 === 0 ? 1 : 0,
      pairedTo: null,
      suggested,
      suggestionScore: suggested ? SUGGESTION_SCORES[suggested] : null,
    };
  });
}

const rows = makeRows(FIXTURE_COUNT);

// ── Dedup fixtures (DupGroup[] for the Duplicates view) ──────────────────────
function dupImg(r: ImageRow, sizeMb: number) {
  return {
    id: r.id,
    contentHash: r.contentHash,
    path: r.path,
    filename: r.filename,
    fileSize: Math.round(sizeMb * 1024 * 1024),
    captureDate: r.captureDate,
    stars: r.stars,
    iso: r.iso,
    shutter: r.shutter,
    aperture: r.aperture,
  };
}
const dupGroup = (
  key: string,
  category: string,
  picks: [number, number][],
) => ({
  key,
  category,
  images: picks.map(([id, mb]) => dupImg(rows[id - 1], mb)),
});
const DUP_GROUPS = [
  dupGroup("a1b2c3d4", "byte", [
    [1, 21.2],
    [2, 21.2],
  ]),
  dupGroup("e5f6a7b8", "capture", [
    [10, 20.1],
    [11, 22.4],
    [12, 18.7],
    [13, 21.0],
  ]),
  dupGroup("c9d0e1f2", "capture", [
    [20, 14.7],
    [21, 14.9],
  ]),
  dupGroup("p3a4b5c6", "perceptual", [
    [30, 12.1],
    [31, 12.3],
    [32, 11.8],
    [33, 12.2],
    [34, 12.0],
  ]),
];

// ── Panorama detection fixtures (PanoGroupRow[], built from the `rows` fixtures above so
//    thumbUrl mocking — which keys off contentHash — works for the review overlay) ───────────────

function panoMember(
  row: ImageRow,
  position: number,
  format: string | null = row.format,
  present = true,
): PanoMemberRow {
  return {
    imageId: row.id,
    contentHash: row.contentHash,
    filename: row.filename,
    captureDate: row.captureDate,
    format,
    position,
    present,
  };
}

const PANO_GROUPS: PanoGroupRow[] = [
  {
    id: 1,
    confidence: 2.41,
    status: "suggested",
    detectedAt: Math.floor(Date.UTC(2026, 6, 18, 9, 0) / 1000),
    mergedImageId: null,
    allRaw: true,
    members: [
      panoMember(rows[0], 0),
      panoMember(rows[1], 1),
      panoMember(rows[2], 2),
    ],
  },
  {
    id: 2,
    confidence: 1.32,
    status: "suggested",
    detectedAt: Math.floor(Date.UTC(2026, 6, 17, 15, 30) / 1000),
    mergedImageId: null,
    allRaw: false,
    members: [panoMember(rows[3], 0), panoMember(rows[4], 1, "jpeg")],
  },
];

// ── Query / filter / sort ────────────────────────────────────────────────────

function getParams(p: Record<string, unknown>): QueryParams {
  return (p.params as QueryParams) ?? {};
}

/** UTC "YYYY" / "YYYY-MM-DD" from epoch seconds (matches the backend's strftime('unixepoch')). */
const utcYear = (e: number | null): string =>
  e == null ? "Unknown" : new Date(e * 1000).toISOString().slice(0, 4);
const utcDay = (e: number | null): string =>
  e == null ? "Unknown" : new Date(e * 1000).toISOString().slice(0, 10);
const dayDesc = (a: string, b: string): number =>
  a === "Unknown" ? 1 : b === "Unknown" ? -1 : a < b ? 1 : a > b ? -1 : 0;

function filterRows(q: QueryParams): ImageRow[] {
  let r = rows;
  if (q.minStars != null) r = r.filter((x) => x.stars >= q.minStars!);
  if (q.flag != null) r = r.filter((x) => x.flag === q.flag);
  // Withheld rows are joined away backend-side, so a fixture with no `suggested` simply never
  // matches — the mock needs no separate withheld concept.
  if (q.suggested != null) r = r.filter((x) => x.suggested === q.suggested);
  if (q.colorLabel != null) {
    r = r.filter((x) =>
      q.colorLabel === LABEL_NONE
        ? x.colorLabel == null
        : x.colorLabel === q.colorLabel,
    );
  }
  if (q.captureYear != null)
    r = r.filter((x) => utcYear(x.captureDate) === q.captureYear);
  if (q.captureDate != null)
    r = r.filter((x) => utcDay(x.captureDate) === q.captureDate);
  if (q.search) {
    const s = q.search.toLowerCase();
    r = r.filter((x) => x.filename.toLowerCase().includes(s));
  }
  return r;
}

/** Rows the "delete rejected" commands would target: the caller's filter with `flag` forced to
 *  `reject` (paging dropped), matching how the Rust side derives the set. */
function rejectedRows(p: Record<string, unknown>): ImageRow[] {
  return filterRows({ ...getParams(p), flag: "reject" });
}

function sortRows(r: ImageRow[], sort: QueryParams["sort"]): ImageRow[] {
  const by = [...r];
  switch (sort) {
    case "filename":
      return by.sort((a, b) => a.filename.localeCompare(b.filename));
    case "filename_desc":
      return by.sort((a, b) => b.filename.localeCompare(a.filename));
    case "rating_desc":
      return by.sort((a, b) => b.stars - a.stars);
    case "rating_asc":
      return by.sort((a, b) => a.stars - b.stars);
    case "capture_asc":
      return by.sort((a, b) => (a.captureDate ?? 0) - (b.captureDate ?? 0));
    default:
      return by.sort((a, b) => (b.captureDate ?? 0) - (a.captureDate ?? 0));
  }
}

function queryRows(q: QueryParams): ImageRow[] {
  const filtered = sortRows(filterRows(q), q.sort);
  const limit = q.limit ?? filtered.length;
  // Keyset/seek pagination: start just after the cursor row (matches the Rust backend); else OFFSET.
  if (q.seek && q.cursorId != null) {
    const at = filtered.findIndex((r) => r.id === q.cursorId);
    const start = at >= 0 ? at + 1 : filtered.length;
    return filtered.slice(start, start + limit);
  }
  const offset = q.seek ? 0 : (q.offset ?? 0);
  return filtered.slice(offset, offset + limit);
}

// ── Cull mutations (persist across refresh so star/flag filters are demonstrable) ──

const num = (v: unknown): number =>
  typeof v === "number" ? v : Number(v) || 0;
const ids = (v: unknown): number[] => (Array.isArray(v) ? v.map(num) : []);
const flagOf = (v: unknown): ImageRow["flag"] =>
  v === "pick" || v === "reject" ? v : "none";
const rowById = (id: number) => rows.find((r) => r.id === id);

// ── Generated imagery ────────────────────────────────────────────────────────

function hashHue(hash: string): number {
  // Spread hues evenly across fixtures (hashes differ only in trailing digits).
  const n = parseInt(hash.replace(/\D/g, ""), 10) || hash.length;
  return (n * 47) % 360;
}

/** A deterministic SVG placeholder for a `thumb://localhost/<hash>?size=N` URL. */
function thumbPlaceholder(url: string): string {
  const hash = /thumb:\/\/[^/]+\/([^?]+)/.exec(url)?.[1] ?? "thumb";
  const size = Number(/[?&]size=(\d+)/.exec(url)?.[1] ?? 512);
  const w = size;
  const h = Math.round(size * (2 / 3));
  const hue = hashHue(hash);
  const label = hash.replace(/^mockhash/, "IMG ");
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}">\
<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1">\
<stop offset="0" stop-color="hsl(${hue} 55% 52%)"/>\
<stop offset="1" stop-color="hsl(${(hue + 40) % 360} 50% 30%)"/>\
</linearGradient></defs>\
<rect width="100%" height="100%" fill="url(#g)"/>\
<text x="50%" y="50%" fill="rgba(255,255,255,0.92)" font-family="monospace" \
font-size="${Math.round(size * 0.09)}" text-anchor="middle" dominant-baseline="middle">${label}</text>\
</svg>`;
  // Escape parens too: thumbnails are used in unquoted CSS `url(...)`, where the `)` inside the
  // SVG's `hsl(...)` colors (which encodeURIComponent leaves intact) would close the url early.
  const enc = encodeURIComponent(svg)
    .replace(/\(/g, "%28")
    .replace(/\)/g, "%29");
  return `data:image/svg+xml,${enc}`;
}

function dataUrlToArrayBuffer(dataUrl: string): ArrayBuffer {
  const b64 = dataUrl.slice(dataUrl.indexOf(",") + 1);
  const bin = atob(b64);
  const u = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) u[i] = bin.charCodeAt(i);
  return u.buffer;
}

/** A canvas-rendered JPEG whose look responds to exposure/temp/tint, returned as bytes. */
function makeDevelopJpeg(
  params: Record<string, unknown> | undefined,
): ArrayBuffer {
  const w = 1200;
  const h = 800;
  const c = document.createElement("canvas");
  c.width = w;
  c.height = h;
  const ctx = c.getContext("2d");
  if (!ctx) return new ArrayBuffer(0);
  const exposure = num(params?.exposure);
  const temp = num(params?.temp);
  const tint = num(params?.tint);
  const light = Math.max(4, Math.min(96, 52 + exposure * 12));
  const warm = Math.max(-1, Math.min(1, temp / 100));
  const g = ctx.createLinearGradient(0, 0, w, h);
  g.addColorStop(0, `hsl(${210 - warm * 60} 45% ${light}%)`);
  g.addColorStop(
    1,
    `hsl(${Math.max(0, 30 + tint)} 50% ${Math.max(6, light - 26)}%)`,
  );
  ctx.fillStyle = g;
  ctx.fillRect(0, 0, w, h);
  ctx.fillStyle = "rgba(255,255,255,0.16)";
  ctx.beginPath();
  ctx.arc(w * 0.5, h * 0.46, 190, 0, Math.PI * 2);
  ctx.fill();
  ctx.fillStyle = "rgba(0,0,0,0.55)";
  ctx.font = "30px sans-serif";
  ctx.fillText("MOCK DEVELOP RENDER", 40, 56);
  ctx.fillText(
    `exposure ${exposure.toFixed(2)}   temp ${temp.toFixed(0)}   tint ${tint.toFixed(0)}`,
    40,
    h - 36,
  );
  return dataUrlToArrayBuffer(c.toDataURL("image/jpeg", 0.82));
}

/**
 * Raw-RGBA response for `develop_render` (new viewport model).
 * Layout: [outW u32 LE][outH u32 LE][flags u8][rgba8 outW*outH*4]
 * The gradient shifts with view.ox/oy so panning is visually confirmed.
 */
function makeDevelopRgba(p: Record<string, unknown>): ArrayBuffer {
  const view = (p.view ?? {}) as {
    ox?: number;
    oy?: number;
    sx?: number;
    sy?: number;
  };
  const ox = num(view.ox ?? 0);
  const oy = num(view.oy ?? 0);
  const outW = Math.max(1, Math.min(4096, num(p.outW ?? 1200)));
  const outH = Math.max(1, Math.min(4096, num(p.outH ?? 800)));
  const params = (p.params ?? {}) as Record<string, unknown>;
  const exposure = num(params.exposure);
  const temp = num(params.temp);

  // 9-byte header
  const buf = new ArrayBuffer(9 + outW * outH * 4);
  const header = new DataView(buf, 0, 8);
  header.setUint32(0, outW, true);
  header.setUint32(4, outH, true);
  new Uint8Array(buf, 8, 1)[0] = 0;

  const pixels = new Uint8Array(buf, 9);
  const light = Math.max(20, Math.min(235, 128 + Math.round(exposure * 30)));
  const warmShift = Math.round(temp * 0.4);

  for (let y = 0; y < outH; y++) {
    for (let x = 0; x < outW; x++) {
      const i = (y * outW + x) * 4;
      // Gradient that shifts visibly with pan (ox/oy) so panning is testable
      const fx = (x / outW + ox) % 1;
      const fy = (y / outH + oy) % 1;
      pixels[i + 0] = Math.round(light + warmShift + fx * 60) & 0xff; // R
      pixels[i + 1] = Math.round(light + fy * 40) & 0xff; // G
      pixels[i + 2] = Math.round(light - warmShift + (1 - fx) * 40) & 0xff; // B
      pixels[i + 3] = 255; // A
    }
  }
  return buf;
}

function makeHistogram(): { r: number[]; g: number[]; b: number[] } {
  const bell = (center: number): number[] =>
    Array.from({ length: 256 }, (_, i) =>
      Math.round(1000 * Math.exp(-((i - center) ** 2) / (2 * 42 * 42))),
    );
  return { r: bell(118), g: bell(128), b: bell(138) };
}

// ── Command handlers ─────────────────────────────────────────────────────────

const STATS = {
  scanned: FIXTURE_COUNT,
  added: FIXTURE_COUNT,
  skipped: 0,
  failed: 0,
};

/** Per-image committed edit revision, as the real `edits.revision` column would report. */
let nextExportBatch = 0;
const exportBatches = new Set<number>();
const mockEditRevisions = new Map<number, number>();

const HANDLERS: Record<string, (p: Record<string, unknown>) => unknown> = {
  // Library
  library_query: (p) => queryRows(getParams(p)),
  library_count: (p) => filterRows(getParams(p)).length,
  library_folders: () => [
    { id: 1, path: `${LIB_ROOT}/2026`, count: FIXTURE_COUNT },
  ],
  image_meta: (p) => rowById(num(p.id)) ?? null,
  library_date_tree: () => {
    const tree = new Map<string, Map<string, number>>();
    for (const x of rows) {
      const y = utcYear(x.captureDate);
      const d = utcDay(x.captureDate);
      const dm = tree.get(y) ?? tree.set(y, new Map()).get(y)!;
      dm.set(d, (dm.get(d) ?? 0) + 1);
    }
    return [...tree.entries()]
      .sort(([a], [b]) => dayDesc(a, b))
      .map(([year, dm]) => {
        const dates = [...dm.entries()]
          .sort(([a], [b]) => dayDesc(a, b))
          .map(([date, count]) => ({ date, count }));
        return {
          year,
          count: dates.reduce((s, d) => s + d.count, 0),
          dates,
        };
      });
  },
  gpu_status: () => ({
    name: "Mock GPU",
    vendor: 0,
    device: 0,
    deviceType: "Other",
    backend: "Mock",
    driver: "mock",
    driverInfo: "browser mock",
    devicePciBusId: "",
    subgroupMinSize: 0,
    subgroupMaxSize: 0,
    transientSavesMemory: false,
    maxTextureDim: 16384,
  }),
  library_index_root: () => STATS,
  database_reset: () => STATS,
  app_default_library: () => LIB_ROOT,
  app_library_root: () => LIB_ROOT,
  set_library_root: () => undefined,

  // Import / dedup
  import_list: () => {
    const day = (y: number, m: number, d: number) =>
      Math.floor(Date.UTC(y, m - 1, d, 12) / 1000);
    const mk = (
      i: number,
      mtime: number,
      ext: "CR3" | "JPG" = "CR3",
      pairRole: "primary" | "secondary" | null = null,
    ) => {
      const stem = `IMG_${String(9000 + i).padStart(4, "0")}`;
      return {
        path: `/Volumes/SD_CARD/DCIM/${stem}.${ext}`,
        filename: `${stem}.${ext}`,
        sizeBytes: (ext === "CR3" ? 28_000_000 : 6_000_000) + i * 1000,
        mtime,
        // Fast list is metadata-only → always pending; import_dedup resolves the real status.
        status: "pending",
        kind: ext === "CR3" ? "raw" : "jpeg",
        pairKey: pairRole
          ? `/Volumes/SD_CARD/DCIM/${stem.toLowerCase()}`
          : null,
        pairRole,
      };
    };
    return [
      mk(1, day(2026, 6, 22)),
      mk(2, day(2026, 6, 22)),
      mk(3, day(2026, 6, 22)),
      mk(4, day(2026, 6, 21)),
      mk(5, day(2026, 6, 21)),
      // A camera RAW+JPEG shot, so the pairing prompt is exercisable in the mock frontend.
      mk(6, day(2026, 6, 21), "CR3", "primary"),
      mk(6, day(2026, 6, 21), "JPG", "secondary"),
    ];
  },
  // Hash-dedup verdicts: flag #3 as already in library, #5 as a batch duplicate.
  import_dedup: (p) => {
    const paths = Array.isArray(p.paths) ? (p.paths as string[]) : [];
    return paths.map((path) => ({
      path,
      status: path.includes("9003")
        ? "duplicateLibrary"
        : path.includes("9005")
          ? "duplicateBatch"
          : "new",
    }));
  },
  import_thumb: () => makeDevelopJpeg(undefined),
  import_commit: (p) => ({
    sessionId: 1,
    total: Array.isArray(p.selected) ? p.selected.length : 0,
    added: Array.isArray(p.selected) ? p.selected.length : 0,
    skipped: 0,
    failed: 0,
    sourceRetained: 0,
    paired: String(p.pairing) === "pair" ? 1 : 0,
    unsupported: 0,
  }),
  // Nothing undecodable in the mock library; keeps the sidebar badge + modal drivable and quiet.
  decode_failures_counts: () => ({ unsupported: 0, corrupt: 0, other: 0 }),
  decode_failures_list: () => [],
  decode_failures_forget: () => 0,
  image_pair: (p) =>
    Number(p.imageId) % 7 === 1
      ? {
          role: "primary",
          primaryId: Number(p.imageId),
          secondaries: [
            {
              ...rows[0],
              id: 10_000 + Number(p.imageId),
              filename: rows[0].filename.replace(".CR3", ".JPG"),
              path: rows[0].path.replace(".CR3", ".JPG"),
              format: "jpeg",
              pairedCount: 0,
              pairedTo: Number(p.imageId),
            },
          ],
        }
      : null,
  locate_original: () => undefined,
  image_pair_unlink: () => undefined,
  dedup_scan: (p) =>
    String(p.category) === "byte" ? [DUP_GROUPS[0]] : DUP_GROUPS.slice(1, 3),
  dedup_scan_perceptual: () => [DUP_GROUPS[3]],
  dedup_resolve: (p) => ids(p.trashIds).length,
  dedup_resolve_bulk: () => 1,

  // Panorama detection
  pano_detect_status: () => ({
    running: false,
    suggested: PANO_GROUPS.filter((g) => g.status === "suggested").length,
  }),
  pano_detect_run: () =>
    PANO_GROUPS.filter((g) => g.status === "suggested").length,
  pano_detect_cancel: () => undefined,
  pano_detect_groups: (p) => {
    const includeDismissed = Boolean(p.includeDismissed);
    return PANO_GROUPS.filter(
      (g) => includeDismissed || g.status !== "dismissed",
    );
  },
  pano_detect_dismiss: (p) => {
    const g = PANO_GROUPS.find((g) => g.id === num(p.groupId));
    if (g) g.status = p.dismissed ? "dismissed" : "suggested";
  },
  pano_detect_mark_merged: (p) => {
    const g = PANO_GROUPS.find((g) => g.id === num(p.groupId));
    if (g) {
      g.status = "merged";
      g.mergedImageId = num(p.mergedImageId);
    }
  },

  // Thumb cache settings
  thumb_cache_cap: () => 8 * 1024 * 1024 * 1024,
  thumb_cache_size: () => 128 * 1024 * 1024,
  set_thumb_cache_cap: () => 0,
  preview_edge: () => 3840,
  set_preview_edge: () => undefined,
  frontend_log: () => undefined,
  logs_status: () => ({
    directory: "/tmp/darkroom-logs",
    sizeBytes: 128 * 1024,
    fileCount: 1,
    level: "debug",
  }),
  set_logs_directory: (_args?: unknown) => ({
    directory: "/tmp/darkroom-logs",
    sizeBytes: 128 * 1024,
    fileCount: 1,
    level: "debug",
  }),
  set_log_level: (args?: { level?: string }) => ({
    directory: "/tmp/darkroom-logs",
    sizeBytes: 128 * 1024,
    fileCount: 1,
    level: args?.level ?? "debug",
  }),
  logs_export_zip: () => 4096,
  logs_delete_all: () => ({
    directory: "/tmp/darkroom-logs",
    sizeBytes: 0,
    fileCount: 0,
    level: "debug",
  }),

  // Catalog backups
  catalog_backup_status: () => ({ ...mockBackupStatus }),
  catalog_backup_now: () => {
    mockBackupStatus = {
      lastMs: Date.now(),
      count: Math.min(7, mockBackupStatus.count + 1),
      dir: mockBackupStatus.dir,
    };
    return { ...mockBackupStatus };
  },

  // Cull (persisted to fixtures)
  cull_set_rating: (p) => {
    const r = rowById(num(p.imageId));
    if (r) r.stars = num(p.stars);
  },
  cull_set_flag: (p) => {
    const r = rowById(num(p.imageId));
    if (r) r.flag = flagOf(p.flag);
  },
  cull_set_label: (p) => {
    const r = rowById(num(p.imageId));
    if (r) r.colorLabel = p.label == null ? null : String(p.label);
  },
  cull_set_rating_many: (p) =>
    ids(p.imageIds).forEach((id) => {
      const r = rowById(id);
      if (r) r.stars = num(p.stars);
    }),
  cull_set_flag_many: (p) =>
    ids(p.imageIds).forEach((id) => {
      const r = rowById(id);
      if (r) r.flag = flagOf(p.flag);
    }),
  cull_set_label_many: (p) =>
    ids(p.imageIds).forEach((id) => {
      const r = rowById(id);
      if (r) r.colorLabel = p.label == null ? null : String(p.label);
    }),
  // Mirrors the backend contract: the reject flag is forced on, so the caller's `flag` (whatever it
  // is) can never widen the set beyond rejects. The fixture has no pairs, so companions are always 0.
  cull_rejected_summary: (p) => {
    const hit = rejectedRows(p);
    return {
      images: hit.length,
      companions: 0,
      bytes: hit.length * 24_000_000,
    };
  },
  cull_delete_rejected: (p) => {
    const hit = rejectedRows(p);
    for (const r of hit) {
      const i = rows.indexOf(r);
      if (i !== -1) rows.splice(i, 1);
    }
    return { trashed: hit.length, failed: 0, companions: 0 };
  },

  // Keywords
  keywords_list: () => [
    { id: 1, name: "landscape", count: 12 },
    { id: 2, name: "portrait", count: 7 },
    { id: 3, name: "wildlife", count: 4 },
  ],
  keywords_for_image: () => [],
  keyword_add_to_image: (p) => ({
    id: 99,
    name: String(p.name ?? "tag"),
    count: 1,
  }),
  keyword_add_to_images: (p) => ({
    id: 99,
    name: String(p.name ?? "tag"),
    count: 1,
  }),
  keyword_remove_from_image: () => undefined,
  keyword_delete: () => undefined,

  // Collections
  collections_list: () => [
    { id: 1, name: "Best of 2026", isSmart: false, query: null, count: 9 },
    {
      id: 2,
      name: "5 stars",
      isSmart: true,
      query: '{"minStars":5}',
      count: 8,
    },
  ],
  collections_for_image: () => [],
  collection_create: () => 3,
  collection_rename: () => undefined,
  collection_delete: () => undefined,
  collection_add_images: (p) => ids(p.imageIds).length,
  collection_remove_images: (p) => ids(p.imageIds).length,

  // Develop
  develop_get_edit: ({ forExport }) => {
    if (forExport && window.__darkroomEditUnreadable) throw new Error("Unreadable edit");
    return structuredClone(DEFAULT_PARAMS);
  },
  // Returns the committed revision, incrementing per image like the real catalog.
  develop_set_edit: (p) => {
    if (window.__darkroomRefuseEdits) throw new Error("Catalog write refused");
    const id = Number(p.imageId);
    const next = (mockEditRevisions.get(id) ?? 0) + 1;
    mockEditRevisions.set(id, next);
    return next;
  },
  // New viewport model: returns [outW u32 LE][outH u32 LE][flags u8][rgba8 outW*outH*4]
  develop_render: (p) => makeDevelopRgba(p),
  develop_preview_jpeg: () => makeDevelopJpeg(undefined),
  develop_get_histogram: () => makeHistogram(),
  develop_histogram: () => undefined,
  develop_prefetch: () => undefined,
  develop_edit_status: () => window.__darkroomEditUnreadable === true,
  develop_regen_thumb: () => Date.now(),
  thumb_prioritize: () => undefined,
  develop_session: () => undefined,
  begin_export_batch: () => {
    exportBatches.add(++nextExportBatch);
    return nextExportBatch;
  },
  end_export_batch: ({ batchId }) => {
    exportBatches.delete(Number(batchId));
  },
  export_image: async ({ dest, batchId }) => {
    await window.__darkroomBeforeExport?.(String(dest));
    if (batchId != null && !exportBatches.has(Number(batchId))) {
      throw new Error("Export cancelled");
    }
    if (dest === window.__darkroomExistingExport) {
      throw new Error(`Cannot export to ${dest}. File already exists.`);
    }
  },

  // Presets + edit history (new)
  presets_list: () => [
    {
      id: 1,
      name: "Punchy",
      groupName: "Built-in",
      builtin: true,
      isFavorite: false,
      fieldKeys: ["contrast", "saturation", "blacks", "whites", "sharpen"],
      sortOrder: 0,
    },
    {
      id: 2,
      name: "Soft Matte",
      groupName: "Built-in",
      builtin: true,
      isFavorite: false,
      fieldKeys: ["contrast", "blacks", "whites", "highlights", "saturation"],
      sortOrder: 0,
    },
    {
      id: 3,
      name: "B&W Contrast",
      groupName: "Built-in",
      builtin: true,
      isFavorite: true,
      fieldKeys: ["saturation", "contrast", "sharpen", "blacks"],
      sortOrder: 0,
    },
    {
      id: 4,
      name: "Warm Golden",
      groupName: "Built-in",
      builtin: true,
      isFavorite: false,
      fieldKeys: ["temp", "tint", "saturation", "highlights"],
      sortOrder: 0,
    },
    {
      id: 10,
      name: "My Sunset Look",
      groupName: "My Presets",
      builtin: false,
      isFavorite: false,
      fieldKeys: ["exposure", "temp", "contrast"],
      sortOrder: 0,
    },
  ],
  presets_get: (p) => ({
    id: num(p.presetId),
    name: "Preset",
    groupName: "My Presets",
    builtin: false,
    isFavorite: false,
    fieldKeys: ["exposure"],
    sortOrder: 0,
    params: '{"exposure":0.5}',
    processVersion: 4,
  }),
  presets_save: () => 11,
  presets_update: () => undefined,
  presets_delete: () => undefined,
  presets_duplicate: () => 12,
  presets_apply: () => {
    const p = structuredClone(DEFAULT_PARAMS);
    p.contrast = 24;
    p.saturation = 12;
    return p;
  },
  presets_export: () => undefined,
  presets_import_file: () => ({
    presetId: 100,
    report: {
      sourceFormat: "lightroom-xmp",
      sourceProcessVersion: "11.0",
      mapped: [
        { key: "exposure", note: "" },
        { key: "toneCurve", note: "" },
      ],
      approximated: [
        { key: "contrast", note: "magnitude only — retune expected" },
      ],
      dropped: [
        { key: "Temperature", note: "absolute WB Kelvin has no anchor" },
        { key: "ColorGradeMidtoneHue", note: "incompatible grading channels" },
      ],
    },
  }),
  develop_apply_settings: () => structuredClone(DEFAULT_PARAMS),
  snapshots_list: () => [],
  snapshot_create: () => 1,
  snapshot_restore: () => structuredClone(DEFAULT_PARAMS),
  snapshot_rename: () => undefined,
  snapshot_delete: () => undefined,

  // AI analysis
  analysis_status: () => ({
    total: FIXTURE_COUNT,
    analyzed: 0,
    pending: FIXTURE_COUNT,
    modelsReady: false,
    running: false,
  }),
  analysis_models_ensure: () => undefined,
  analysis_run: () => ({ analyzed: 0, failed: 0 }),
  analysis_cancel: () => undefined,
  // Scoped counts: reuse the grid filter so the modal's numbers move with the nav selection.
  // Nothing is analyzed in the mock, so every in-scope image counts as pending. `faces` reports
  // models-not-ready so the disabled-row + Install… path is exercisable without real models.
  scan_scope_counts: (p) => {
    const n = filterRows((p.scope as QueryParams) ?? {}).length;
    const stage = (id: string, ready = true, libraryWide = false) => ({
      stage: id,
      pending: ready ? n : null,
      modelsReady: ready,
      libraryWide,
    });
    return {
      total: n,
      stages: [
        stage("objects"),
        stage("animals"),
        stage("faces", false),
        stage("captions"),
        stage("embeddings"),
        stage("panoramas", true, true),
      ],
    };
  },
  scan_run: () => ({
    cancelled: false,
    analyzed: 0,
    failed: 0,
    panoramasFound: 0,
  }),
  scan_cancel: () => undefined,
  scan_running: () => false,
  scan_prefs_get: () => ["objects", "animals", "captions", "embeddings"],
  scan_prefs_set: () => undefined,
  image_scan_state: () => ({
    lastScanAt: null,
    stages: [
      {
        id: "object_detection",
        status: "pending",
        attemptedAt: null,
        modelVersion: null,
        error: null,
      },
      {
        id: "animal_detection",
        status: "pending",
        attemptedAt: null,
        modelVersion: null,
        error: null,
      },
      {
        id: "face_detection",
        status: "pending",
        attemptedAt: null,
        modelVersion: null,
        error: null,
      },
      {
        id: "caption",
        status: "pending",
        attemptedAt: null,
        modelVersion: null,
        error: null,
      },
      {
        id: "clip_embedding",
        status: "pending",
        attemptedAt: null,
        modelVersion: null,
        error: null,
      },
      {
        id: "panorama",
        status: "pending",
        attemptedAt: null,
        modelVersion: null,
        error: null,
      },
    ],
  }),
  features_backfill: () => 0,

  // Pick/reject suggestions. A plausible mid-life model: trained a while ago, a few labels since,
  // and a handful of images in the withheld (badge-hidden) slice.
  suggest_status: () => ({
    modelId: 3,
    trainedAt: Date.now() - 36 * 60 * 60 * 1000,
    embeddingModelTag: "mobileclip-s1-v1",
    cvAuc: 0.871,
    cvAuprc: 0.783,
    top1Agreement: 0.72,
    trainedPos: 41,
    trainedNeg: 63,
    labels: {
      picks: 44,
      rejects: 66,
      unprompted: 78,
      overrides: 9,
      agreeLo: 12,
      agreeHi: 8,
      batch: 3,
    },
    embedded: FIXTURE_COUNT,
    scored: FIXTURE_COUNT,
    withheld: 4,
    labelsDelta: 6,
    trainable: true,
    running: false,
  }),
  suggest_train: () => undefined,
  analysis_facets: () => [],
  image_detections: () => [],
  image_caption: () => null,
  image_user_labels: () => ({ containsPerson: null, containsAnimal: null }),
  set_image_user_label: () => undefined,
  set_image_user_label_many: () => undefined,
  analysis_detector_size: () => 640,
  set_analysis_detector_size: () => undefined,

  // Faces / People
  faces_status: () => ({
    total: FIXTURE_COUNT,
    processed: FIXTURE_COUNT,
    pending: 0,
    modelsReady: true,
    running: false,
    faces: 7,
    people: 3,
    ungrouped: 2,
  }),
  faces_models_ensure: () => undefined,
  faces_run: () => ({
    images: FIXTURE_COUNT,
    faces: 7,
    cluster: { assigned: 6, newPeople: 2, deferred: 1 },
  }),
  faces_cancel: () => undefined,
  people_list: () => [
    {
      id: 1,
      name: "Ada Lovelace",
      hidden: false,
      faceCount: 4,
      coverFaceId: 11,
      coverImageHash: "mockhash3",
      coverBbox: [0.36, 0.18, 0.64, 0.52],
    },
    {
      id: 2,
      name: "Alan Turing",
      hidden: false,
      faceCount: 3,
      coverFaceId: 21,
      coverImageHash: "mockhash7",
      coverBbox: [0.4, 0.22, 0.66, 0.56],
    },
    {
      id: 3,
      name: null,
      hidden: false,
      faceCount: 2,
      coverFaceId: 31,
      coverImageHash: "mockhash12",
      coverBbox: [0.3, 0.2, 0.58, 0.5],
    },
  ],
  person_faces: (p) => {
    const pid = num(p.personId);
    const hash =
      pid === 1 ? "mockhash3" : pid === 2 ? "mockhash7" : "mockhash12";
    return [
      {
        id: pid * 10 + 1,
        imageId: 3,
        imageHash: hash,
        bbox: [0.36, 0.18, 0.64, 0.52],
        status: "confirmed",
        detScore: 0.93,
        quality: 1.2e7,
      },
      {
        id: pid * 10 + 2,
        imageId: 8,
        imageHash: "mockhash8",
        bbox: [0.42, 0.24, 0.68, 0.58],
        status: "unconfirmed",
        detScore: 0.81,
        quality: 9e6,
      },
      {
        id: pid * 10 + 3,
        imageId: 15,
        imageHash: "mockhash15",
        bbox: [0.3, 0.2, 0.55, 0.5],
        status: "unconfirmed",
        detScore: 0.77,
        quality: 7e6,
      },
    ];
  },
  image_faces: () => [
    {
      id: 1,
      personId: 1,
      personName: "Ada Lovelace",
      bbox: [0.36, 0.18, 0.64, 0.52],
      status: "confirmed",
    },
    {
      id: 2,
      personId: null,
      personName: null,
      bbox: [0.7, 0.3, 0.86, 0.6],
      status: "unconfirmed",
    },
  ],
  person_set_name: () => undefined,
  person_set_hidden: () => undefined,
  person_set_cover: () => undefined,
  person_merge: () => undefined,
  face_confirm: () => undefined,
  face_reject: () => undefined,
  face_assign: () => undefined,
  faces_delete_all: () => undefined,
  // Settings bridge (legacy → native): resolve as accepted; every invocation lands in
  // __darkroomIpcLog, which is what the migration spec asserts against.
  settings_bridge_write: () => undefined,
  settings_bridge_export: () => undefined,
  // Quit-grade save barrier before an updater relaunch: no pending edits in the mock.
  prepare_restart: () => true,
};

// Cap the dev invocation log — a slider drag issues ~50 render calls a second, each carrying a
// full DevelopParams, so an unbounded log would grow through a long manual mock session.
const IPC_LOG_MAX = 5000;

function handle(cmd: string, payload?: InvokeArgs): unknown {
  const log = window.__darkroomIpcLog;
  if (log) {
    log.push({ cmd, payload, t: Date.now() });
    if (log.length > IPC_LOG_MAX) log.splice(0, log.length - IPC_LOG_MAX);
  }
  const h = HANDLERS[cmd];
  if (h) return h((payload ?? {}) as Record<string, unknown>);
  // Folder picker: return a fake source so the staged-import flow is drivable in the mock browser.
  if (cmd === "plugin:dialog|open") return "/Volumes/SD_CARD/DCIM";
  // Save picker: same, for the "Export settings…" / preset-export flows.
  if (cmd === "plugin:dialog|save") return "/tmp/darkroom-settings.json";
  // Updater flow: report a pending update so the banner (available → download → ready → restart)
  // is drivable in the mock browser. download_and_install / restart resolve as no-ops.
  if (cmd === "plugin:app|version") return "0.4.0";
  if (cmd === "plugin:updater|check")
    return {
      rid: 1,
      available: true,
      currentVersion: "0.4.0",
      version: "0.4.1",
      date: "2026-07-07 12:00:00.000 +00:00:00",
      body: "Mock update for UI testing.",
      rawJson: {},
    };
  if (cmd === "plugin:updater|download_and_install") return undefined;
  if (cmd === "plugin:process|restart") return undefined;
  if (cmd.startsWith("plugin:")) return undefined; // window/opener/events: no-op
  console.warn(`[tauriMock] unhandled command: ${cmd}`);
  return null;
}

// ── Entry point ──────────────────────────────────────────────────────────────

declare global {
  interface Window {
    /** Dev hook read by `thumbUrl()` in ipc.ts to substitute placeholders for `thumb://` URLs. */
    __darkroomThumbMock?: (url: string) => string;
    /** Dev-only invocation log; Tier-1 tests read it to assert which IPC commands the frontend issued. */
    __darkroomIpcLog?: { cmd: string; payload?: unknown; t: number }[];
    /** Dev-only: fire a backend event (e.g. the quit barrier's `app:flush-edits`) at the frontend. */
    __darkroomEmit?: (event: string, payload?: unknown) => void;
    /** Dev-only: make `develop_edit_status` report an unreadable stored edit. */
    __darkroomEditUnreadable?: boolean;
    __darkroomRefuseEdits?: boolean;
    /** Test one collision without touching a real destination. */
    __darkroomExistingExport?: string;
    __darkroomBeforeExport?: (dest: string) => Promise<void>;
  }
}

export function installTauriMock(): void {
  if ("__TAURI_INTERNALS__" in window) return; // real Tauri runtime — do nothing
  mockWindows("main");
  mockConvertFileSrc("macos");
  // Grid thumbnails and the loupe build `thumb://` URLs, which have no protocol handler in a
  // plain browser; thumbUrl() reads this hook in dev to serve generated placeholders instead.
  window.__darkroomThumbMock = thumbPlaceholder;
  window.__darkroomIpcLog = [];
  window.__darkroomEmit = (event, payload) => void emit(event, payload);
  mockIPC((cmd, payload) => handle(cmd, payload), { shouldMockEvents: true });
  console.info(
    `[tauriMock] active — mock Tauri backend installed (${FIXTURE_COUNT} fixture images). Browser test mode.`,
  );
}

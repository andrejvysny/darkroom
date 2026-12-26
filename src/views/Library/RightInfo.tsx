import { Fragment, useState, useEffect } from "react";
import { open, save } from "@tauri-apps/plugin-dialog";
import {
  thumbUrl,
  imageDetections,
  imageCaption,
  imagePresence,
  imageUserLabels,
  setImageUserLabel,
  imageHistogram,
  imageFaces,
  imageScanState,
  SCAN_STAGES,
  type ImageScanState,
  imageSources,
  imagePair,
  imagePairUnlink,
  locateOriginal,
  hdrExportDng,
  DETECTION_CATEGORIES,
  type HistData,
  type ImageRow,
  type KeywordRow,
  type CollectionRow,
  type Detection,
  type ImageCaption,
  type Presence,
  type UserLabels,
  type ImageFace,
  type MergeSources,
  type PairInfo,
} from "../../lib/ipc";
import { useAppStore } from "../../store/app";

const LABEL_COLORS: { key: string; bg: string }[] = [
  { key: "red", bg: "var(--color-lab-red)" },
  { key: "yellow", bg: "var(--color-lab-yellow)" },
  { key: "green", bg: "var(--color-lab-green)" },
  { key: "blue", bg: "var(--color-lab-blue)" },
  { key: "purple", bg: "var(--color-lab-purple)" },
];

// Real per-channel histogram drawn from `HistData` (256 bins/channel). Log-scaled so shadow detail
// is visible; `null` while loading renders an empty axis (never synthetic data).
function HistogramSvg({ data }: { data: HistData | null }) {
  const W = 256;
  const H = 64;
  if (!data) {
    return (
      <svg
        width="100%"
        height="100%"
        viewBox={`0 0 ${W} ${H}`}
        preserveAspectRatio="none"
      />
    );
  }
  const maxv = Math.max(1, ...data.r, ...data.g, ...data.b);
  const norm = Math.log1p(maxv);
  const path = (bins: number[]): string => {
    let d = `M0 ${H} `;
    const n = bins.length;
    for (let i = 0; i < n; i++) {
      const x = (i / (n - 1)) * W;
      const y = H - (Math.log1p(bins[i]) / norm) * H;
      d += `L${x.toFixed(1)} ${y.toFixed(1)} `;
    }
    return d + `L${W} ${H} Z`;
  };
  const channels: [string, number[]][] = [
    ["#c56d6d", data.r],
    ["#6db074", data.g],
    ["#5b93cf", data.b],
  ];
  return (
    <svg
      width="100%"
      height="100%"
      viewBox={`0 0 ${W} ${H}`}
      preserveAspectRatio="none"
    >
      {channels.map(([color, bins]) => (
        <path
          key={color}
          d={path(bins)}
          fill={color}
          opacity={0.5}
          style={{ mixBlendMode: "screen" }}
        />
      ))}
    </svg>
  );
}

function formatDate(epoch: number): string {
  const d = new Date(epoch * 1000);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, "0");
  const day = String(d.getDate()).padStart(2, "0");
  return `${y}-${m}-${day}`;
}

export interface RightInfoHandlers {
  onSetRating: (stars: number) => void;
  onSetFlag: (flag: "none" | "pick" | "reject") => void;
  onSetLabel: (label: string | null) => void;
  onAddKeyword: (name: string) => void;
  onRemoveKeyword: (keywordId: number) => void;
  onAddToCollection: (collectionId: number) => void;
  onRemoveFromCollection: (collectionId: number) => void;
  /** Called after a Contains-person/animal label toggle, so the parent can refresh facet counts. */
  onPresenceChanged?: () => void;
}

interface RightInfoProps {
  selectedImage: ImageRow | null;
  /** Keywords applied to the selected image. */
  keywords: KeywordRow[];
  /** All known keywords (for add-field autocomplete). */
  keywordSuggestions: KeywordRow[];
  /** Static collections containing the selected image. */
  imageCollections: CollectionRow[];
  /** All collections (static + smart) — used to populate the add-to dropdown. */
  allCollections: CollectionRow[];
  handlers: RightInfoHandlers;
  /** Bumped after analysis:done so the AI section re-fetches for the same image. */
  analysisVersion: number;
}

export default function RightInfo({
  selectedImage,
  keywords,
  keywordSuggestions,
  imageCollections,
  allCollections,
  handlers,
  analysisVersion,
}: RightInfoProps) {
  const meta = selectedImage;
  const thumbVersions = useAppStore((s) => s.thumbVersions);
  const setToast = useAppStore((s) => s.setToast);
  const [kwInput, setKwInput] = useState("");
  const [aiCaption, setAiCaption] = useState<ImageCaption | null>(null);
  const [aiDetections, setAiDetections] = useState<Detection[]>([]);
  const [aiPresence, setAiPresence] = useState<Presence | null>(null);
  const [aiFaces, setAiFaces] = useState<ImageFace[]>([]);
  const [scanState, setScanState] = useState<ImageScanState | null>(null);
  const [labels, setLabels] = useState<UserLabels>({
    containsPerson: null,
    containsAnimal: null,
  });
  const [hist, setHist] = useState<HistData | null>(null);
  const [sources, setSources] = useState<MergeSources | null>(null);
  const [pair, setPair] = useState<PairInfo | null>(null);
  const [locating, setLocating] = useState(false);
  async function locate(row: ImageRow) {
    setLocating(true);
    try {
      const file = await open({ directory: false, multiple: false,
        title: `Locate ${row.filename} in a watched folder` });
      if (typeof file !== "string") return;
      await locateOriginal(row, file);
      setToast(`Verified and relinked ${row.filename}`);
    } catch (error) {
      setToast(`Could not relink ${row.filename}. ${String(error)}`);
    } finally {
      setLocating(false);
    }
  }
  const [exportingDng, setExportingDng] = useState(false);

  useEffect(() => {
    if (meta === null) {
      setAiCaption(null);
      setAiDetections([]);
      setAiPresence(null);
      setAiFaces([]);
      setLabels({ containsPerson: null, containsAnimal: null });
      setHist(null);
      setSources(null);
      setPair(null);
      return;
    }
    let cancelled = false;
    setHist(null);
    setSources(null);
    setPair(null);
    void imageHistogram(meta.id).then((h) => {
      if (!cancelled) setHist(h);
    });
    void imageSources(meta.id).then((s) => {
      if (!cancelled) setSources(s);
    });
    void imagePair(meta.id).then((p) => {
      if (!cancelled) setPair(p);
    });
    void Promise.all([
      imageCaption(meta.id),
      imageDetections(meta.id),
      imagePresence(meta.id),
      imageUserLabels(meta.id),
      imageFaces(meta.id),
      imageScanState(meta.id),
    ]).then(([cap, dets, pres, lab, faces, scan]) => {
      if (!cancelled) {
        setAiCaption(cap);
        setAiDetections(dets);
        setAiPresence(pres);
        setLabels(lab);
        setAiFaces(faces);
        setScanState(scan);
      }
    });
    return () => {
      cancelled = true;
    };
  }, [meta?.id, analysisVersion]);

  // Export HDR as DNG (Lightroom interop): save-file dialog → IPC → toast. Mirrors
  // `usePresets.ts`'s `exportPreset` save-dialog pattern.
  const doExportDng = async () => {
    if (!meta) return;
    const stem = meta.filename.replace(/\.[^.]+$/, "");
    let dest: string | null;
    try {
      dest = await save({
        title: "Export HDR as DNG",
        defaultPath: `${stem}.dng`,
        filters: [{ name: "DNG", extensions: ["dng"] }],
      });
    } catch {
      return;
    }
    if (!dest) return;
    setExportingDng(true);
    try {
      await hdrExportDng(meta.id, dest);
      setToast(`Exported "${stem}.dng"`);
    } catch {
      setToast("Couldn't export DNG");
    } finally {
      setExportingDng(false);
    }
  };

  const toggleLabel = (field: "person" | "animal", checked: boolean) => {
    if (meta === null) return;
    const key = field === "person" ? "containsPerson" : "containsAnimal";
    setLabels((prev) => ({ ...prev, [key]: checked })); // optimistic
    void setImageUserLabel(meta.id, field, checked)
      .then(() => handlers.onPresenceChanged?.())
      .catch(() => {
        setLabels((prev) => ({ ...prev, [key]: !checked })); // revert on error
      });
  };

  const memberIds = new Set(imageCollections.map((c) => c.id));
  const addableCollections = allCollections.filter(
    (c) => !c.isSmart && !memberIds.has(c.id),
  );
  const stars = meta?.stars ?? 0;
  const flag = meta?.flag ?? "none";
  const activeLabel = meta?.colorLabel ?? "";

  const metaRows: { label: string; value: string }[] = meta
    ? [
        { label: "Camera", value: meta.cameraModel ?? "—" },
        { label: "Lens", value: meta.lens ?? "—" },
        {
          label: "Focal",
          value: meta.focalLength != null ? `${meta.focalLength} mm` : "—",
        },
        {
          label: "Aperture",
          value: meta.aperture != null ? `f/${meta.aperture}` : "—",
        },
        { label: "Shutter", value: meta.shutter ?? "—" },
        { label: "ISO", value: meta.iso != null ? String(meta.iso) : "—" },
        {
          label: "Size",
          value:
            meta.width != null && meta.height != null
              ? `${meta.width}×${meta.height}`
              : "—",
        },
        {
          label: "Date",
          value: meta.captureDate != null ? formatDate(meta.captureDate) : "—",
        },
        { label: "File", value: meta.filename },
      ]
    : [];

  const previewSrc = meta
    ? thumbUrl(meta.contentHash, 512, meta.editedAt, thumbVersions[meta.id])
    : null;

  const appliedNames = new Set(keywords.map((k) => k.name.toLowerCase()));
  const suggestions = keywordSuggestions.filter(
    (k) => !appliedNames.has(k.name.toLowerCase()),
  );

  function commitKeyword() {
    const name = kwInput.trim();
    if (!name || !meta) return;
    if (!appliedNames.has(name.toLowerCase())) handlers.onAddKeyword(name);
    setKwInput("");
  }

  return (
    <aside
      style={{
        background: "var(--color-app)",
        borderLeft: "1px solid var(--color-line)",
        overflowY: "auto",
        minHeight: 0,
        height: "100%",
      }}
    >
      {/* Preview */}
      <div
        style={{
          margin: 14,
          borderRadius: "var(--radius-md)",
          overflow: "hidden",
          outline: "1px solid var(--color-line)",
          position: "relative",
          background: "var(--color-stage)",
          lineHeight: 0,
        }}
      >
        {previewSrc && (
          <img
            src={previewSrc}
            alt={meta?.filename ?? ""}
            style={{ width: "100%", height: "auto", display: "block" }}
          />
        )}
        {previewSrc && (
          <div
            style={{
              position: "absolute",
              inset: 0,
              boxShadow: "inset 0 0 50px rgba(0,0,0,.4)",
              pointerEvents: "none",
            }}
          />
        )}
      </div>

      {/* Rating */}
      <div
        style={{
          padding: "14px 16px",
          borderTop: "1px solid var(--color-line)",
        }}
      >
        <div
          style={{
            fontSize: 10.5,
            letterSpacing: ".06em",
            textTransform: "uppercase",
            color: "var(--color-t3)",
            fontWeight: 600,
            marginBottom: 10,
          }}
        >
          Rating
        </div>
        <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
          {/* Stars */}
          <div data-testid="rating-stars" style={{ display: "flex", gap: 1 }}>
            {[1, 2, 3, 4, 5].map((n) => (
              <svg
                key={n}
                viewBox="0 0 16 16"
                width={16}
                height={16}
                fill={n <= stars ? "var(--color-star)" : "none"}
                stroke={n <= stars ? "var(--color-star)" : "var(--color-t3)"}
                strokeWidth="1.2"
                style={{
                  cursor: meta ? "pointer" : "default",
                  display: "block",
                }}
                onClick={() => {
                  if (!meta) return;
                  handlers.onSetRating(n === stars ? 0 : n);
                }}
              >
                <path d="M8 2.2l1.7 3.6 3.9.5-2.9 2.7.8 3.9L8 11l-3.5 1.9.8-3.9L2.4 6.3l3.9-.5z" />
              </svg>
            ))}
          </div>
          {/* Pick/Reject */}
          <div style={{ display: "flex", gap: 6, flex: 1 }}>
            <button
              disabled={!meta}
              onClick={() =>
                handlers.onSetFlag(flag === "pick" ? "none" : "pick")
              }
              style={{
                flex: 1,
                padding: 6,
                borderRadius: "var(--radius-sm)",
                border: "1px solid",
                fontSize: 12,
                fontWeight: 500,
                color:
                  flag === "pick" ? "var(--color-pick)" : "var(--color-t2)",
                borderColor:
                  flag === "pick"
                    ? "rgba(109,176,116,.4)"
                    : "var(--color-line)",
                background:
                  flag === "pick" ? "rgba(109,176,116,.1)" : "transparent",
                cursor: meta ? "pointer" : "default",
              }}
            >
              Pick
            </button>
            <button
              disabled={!meta}
              onClick={() =>
                handlers.onSetFlag(flag === "reject" ? "none" : "reject")
              }
              style={{
                flex: 1,
                padding: 6,
                borderRadius: "var(--radius-sm)",
                border: "1px solid",
                fontSize: 12,
                fontWeight: 500,
                color:
                  flag === "reject" ? "var(--color-reject)" : "var(--color-t2)",
                borderColor:
                  flag === "reject"
                    ? "rgba(197,109,109,.4)"
                    : "var(--color-line)",
                background:
                  flag === "reject" ? "rgba(197,109,109,.1)" : "transparent",
                cursor: meta ? "pointer" : "default",
              }}
            >
              Reject
            </button>
          </div>
        </div>
        {/* Color labels */}
        <div
          style={{
            display: "flex",
            gap: 6,
            alignItems: "center",
            marginTop: 12,
          }}
        >
          {LABEL_COLORS.map(({ key, bg }) => (
            <span
              key={key}
              onClick={() => {
                if (!meta) return;
                handlers.onSetLabel(activeLabel === key ? null : key);
              }}
              style={{
                width: 9,
                height: 9,
                borderRadius: "50%",
                background: bg,
                boxShadow:
                  activeLabel === key
                    ? "0 0 0 2px var(--color-accent-line)"
                    : "0 0 0 2px rgba(0,0,0,.3)",
                cursor: meta ? "pointer" : "default",
                display: "block",
              }}
            />
          ))}
        </div>
      </div>

      {/* Histogram */}
      <div
        style={{
          padding: "14px 16px",
          borderTop: "1px solid var(--color-line)",
        }}
      >
        <div
          style={{
            fontSize: 10.5,
            letterSpacing: ".06em",
            textTransform: "uppercase",
            color: "var(--color-t3)",
            fontWeight: 600,
            marginBottom: 10,
          }}
        >
          Histogram
        </div>
        <div
          style={{
            height: 64,
            borderRadius: "var(--radius-sm)",
            background: "var(--color-stage)",
            outline: "1px solid var(--color-line)",
            overflow: "hidden",
          }}
        >
          <HistogramSvg data={hist} />
        </div>
      </div>

      {/* Metadata */}
      <div
        style={{
          padding: "14px 16px",
          borderTop: "1px solid var(--color-line)",
        }}
      >
        <div
          style={{
            fontSize: 10.5,
            letterSpacing: ".06em",
            textTransform: "uppercase",
            color: "var(--color-t3)",
            fontWeight: 600,
            marginBottom: 10,
          }}
        >
          Metadata
        </div>
        {meta === null ? (
          <div style={{ fontSize: 12, color: "var(--color-t3)" }}>
            No image selected
          </div>
        ) : (
          <dl
            style={{
              display: "grid",
              gridTemplateColumns: "auto 1fr",
              gap: "7px 14px",
              fontSize: 12,
            }}
          >
            {metaRows.map(({ label, value }) => (
              <Fragment key={label}>
                <dt style={{ color: "var(--color-t3)" }}>{label}</dt>
                <dd
                  style={{
                    color: "var(--color-t1)",
                    fontFamily: "var(--font-mono)",
                    fontSize: 11.5,
                    textAlign: "right",
                  }}
                >
                  {value}
                </dd>
              </Fragment>
            ))}
          </dl>
        )}
        {meta && (
          <button
            onClick={() => void locate(meta)}
            disabled={locating}
            title="Choose an exact copy inside a watched folder. The original path must be empty."
            style={{ marginTop: 10, fontSize: 12, cursor: "pointer", color: "var(--color-t2)" }}
          >
            {locating ? "Verifying…" : "Locate missing original…"}
          </button>
        )}
        {meta !== null && meta.format === "hdr" && (
          <button
            onClick={() => void doExportDng()}
            disabled={exportingDng}
            title="Uncompressed float DNG (~400 MB at 33 MP) — opens in Lightroom"
            style={{
              marginTop: 12,
              width: "100%",
              border: "1px solid var(--color-line)",
              background: "var(--color-elev)",
              color: "var(--color-t1)",
              borderRadius: "var(--radius-sm)",
              padding: "6px 10px",
              fontSize: 12,
              cursor: exportingDng ? "default" : "pointer",
              opacity: exportingDng ? 0.6 : 1,
            }}
          >
            {exportingDng ? "Exporting…" : "Export DNG…"}
          </button>
        )}
      </div>

      {/* Source frames — only for a merged (HDR bracket / panorama) image. Rows are informational
          only, not clickable: `selectedImage` above resolves purely against the currently-loaded
          library grid page (`lib.images.find` in LibraryView), so selecting a source frame that
          isn't in that page would silently no-op — there's no cross-page "jump to image" path in
          this app yet (the unused `imageMeta` IPC looks like a stub for exactly that gap). */}
      {sources !== null && (
        <div
          style={{
            padding: "14px 16px",
            borderTop: "1px solid var(--color-line)",
          }}
        >
          <div
            style={{
              fontSize: 10.5,
              letterSpacing: ".06em",
              textTransform: "uppercase",
              color: "var(--color-t3)",
              fontWeight: 600,
              marginBottom: 10,
            }}
          >
            Source frames
          </div>
          <div style={{ display: "flex", flexDirection: "column", gap: 5 }}>
            {sources.sources.map((s) => (
              <div
                key={s.imageId}
                title={s.present ? s.filename : `${s.filename} — file is missing`}
                style={{
                  display: "flex",
                  alignItems: "center",
                  gap: 8,
                  fontSize: 11.5,
                  padding: "5px 8px",
                  borderRadius: "var(--radius-sm)",
                  background: "var(--color-elev)",
                  border: "1px solid var(--color-line)",
                  opacity: s.present ? 1 : 0.55,
                }}
              >
                <span
                  style={{
                    color: "var(--color-t3)",
                    fontFamily: "var(--font-mono)",
                    fontSize: 10,
                    minWidth: 14,
                    flexShrink: 0,
                  }}
                >
                  {s.position + 1}
                </span>
                <span
                  style={{
                    color: "var(--color-t2)",
                    flex: 1,
                    overflow: "hidden",
                    textOverflow: "ellipsis",
                    whiteSpace: "nowrap",
                  }}
                >
                  {s.filename}
                </span>
                {sources.kind === "hdr" && s.relativeEv != null && (
                  <span
                    style={{
                      color: "var(--color-t3)",
                      fontFamily: "var(--font-mono)",
                      fontSize: 10.5,
                      flexShrink: 0,
                    }}
                  >
                    {s.relativeEv >= 0 ? "+" : ""}
                    {s.relativeEv.toFixed(1)} EV
                  </span>
                )}
                {!s.present && (
                  <span
                    style={{
                      color: "var(--color-reject)",
                      fontSize: 10,
                      flexShrink: 0,
                    }}
                  >
                    missing
                  </span>
                )}
              </div>
            ))}
          </div>
        </div>
      )}

      {/* RAW + JPEG pair — the companion files the camera wrote beside this RAW (linked at import).
          Rows are informational; "Unpair" drops the link only, never a file, and the freed companion
          reappears in the grid (the backend emits `library:changed`). */}
      {pair !== null && meta !== null && (
        <div
          style={{
            padding: "14px 16px",
            borderTop: "1px solid var(--color-line)",
          }}
        >
          <div
            style={{
              fontSize: 10.5,
              letterSpacing: ".06em",
              textTransform: "uppercase",
              color: "var(--color-t3)",
              fontWeight: 600,
              marginBottom: 10,
            }}
          >
            Paired files
          </div>
          <div style={{ display: "flex", flexDirection: "column", gap: 5 }}>
            {pair.secondaries.map((s) => (
              <div
                key={s.id}
                title={s.path}
                style={{
                  display: "flex",
                  alignItems: "center",
                  gap: 8,
                  fontSize: 11.5,
                  padding: "5px 8px",
                  borderRadius: "var(--radius-sm)",
                  background: "var(--color-elev)",
                  border: "1px solid var(--color-line)",
                }}
              >
                <span
                  style={{
                    color: "var(--color-t2)",
                    flex: 1,
                    overflow: "hidden",
                    textOverflow: "ellipsis",
                    whiteSpace: "nowrap",
                  }}
                >
                  {s.filename}
                </span>
                <button
                  onClick={() => {
                    void imagePairUnlink(s.id).then(async () => {
                      setPair(await imagePair(meta.id));
                      setToast(`Unpaired ${s.filename}`);
                    });
                  }}
                  style={{
                    background: "none",
                    border: "none",
                    color: "var(--color-t3)",
                    fontSize: 11,
                    cursor: "pointer",
                    padding: 0,
                    flexShrink: 0,
                  }}
                >
                  Unpair
                </button>
              </div>
            ))}
          </div>
          <div
            style={{ fontSize: 10.5, color: "var(--color-t3)", marginTop: 8 }}
          >
            {pair.role === "primary"
              ? "Hidden from the grid; edits and metadata stay per file."
              : "This file is a companion of its RAW."}
          </div>
        </div>
      )}

      {/* Keywords */}
      <div
        style={{
          padding: "14px 16px",
          borderTop: "1px solid var(--color-line)",
        }}
      >
        <div
          style={{
            fontSize: 10.5,
            letterSpacing: ".06em",
            textTransform: "uppercase",
            color: "var(--color-t3)",
            fontWeight: 600,
            marginBottom: 10,
          }}
        >
          Keywords
        </div>
        {meta === null ? (
          <div style={{ fontSize: 12, color: "var(--color-t3)" }}>
            No image selected
          </div>
        ) : (
          <>
            <div style={{ display: "flex", flexWrap: "wrap", gap: 6 }}>
              {keywords.length === 0 && (
                <span style={{ fontSize: 11.5, color: "var(--color-t3)" }}>
                  No keywords
                </span>
              )}
              {keywords.map((kw) => (
                <span
                  key={kw.id}
                  style={{
                    display: "inline-flex",
                    alignItems: "center",
                    gap: 5,
                    fontSize: 11.5,
                    color: "var(--color-t2)",
                    background: "var(--color-elev)",
                    border: "1px solid var(--color-line)",
                    borderRadius: 20,
                    padding: "3px 5px 3px 9px",
                  }}
                >
                  {kw.name}
                  <button
                    onClick={() => handlers.onRemoveKeyword(kw.id)}
                    title={`Remove ${kw.name}`}
                    aria-label={`Remove ${kw.name}`}
                    style={{
                      display: "flex",
                      alignItems: "center",
                      justifyContent: "center",
                      width: 14,
                      height: 14,
                      borderRadius: "50%",
                      border: "none",
                      background: "var(--color-line)",
                      color: "var(--color-t1)",
                      fontSize: 11,
                      lineHeight: 1,
                      cursor: "pointer",
                    }}
                  >
                    ×
                  </button>
                </span>
              ))}
            </div>
            <input
              list="kw-suggestions"
              value={kwInput}
              onChange={(e) => setKwInput(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  commitKeyword();
                }
              }}
              onBlur={commitKeyword}
              placeholder="Add keyword…"
              style={{
                marginTop: 8,
                width: "100%",
                background: "var(--color-panel)",
                border: "1px solid var(--color-line)",
                borderRadius: "var(--radius-sm)",
                color: "var(--color-t1)",
                fontSize: 12,
                padding: "5px 8px",
                outline: "none",
              }}
            />
            <datalist id="kw-suggestions">
              {suggestions.map((k) => (
                <option key={k.id} value={k.name} />
              ))}
            </datalist>
          </>
        )}
      </div>

      {/* Detected / AI */}
      <div
        style={{
          padding: "14px 16px",
          borderTop: "1px solid var(--color-line)",
        }}
      >
        <div
          style={{
            fontSize: 10.5,
            letterSpacing: ".06em",
            textTransform: "uppercase",
            color: "var(--color-t3)",
            fontWeight: 600,
            marginBottom: 10,
          }}
        >
          Detected / AI
        </div>
        {meta === null ? (
          <div style={{ fontSize: 12, color: "var(--color-t3)" }}>
            No image selected
          </div>
        ) : (
          <>
            <ScanRecord state={scanState} />
            {aiCaption === null &&
              aiDetections.length === 0 &&
              aiPresence === null &&
              aiFaces.length === 0 && (
                <div
                  style={{
                    fontSize: 11.5,
                    color: "var(--color-t3)",
                    marginBottom: 10,
                  }}
                >
                  Nothing detected in this photo
                </div>
              )}
          </>
        )}
        {meta !== null && (
          <>
            {aiCaption !== null && (
              <>
                <div
                  style={{
                    fontSize: 12,
                    color: "var(--color-t2)",
                    fontStyle: "italic",
                    lineHeight: 1.45,
                    marginBottom: aiCaption.keywords.length > 0 ? 6 : 0,
                  }}
                >
                  {aiCaption.caption}
                </div>
                {aiCaption.keywords.length > 0 && (
                  <div
                    style={{
                      fontSize: 11,
                      color: "var(--color-t3)",
                      marginBottom: aiDetections.length > 0 ? 10 : 0,
                      lineHeight: 1.4,
                    }}
                  >
                    {aiCaption.keywords.join(", ")}
                  </div>
                )}
              </>
            )}
            {DETECTION_CATEGORIES.map((cat) => {
              const dets = aiDetections.filter((d) => d.category === cat);
              if (dets.length === 0) return null;
              return (
                <div key={cat} style={{ marginBottom: 8 }}>
                  <div
                    style={{
                      fontSize: 10,
                      letterSpacing: ".05em",
                      textTransform: "uppercase",
                      color: "var(--color-t3)",
                      fontWeight: 600,
                      marginBottom: 5,
                    }}
                  >
                    {cat}
                  </div>
                  <div style={{ display: "flex", flexWrap: "wrap", gap: 5 }}>
                    {dets.map((d, i) => (
                      <span
                        key={i}
                        style={{
                          display: "inline-flex",
                          alignItems: "center",
                          gap: 4,
                          fontSize: 11,
                          color: "var(--color-t2)",
                          background: "var(--color-elev)",
                          border: "1px solid var(--color-line)",
                          borderRadius: 20,
                          padding: "2px 8px",
                        }}
                      >
                        {d.label}
                        <span
                          style={{ color: "var(--color-t3)", fontSize: 10 }}
                        >
                          {Math.round(d.confidence * 100)}%
                        </span>
                      </span>
                    ))}
                  </div>
                </div>
              );
            })}
            {aiFaces.length > 0 && (
              <div style={{ marginBottom: 8 }}>
                <div
                  style={{
                    fontSize: 10,
                    letterSpacing: ".05em",
                    textTransform: "uppercase",
                    color: "var(--color-t3)",
                    fontWeight: 600,
                    marginBottom: 5,
                  }}
                >
                  People
                </div>
                <div style={{ display: "flex", flexWrap: "wrap", gap: 5 }}>
                  {aiFaces.map((f) => (
                    <span
                      key={f.id}
                      style={{
                        display: "inline-flex",
                        alignItems: "center",
                        fontSize: 11,
                        color:
                          f.personName != null
                            ? "var(--color-t2)"
                            : "var(--color-t3)",
                        fontStyle: f.personName != null ? undefined : "italic",
                        background: "var(--color-elev)",
                        border: "1px solid var(--color-line)",
                        borderRadius: 20,
                        padding: "2px 8px",
                      }}
                    >
                      {f.personName ?? "Unknown"}
                    </span>
                  ))}
                </div>
              </div>
            )}
            {aiPresence !== null && (
              <div
                style={{
                  fontSize: 10.5,
                  color: "var(--color-t3)",
                  marginTop: 4,
                }}
                title="MobileCLIP presence probe (advisory; manual labels below are the ground truth)"
              >
                probe&nbsp; person {aiPresence.pPerson.toFixed(2)} ·&nbsp;animal{" "}
                {aiPresence.pAnimal.toFixed(2)}
              </div>
            )}
          </>
        )}
        {/* Ground truth — manual labels (eval dataset). Checked = image contains the subject. */}
        {meta !== null && (
          <div
            style={{
              display: "flex",
              gap: 16,
              marginTop: 12,
              paddingTop: 10,
              borderTop: "1px solid var(--color-line)",
            }}
          >
            {(
              [
                ["person", "Contains person", labels.containsPerson],
                ["animal", "Contains animal", labels.containsAnimal],
              ] as const
            ).map(([field, lbl, val]) => (
              <label
                key={field}
                style={{
                  display: "inline-flex",
                  alignItems: "center",
                  gap: 6,
                  fontSize: 11.5,
                  color: "var(--color-t2)",
                  cursor: "pointer",
                  userSelect: "none",
                }}
              >
                <input
                  type="checkbox"
                  checked={val === true}
                  onChange={(e) => toggleLabel(field, e.target.checked)}
                />
                {lbl}
              </label>
            ))}
          </div>
        )}
      </div>

      {/* Collections */}
      <div
        style={{
          padding: "14px 16px",
          borderTop: "1px solid var(--color-line)",
        }}
      >
        <div
          style={{
            fontSize: 10.5,
            letterSpacing: ".06em",
            textTransform: "uppercase",
            color: "var(--color-t3)",
            fontWeight: 600,
            marginBottom: 10,
          }}
        >
          Collections
        </div>
        {meta === null ? (
          <div style={{ fontSize: 12, color: "var(--color-t3)" }}>
            No image selected
          </div>
        ) : (
          <>
            <div style={{ display: "flex", flexWrap: "wrap", gap: 6 }}>
              {imageCollections.length === 0 && (
                <span style={{ fontSize: 11.5, color: "var(--color-t3)" }}>
                  Not in any collection
                </span>
              )}
              {imageCollections.map((c) => (
                <span
                  key={c.id}
                  style={{
                    display: "inline-flex",
                    alignItems: "center",
                    gap: 5,
                    fontSize: 11.5,
                    color: "var(--color-t2)",
                    background: "var(--color-elev)",
                    border: "1px solid var(--color-line)",
                    borderRadius: 20,
                    padding: "3px 5px 3px 9px",
                  }}
                >
                  {c.name}
                  <button
                    onClick={() => handlers.onRemoveFromCollection(c.id)}
                    title={`Remove from ${c.name}`}
                    aria-label={`Remove from ${c.name}`}
                    style={{
                      display: "flex",
                      alignItems: "center",
                      justifyContent: "center",
                      width: 14,
                      height: 14,
                      borderRadius: "50%",
                      border: "none",
                      background: "var(--color-line)",
                      color: "var(--color-t1)",
                      fontSize: 11,
                      lineHeight: 1,
                      cursor: "pointer",
                    }}
                  >
                    ×
                  </button>
                </span>
              ))}
            </div>
            {addableCollections.length > 0 && (
              <select
                value=""
                onChange={(e) => {
                  const id = Number(e.target.value);
                  if (id) handlers.onAddToCollection(id);
                }}
                style={{
                  marginTop: 8,
                  width: "100%",
                  background: "var(--color-panel)",
                  border: "1px solid var(--color-line)",
                  borderRadius: "var(--radius-sm)",
                  color: "var(--color-t2)",
                  fontSize: 12,
                  padding: "5px 8px",
                  cursor: "pointer",
                }}
              >
                <option value="">Add to collection…</option>
                {addableCollections.map((c) => (
                  <option key={c.id} value={c.id}>
                    {c.name}
                  </option>
                ))}
              </select>
            )}
          </>
        )}
      </div>
    </aside>
  );
}

/** Relative time for a scan timestamp ("2h ago"), falling back to a date past a week. */
function whenLabel(epoch: number): string {
  const secs = Math.max(0, Math.floor(Date.now() / 1000) - epoch);
  if (secs < 60) return "just now";
  if (secs < 3600) return `${Math.floor(secs / 60)}m ago`;
  if (secs < 86400) return `${Math.floor(secs / 3600)}h ago`;
  if (secs < 604800) return `${Math.floor(secs / 86400)}d ago`;
  return new Date(epoch * 1000).toLocaleDateString();
}

/**
 * Per-photo scan record: which stages ran, when, and which failed.
 *
 * Before this existed the panel inferred "Not analyzed yet" from empty results, so a photo that was
 * scanned and genuinely contains nothing looked identical to one that was never scanned — and to one
 * whose decode failed on every attempt.
 */
function ScanRecord({ state }: { state: ImageScanState | null }) {
  if (!state) return null;
  const label = (id: string) =>
    SCAN_STAGES.find((s) => s.id === id)?.label ?? id;
  const mark = { ok: "✓", error: "✗", pending: "—" } as const;
  const color = {
    ok: "var(--color-t2)",
    error: "var(--color-danger, #e5685f)",
    pending: "var(--color-t3)",
  } as const;

  return (
    <div style={{ marginBottom: 12 }} data-testid="scan-record">
      {state.stages.map((s) => (
        <div
          key={s.id}
          title={s.error ?? undefined}
          style={{
            display: "flex",
            alignItems: "baseline",
            gap: 8,
            fontSize: 11.5,
            lineHeight: 1.7,
            color: color[s.status],
          }}
        >
          <span style={{ width: 10, flex: "none" }}>{mark[s.status]}</span>
          <span style={{ flex: 1, minWidth: 0 }}>{label(s.id)}</span>
          <span style={{ color: "var(--color-t3)", flex: "none" }}>
            {s.status === "error"
              ? "failed"
              : s.status === "pending"
                ? s.attemptedAt
                  ? "older model"
                  : "not run"
                : s.attemptedAt
                  ? whenLabel(s.attemptedAt)
                  : ""}
          </span>
        </div>
      ))}
    </div>
  );
}

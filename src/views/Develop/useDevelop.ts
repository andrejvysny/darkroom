import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { useAppStore } from "../../store/app";
import { useDevelopStore, freshDefaults } from "../../store/develop";
import {
  developEditUnreadable,
  developGetEdit,
  developGetHistogram,
  developHistogram,
  developPrefetch,
  developPreviewJpeg,
  developRegenThumb,
  developRender,
  developSession,
  developSetEdit,
  denoiseApply,
  denoiseClear,
  effectivePreviewEdge,
  maskAiEncode,
  maskAiPrompt,
  thumbPrioritize,
  thumbUrl,
  MASK_CAP,
  type BrushStroke,
  type ComponentKind,
  type DevelopParams,
  type HistData,
  type LocalAdjust,
  type Mask,
  type MaskComponent,
  type RenderedFrame,
  type ScalarParamKey,
  type ToneCurveChannel,
  type CurvePoint,
  type HslBand,
  type Crop,
  type CbRgb,
  type ChannelMix,
  type Border,
  type Denoise,
  DEFAULT_CROP,
} from "../../lib/ipc";
import type { DerivedView } from "../../lib/viewport";
import {
  developPersistence,
  configureDevelopPersistence,
} from "../../lib/developPersistence";
import { log } from "../../lib/logger";

// Warm-cache renders are single-digit ms; a short debounce keeps sliders feeling real-time.
const RENDER_DEBOUNCE_MS = 20;
// The whole-crop histogram is a separate (cheap, warm-cache) render; a longer debounce keeps it off
// the hot path during fast slider drags — it only needs to settle, not track every frame.
const HISTOGRAM_DEBOUNCE_MS = 120;
// Edits within this window of each other coalesce into ONE undo step (so a slider drag is a single
// ⌘Z, not dozens). A new burst (first edit after this idle gap) snapshots the pre-edit state.
const UNDO_BURST_MS = 700;

export function useDevelop() {
  const selectedId = useAppStore((s) => s.selectedId);
  const params = useDevelopStore((s) => s.params);
  const previewUrl = useDevelopStore((s) => s.previewUrl);
  const showBefore = useDevelopStore((s) => s.showBefore);
  const setPreviewUrl = useDevelopStore((s) => s.setPreviewUrl);
  const setRendering = useDevelopStore((s) => s.setRendering);
  const setHistogram = useDevelopStore((s) => s.setHistogram);
  const resetParams = useDevelopStore((s) => s.resetParams);
  const maskOverlayVisible = useDevelopStore((s) => s.maskOverlayVisible);
  const selectedMaskIndex = useDevelopStore((s) => s.selectedMaskIndex);

  // Sequence counter for stale-drop: only the latest render wins.
  const renderSeq = useRef(0);
  // Preview object URL we own (revoke on image change / unmount).
  const previewObjUrl = useRef<string | null>(null);
  // Tracks the last before/after value so the toggle effect ignores selection changes.
  const prevShowBefore = useRef(showBefore);
  // Last view the canvas passed to us — used to re-render on param/overlay changes.
  const lastDerivedRef = useRef<DerivedView | null>(null);
  // Image id whose whole-crop histogram has been seeded since load (so the first warm render seeds it
  // exactly once — not on every pan/zoom). Reset to null on image change.
  const histogramSeededFor = useRef<number | null>(null);
  // Timestamp of the last commit, for undo-burst coalescing.
  const lastCommitAt = useRef(0);
  // The params as first loaded for the current image (the "opened" state, for Revert to opened).
  const openedParams = useRef<DevelopParams | null>(null);
  // Reactive trigger: bumped on every param/overlay/before-after change so Stage re-renders (paints)
  // the canvas at the current view. (Slider edits don't change the view, so without this they'd only
  // appear on the next zoom/pan.)
  const [renderTick, setRenderTick] = useState(0);
  // Set when a render threw (not when superseded). One automatic retry per failure streak; after
  // that the Stage overlay offers a manual retry. Cleared by any successful frame.
  const [renderError, setRenderError] = useState<string | null>(null);
  const retryUsed = useRef(false);
  const retryTimer = useRef<ReturnType<typeof setTimeout> | null>(null);

  function setPreview(url: string | null) {
    if (previewObjUrl.current) URL.revokeObjectURL(previewObjUrl.current);
    previewObjUrl.current = url;
    setPreviewUrl(url);
  }

  // Debounced whole-crop histogram refresh — the dedicated full-frame pass (not the viewport buffer),
  // so the panel stays correct while zoomed. Reads showBefore/params at fire time. Skips on the
  // backend if the full-res cache is cold (a warm pass follows the first viewport render).
  const debouncedHistogram = useCallback(
    (() => {
      let timer: ReturnType<typeof setTimeout> | null = null;
      const run = (id: number) => {
        if (timer !== null) clearTimeout(timer);
        timer = setTimeout(() => {
          const st = useDevelopStore.getState();
          const p = st.showBefore ? freshDefaults() : st.params;
          developHistogram(id, p).catch((e) =>
            log.warn("develop", "histogram failed", {
              imageId: id,
              ...log.errorSummary(e),
            }),
          );
        }, HISTOGRAM_DEBOUNCE_MS);
      };
      return Object.assign(run, {
        cancel: () => {
          if (timer !== null) clearTimeout(timer);
          timer = null;
        },
      });
    })(),
    [],
  );

  /**
   * The render function given to Stage/CanvasViewer.
   * Called by the viewport hook on every view change (rAF-throttled).
   * Also called explicitly (via renderTriggerRef bump) when params/overlay change.
   */
  const renderFrame = useCallback(
    async (derived: DerivedView): Promise<RenderedFrame | null> => {
      const id = useAppStore.getState().selectedId;
      if (id === null) return null;

      lastDerivedRef.current = derived;
      const seq = ++renderSeq.current;
      setRendering(true);

      try {
        const st = useDevelopStore.getState();
        const p = st.showBefore ? freshDefaults() : st.params;
        // Crop mode: render the FULL frame (so the overlay maps 1:1) but keep the straighten angle +
        // 90° rotation so the whole image visibly rotates under the crop box (Lightroom-style). The
        // cropPreview flag forces auto-zoom off + dims the exposed corners.
        const rp = st.cropMode
          ? {
              ...p,
              crop: {
                ...DEFAULT_CROP,
                angle: p.crop.angle,
                rot90: p.crop.rot90,
              },
            }
          : p;

        const overlayIdx =
          st.maskOverlayVisible && st.selectedMaskIndex !== null
            ? st.selectedMaskIndex
            : -1;

        const frame = await developRender(
          id,
          rp,
          derived.view,
          derived.outW,
          derived.outH,
          overlayIdx,
          st.cropMode,
        );
        if (seq !== renderSeq.current || useAppStore.getState().selectedId !== id) return null; // superseded
        if (frame) {
          retryUsed.current = false;
          setRenderError(null);
        }
        // The full-res cache is now warm for `id`. Seed the whole-crop histogram once per image open
        // (param edits / before-after toggle trigger their own refresh; pan/zoom must not), and
        // prefetch the filmstrip neighbors — AFTER the first frame so the predictive decodes never
        // compete with this image's own decode.
        if (frame && histogramSeededFor.current !== id) {
          histogramSeededFor.current = id;
          debouncedHistogram(id);
          const order = useAppStore.getState().libraryImages;
          const i = order.findIndex((r) => r.id === id);
          if (i >= 0) {
            const neighbors = [i + 1, i - 1, i + 2]
              .filter((j) => j >= 0 && j < order.length)
              .map((j) => order[j].id);
            if (neighbors.length > 0) {
              developPrefetch(neighbors).catch(() => {});
            }
          }
        }
        return frame;
      } catch (err) {
        log.warn("develop", "render failed", {
          imageId: id,
          ...log.errorSummary(err),
        });
        if (seq === renderSeq.current) {
          setRenderError(String(err));
          // One automatic retry per failure streak (transient GPU/cache races self-heal); a newer
          // render supersedes the pending retry via the seq check at fire time.
          if (!retryUsed.current) {
            retryUsed.current = true;
            if (retryTimer.current !== null) clearTimeout(retryTimer.current);
            retryTimer.current = setTimeout(() => {
              retryTimer.current = null;
              if (seq === renderSeq.current) setRenderTick((t) => t + 1);
            }, 300);
          }
        }
        return null;
      } finally {
        if (seq === renderSeq.current) setRendering(false);
      }
    },
    [setRendering, debouncedHistogram],
  );

  // Re-render at the current view (used when params/overlay change without a view change). Bumping
  // the tick makes Stage call its (painting) scheduleRender, which re-reads the live params.
  const rerenderCurrent = useCallback(() => {
    setRenderTick((t) => t + 1);
  }, []);

  // Debounced re-render — fast UI feedback on slider drags.
  const debouncedRerender = useCallback(
    (() => {
      let timer: ReturnType<typeof setTimeout> | null = null;
      const run = () => {
        if (timer !== null) clearTimeout(timer);
        timer = setTimeout(() => rerenderCurrent(), RENDER_DEBOUNCE_MS);
      };
      return Object.assign(run, {
        cancel: () => {
          if (timer !== null) clearTimeout(timer);
          timer = null;
        },
      });
    })(),
    [rerenderCurrent],
  );

  // Update the store, debounce-render, and persist — WITHOUT touching undo history. Used by undo/redo
  // and snapshot restore (which manage history themselves).
  const persistAndRender = useCallback(
    (id: number, next: DevelopParams) => {
      useDevelopStore.setState({ params: next });
      if (!useDevelopStore.getState().showBefore) {
        debouncedRerender();
        debouncedHistogram(id);
      }
      // The backend refuses to overwrite a stored edit it cannot parse, so queueing saves here
      // would just retry into a guaranteed rejection. Render, but do not persist, until Reset.
      if (!useDevelopStore.getState().editUnreadable) {
        developPersistence.queue(id, next);
      }
    },
    [debouncedRerender, debouncedHistogram],
  );

  // Apply a new param set as a user edit: record one undo step per edit burst, then persist.
  const commit = useCallback(
    (id: number, next: DevelopParams) => {
      const now = Date.now();
      if (now - lastCommitAt.current > UNDO_BURST_MS) {
        // New burst: snapshot the pre-edit state so ⌘Z returns to it (drags coalesce into one step).
        useDevelopStore.getState().pushUndo(useDevelopStore.getState().params);
      }
      lastCommitAt.current = now;
      persistAndRender(id, next);
    },
    [persistAndRender],
  );

  // Session undo: step back to the previous pre-edit state, pushing the current one onto redo.
  const undo = useCallback(() => {
    const id = useAppStore.getState().selectedId;
    if (id === null) return;
    const st = useDevelopStore.getState();
    if (st.undoStack.length === 0) return;
    const prev = st.undoStack[st.undoStack.length - 1];
    useDevelopStore.setState({
      undoStack: st.undoStack.slice(0, -1),
      redoStack: [...st.redoStack, st.params],
    });
    lastCommitAt.current = 0; // the next edit starts a fresh burst (won't merge into the undone one)
    persistAndRender(id, prev);
  }, [persistAndRender]);

  const redo = useCallback(() => {
    const id = useAppStore.getState().selectedId;
    if (id === null) return;
    const st = useDevelopStore.getState();
    if (st.redoStack.length === 0) return;
    const nextP = st.redoStack[st.redoStack.length - 1];
    useDevelopStore.setState({
      redoStack: st.redoStack.slice(0, -1),
      undoStack: [...st.undoStack, st.params],
    });
    lastCommitAt.current = 0;
    persistAndRender(id, nextP);
  }, [persistAndRender]);

  // Revert to the state the image had when it was opened (one undoable step).
  const revertToOpened = useCallback(() => {
    const id = useAppStore.getState().selectedId;
    if (id === null || openedParams.current === null) return;
    commit(id, openedParams.current);
  }, [commit]);

  // Histogram: live updates via event.
  useEffect(() => {
    let active = true;
    const un = listen<HistData>("develop:histogram", (ev) => {
      if (active) setHistogram(ev.payload);
    });
    return () => {
      active = false;
      void un.then((fn) => fn());
    };
  }, [setHistogram]);

  // A preview-source fit render can land before the full-resolution GPU source is ready. The backend
  // warms the full source in the background and emits this event so the canvas swaps to the
  // authoritative full-res render without waiting for another user interaction.
  useEffect(() => {
    let active = true;
    const un = listen<{ imageId: number }>("develop:full-ready", (ev) => {
      if (!active) return;
      const id = useAppStore.getState().selectedId;
      if (id !== ev.payload.imageId) return;
      rerenderCurrent();
      debouncedHistogram(id);
    });
    return () => {
      active = false;
      void un.then((fn) => fn());
    };
  }, [rerenderCurrent, debouncedHistogram]);

  // Load + render on image change.
  useEffect(() => {
    renderSeq.current++;
    debouncedRerender.cancel();
    debouncedHistogram.cancel();
    // This effect body runs AFTER selectedId has already changed, so the outgoing image can only be
    // reached through the pending map — flush every dirty image before the new one loads.
    void developPersistence.flushAll();

    if (selectedId === null) {
      setPreview(null);
      setHistogram(null);
      lastDerivedRef.current = null;
      return;
    }

    const id = selectedId;
    let cancelled = false;
    // New image: the first warm render reseeds the whole-crop histogram; error/retry state resets.
    histogramSeededFor.current = null;
    retryUsed.current = false;
    setRenderError(null);
    useDevelopStore.getState().setEditUnreadable(false);
    if (retryTimer.current !== null) {
      clearTimeout(retryTimer.current);
      retryTimer.current = null;
    }

    useDevelopStore.setState({
      selectedMaskIndex: null,
      pickingColor: false,
      cropMode: false,
      imageAspect: 0,
    });

    // 1. Instant first paint — the display-sharp preview (the SAME look the canvas will show). The
    //    `thumb://` protocol serves the cached preview if ready, else the thumb/placeholder, so one
    //    URL implements "prefer sharp preview, fall back" (decision 3). Falls back to the embedded-JPEG
    //    endpoint if the row isn't in the shared store yet (defensive). Prioritize this image's render.
    const row = useAppStore.getState().libraryImages.find((r) => r.id === id);
    if (row) {
      const v = useAppStore.getState().thumbVersions[id];
      // Instant: the cached 512px thumb (same URL the grid used) paints before the sharp preview /
      // GPU render lands, so switching images never flashes blank.
      setPreview(thumbUrl(row.contentHash, 512, row.editedAt, v));
      void effectivePreviewEdge().then((edge) => {
        if (cancelled) return;
        setPreview(thumbUrl(row.contentHash, 1024, row.editedAt, v, edge));
      });
    } else {
      developPreviewJpeg(id)
        .then((url) => {
          if (cancelled) {
            URL.revokeObjectURL(url);
            return;
          }
          setPreview(url);
        })
        .catch((e) =>
          log.warn("develop", "preview jpeg failed", {
            imageId: id,
            ...log.errorSummary(e),
          }),
        );
    }
    void thumbPrioritize([id]);

    // 2. Load saved params; renderFrame will be called by the canvas when it mounts.
    (async () => {
      let p: DevelopParams;
      try {
        p = await developGetEdit(id);
      } catch (err) {
        log.warn("develop", "get edit failed", {
          imageId: id,
          ...log.errorSummary(err),
        });
        p = freshDefaults();
      }
      if (cancelled) return;
      useDevelopStore.setState({ params: p });
      // `develop_get_edit` returns defaults for a blob it cannot parse, which looks exactly like an
      // unedited photo — ask separately so the UI can say so instead of inviting rejected edits.
      developEditUnreadable(id)
        .then((bad) => {
          if (!cancelled) useDevelopStore.getState().setEditUnreadable(bad);
        })
        .catch(() => {});
      // New image: reset session history; remember the opened state for "Revert to opened".
      openedParams.current = p;
      lastCommitAt.current = 0;
      useDevelopStore.getState().clearHistory();
      // Re-render at current view (canvas may already have a lastDerived from the previous image).
      rerenderCurrent();
      // Denoise buffers are in-memory only — if this image was left with denoise enabled, recompute
      // it now so the canvas shows the denoised result (not the clean decode) on open.
      if (p.denoise.enabled && p.denoise.amount > 0) {
        useDevelopStore.getState().setDenoiseBusy(true);
        void denoiseApply(id, p.denoise.amount)
          .then(() => {
            if (useAppStore.getState().selectedId === id) rerenderCurrent();
          })
          .catch((e) => log.warn("develop", `denoise on open failed: ${String(e)}`))
          .finally(() => useDevelopStore.getState().setDenoiseBusy(false));
      }
      try {
        const h = await developGetHistogram();
        if (!cancelled && h) setHistogram(h);
      } catch (e) {
        log.warn("develop", "get histogram failed", {
          imageId: id,
          ...log.errorSummary(e),
        });
      }
    })();

    return () => {
      cancelled = true;
      renderSeq.current++;
      debouncedRerender.cancel();
      debouncedHistogram.cancel();
      setPreview(null);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selectedId]);

  // Before/after toggle: re-render only when it actually flips. The histogram follows the displayed
  // image (BEFORE = defaults, AFTER = edited) — debouncedHistogram reads showBefore at fire time.
  useEffect(() => {
    if (selectedId === null) return;
    if (prevShowBefore.current === showBefore) return;
    prevShowBefore.current = showBefore;
    rerenderCurrent();
    debouncedHistogram(selectedId);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [showBefore]);

  // Overlay toggle: re-render when maskOverlayVisible or selectedMaskIndex changes.
  const prevOverlayKey = useRef(`${maskOverlayVisible}:${selectedMaskIndex}`);
  useEffect(() => {
    const key = `${maskOverlayVisible}:${selectedMaskIndex}`;
    if (prevOverlayKey.current === key) return;
    prevOverlayKey.current = key;
    if (selectedId !== null) rerenderCurrent();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [maskOverlayVisible, selectedMaskIndex]);

  // Wire the persistence coordinator's store-facing side effects, and make the app's "going away"
  // moments (tab hidden, window blur, leaving Develop) durable write points.
  useEffect(() => {
    configureDevelopPersistence({
      onError: (ids) => {
        const rows = useAppStore.getState().libraryImages;
        const names = ids.map((id) => {
          const row = rows.find((photo) => photo.id === id);
          return row ? `${row.filename} (#${id})` : `photo #${id}`;
        });
        useDevelopStore.getState().setSaveError(names.length
          ? `Catalog save failed for ${names.join(", ")}. Darkroom will keep trying.`
          : null);
      },
      afterSave: (id) => {
        void developRegenThumb(id);
      },
    });
    const flush = () => {
      void developPersistence.flushAll();
    };
    const onVisibility = () => {
      if (document.visibilityState === "hidden") flush();
    };
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("blur", flush);
    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("blur", flush);
      flush();
    };
  }, []);

  // Cleanup on unmount.
  useEffect(() => {
    return () => {
      renderSeq.current++;
      debouncedRerender.cancel();
      debouncedHistogram.cancel();
      if (previewObjUrl.current) {
        URL.revokeObjectURL(previewObjUrl.current);
        previewObjUrl.current = null;
      }
      if (retryTimer.current !== null) {
        clearTimeout(retryTimer.current);
        retryTimer.current = null;
      }
    };
  }, [debouncedRerender, debouncedHistogram]);

  // Manual retry from the Stage error overlay: reset the retry budget and re-render.
  const retryRender = useCallback(() => {
    retryUsed.current = false;
    setRenderError(null);
    rerenderCurrent();
  }, [rerenderCurrent]);

  // On leaving an image (navigate away / close Develop), enqueue it so the background queue fills its
  // display-sharp preview tier. Edited previews are generated lazily here — NOT on every slider settle
  // (a full-size render each settle would jank editing); `develop_regen_thumb` keeps the small edited
  // thumb current per settle, and this catches the larger preview once editing stops.
  useEffect(() => {
    if (selectedId === null) return;
    const id = selectedId;
    return () => {
      void thumbPrioritize([id]);
    };
  }, [selectedId]);

  // Mark a Develop session open for the lifetime of this hook so the background thumbnail worker
  // parks between jobs and interactive renders win the GPU.
  useEffect(() => {
    void developSession(true);
    return () => {
      void developSession(false);
    };
  }, []);

  const onParamChange = useCallback(
    (key: ScalarParamKey, value: number) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      commit(selectedId, { ...cur, [key]: value });
    },
    [selectedId, commit],
  );

  const onCurveChange = useCallback(
    (channel: ToneCurveChannel, points: CurvePoint[]) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      commit(selectedId, {
        ...cur,
        toneCurve: { ...cur.toneCurve, [channel]: points },
      });
    },
    [selectedId, commit],
  );

  const onHslChange = useCallback(
    (index: number, patch: Partial<HslBand>) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const hsl = cur.hsl.map((b, i) => (i === index ? { ...b, ...patch } : b));
      commit(selectedId, { ...cur, hsl });
    },
    [selectedId, commit],
  );

  const onCropChange = useCallback(
    (patch: Partial<Crop>) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const next = { ...cur, crop: { ...cur.crop, ...patch } };
      if (useDevelopStore.getState().cropMode) {
        useDevelopStore.setState({ params: next });
        developPersistence.queue(selectedId, next);
      } else {
        commit(selectedId, next);
      }
    },
    [selectedId, commit],
  );

  const onColorBalanceChange = useCallback(
    (patch: Partial<CbRgb>) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      commit(selectedId, { ...cur, cbRgb: { ...cur.cbRgb, ...patch } });
    },
    [selectedId, commit],
  );

  const onChannelMixChange = useCallback(
    (patch: Partial<ChannelMix>) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      commit(selectedId, {
        ...cur,
        channelMix: { ...cur.channelMix, ...patch },
      });
    },
    [selectedId, commit],
  );

  const onBorderChange = useCallback(
    (patch: Partial<Border>) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      commit(selectedId, { ...cur, border: { ...cur.border, ...patch } });
    },
    [selectedId, commit],
  );

  // Denoise is heavy + on-demand: persist the param (undoable) as usual, then drive the raw-domain
  // compute over IPC. Enabling/changing amount runs `denoise_apply` (swaps the denoised source into the
  // render cache, re-blending cached buffers on an amount change → no re-inference); disabling runs
  // `denoise_clear`. Either way we re-render once the backend has updated the cache.
  const onDenoiseChange = useCallback(
    (patch: Partial<Denoise>) => {
      if (selectedId === null) return;
      const id = selectedId;
      const cur = useDevelopStore.getState().params;
      const next = { ...cur, denoise: { ...cur.denoise, ...patch } };
      commit(id, next);
      const d = next.denoise;
      const stillCurrent = () => useAppStore.getState().selectedId === id;
      if (d.enabled && d.amount > 0) {
        useDevelopStore.getState().setDenoiseBusy(true);
        void denoiseApply(id, d.amount)
          .then(() => {
            if (stillCurrent()) rerenderCurrent();
          })
          .catch((e) => log.warn("develop", `denoise failed: ${String(e)}`))
          .finally(() => useDevelopStore.getState().setDenoiseBusy(false));
      } else {
        void denoiseClear(id)
          .then(() => {
            if (stillCurrent()) rerenderCurrent();
          })
          .catch((e) => log.warn("develop", `denoise clear failed: ${String(e)}`));
      }
    },
    [selectedId, commit, rerenderCurrent],
  );

  // ── Mask operations ───────────────────────────────────────────────────────

  const addMask = useCallback(
    (mask: Mask) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      if (cur.masks.length >= MASK_CAP) return;
      const masks = [...cur.masks, mask];
      commit(selectedId, { ...cur, masks });
      useDevelopStore.setState({
        selectedMaskIndex: masks.length - 1,
        selectedComponentIndex: 0,
      });
      // Warm the SAM embedding in the background the moment an AI mask is added, so the first click
      // segments instantly (hides the model download + heavy encode behind the user's aiming time).
      if (mask.components.some((c) => c.kind.type === "ai")) {
        const id = selectedId;
        useDevelopStore.getState().setAiMaskBusy(true);
        void maskAiEncode(id)
          .catch((e) => log.warn("develop", `AI warm failed: ${String(e)}`))
          .finally(() => useDevelopStore.getState().setAiMaskBusy(false));
      }
    },
    [selectedId, commit],
  );

  const updateMask = useCallback(
    (index: number, patch: Partial<Mask>) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const masks = cur.masks.map((m, i) =>
        i === index ? { ...m, ...patch } : m,
      );
      commit(selectedId, { ...cur, masks });
    },
    [selectedId, commit],
  );

  const updateMaskAdjust = useCallback(
    (index: number, patch: Partial<LocalAdjust>) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const m = cur.masks[index];
      if (!m) return;
      const masks = cur.masks.map((mm, i) =>
        i === index ? { ...mm, adjust: { ...mm.adjust, ...patch } } : mm,
      );
      commit(selectedId, { ...cur, masks });
    },
    [selectedId, commit],
  );

  const updateMaskComponentKind = useCallback(
    (index: number, compIndex: number, kind: ComponentKind) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const m = cur.masks[index];
      if (!m || !m.components[compIndex]) return;
      const components = m.components.map((c, i) =>
        i === compIndex ? { ...c, kind } : c,
      );
      const masks = cur.masks.map((mm, i) =>
        i === index ? { ...mm, components } : mm,
      );
      commit(selectedId, { ...cur, masks });
    },
    [selectedId, commit],
  );

  const addComponent = useCallback(
    (index: number, component: MaskComponent) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const m = cur.masks[index];
      if (!m) return;
      const components = [...m.components, component];
      const masks = cur.masks.map((mm, i) =>
        i === index ? { ...mm, components } : mm,
      );
      commit(selectedId, { ...cur, masks });
      useDevelopStore.setState({
        selectedComponentIndex: components.length - 1,
      });
    },
    [selectedId, commit],
  );

  const updateComponent = useCallback(
    (index: number, compIndex: number, patch: Partial<MaskComponent>) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const m = cur.masks[index];
      if (!m || !m.components[compIndex]) return;
      const components = m.components.map((c, i) =>
        i === compIndex ? { ...c, ...patch } : c,
      );
      const masks = cur.masks.map((mm, i) =>
        i === index ? { ...mm, components } : mm,
      );
      commit(selectedId, { ...cur, masks });
    },
    [selectedId, commit],
  );

  const deleteComponent = useCallback(
    (index: number, compIndex: number) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const m = cur.masks[index];
      if (!m || m.components.length <= 1) return;
      const components = m.components.filter((_, i) => i !== compIndex);
      const masks = cur.masks.map((mm, i) =>
        i === index ? { ...mm, components } : mm,
      );
      commit(selectedId, { ...cur, masks });
      const sel = useDevelopStore.getState().selectedComponentIndex;
      useDevelopStore.setState({
        selectedComponentIndex: Math.min(sel, components.length - 1),
      });
    },
    [selectedId, commit],
  );

  const appendStroke = useCallback(
    (index: number, stroke: BrushStroke) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const m = cur.masks[index];
      if (!m) return;
      const ci = m.components.findIndex((c) => c.kind.type === "brush");
      if (ci < 0) return;
      const comp = m.components[ci];
      if (comp.kind.type !== "brush") return;
      const strokes = [...comp.kind.strokes, stroke];
      const components = m.components.map((c, i) =>
        i === ci ? { ...c, kind: { type: "brush" as const, strokes } } : c,
      );
      const masks = cur.masks.map((mm, i) =>
        i === index ? { ...mm, components } : mm,
      );
      commit(selectedId, { ...cur, masks });
    },
    [selectedId, commit],
  );

  // Add an AI (SAM) prompt point to a mask's `ai` component, segment on the backend, and commit the
  // updated points + coverage key. Re-reads params after the await so a concurrent edit isn't
  // clobbered. The commit re-renders; the backend cached the alpha under `hash` before returning, so
  // the render's coverage lookup hits warm.
  const appendAiPoint = useCallback(
    async (index: number, nx: number, ny: number, positive: boolean) => {
      if (selectedId === null) return;
      const m0 = useDevelopStore.getState().params.masks[index];
      if (!m0) return;
      const ci = m0.components.findIndex((c) => c.kind.type === "ai");
      const comp = ci >= 0 ? m0.components[ci] : undefined;
      if (!comp || comp.kind.type !== "ai") return;
      const points = [...comp.kind.points, { x: nx, y: ny, positive }];
      const model = comp.kind.model;
      let hash = comp.kind.hash;
      const setBusy = useDevelopStore.getState().setAiMaskBusy;
      // Drive the visible Stage loader; on first use the encode/download runs here (embedding cache
      // miss). Surface failures instead of swallowing them.
      setBusy(true);
      try {
        hash = (await maskAiPrompt(selectedId, points)).hash;
      } catch (e) {
        log.warn("develop", `AI mask prompt failed: ${String(e)}`);
        useAppStore.getState().setToast(`AI mask failed: ${String(e)}`);
        return;
      } finally {
        setBusy(false);
      }
      const cur = useDevelopStore.getState().params;
      const m = cur.masks[index];
      if (!m || !m.components[ci]) return;
      const components = m.components.map((c, i) =>
        i === ci ? { ...c, kind: { type: "ai" as const, model, points, hash } } : c,
      );
      const masks = cur.masks.map((mm, i) =>
        i === index ? { ...mm, components } : mm,
      );
      commit(selectedId, { ...cur, masks });
    },
    [selectedId, commit],
  );

  const deleteMask = useCallback(
    (index: number) => {
      if (selectedId === null) return;
      const cur = useDevelopStore.getState().params;
      const masks = cur.masks.filter((_, i) => i !== index);
      commit(selectedId, { ...cur, masks });
      const sel = useDevelopStore.getState().selectedMaskIndex;
      const next =
        sel === null || masks.length === 0
          ? null
          : Math.min(sel, masks.length - 1);
      useDevelopStore.setState({ selectedMaskIndex: next });
    },
    [selectedId, commit],
  );

  const resetKeys = useCallback(
    (keys: ScalarParamKey[]) => {
      if (selectedId === null) return;
      const d = freshDefaults();
      const cur = useDevelopStore.getState().params;
      const next = { ...cur };
      for (const k of keys) (next[k] as number) = d[k] as number;
      commit(selectedId, next);
    },
    [selectedId, commit],
  );

  const reset = useCallback(() => {
    if (selectedId === null) return;
    // Make the reset one undoable step (snapshot the pre-reset state).
    useDevelopStore.getState().pushUndo(useDevelopStore.getState().params);
    lastCommitAt.current = 0;
    // Explicit Reset discards the pending edit — defaults are force-written below instead.
    developPersistence.forget(selectedId);
    debouncedRerender.cancel();
    resetParams();
    const p = freshDefaults();
    rerenderCurrent();
    developSetEdit(selectedId, p, undefined, true)
      .then(() => {
        // Reset is the sanctioned way to discard an unreadable stored blob; auto-save resumes.
        useDevelopStore.getState().setEditUnreadable(false);
        return developRegenThumb(selectedId);
      })
      .catch((e) =>
        log.warn("develop", "reset edit failed", {
          imageId: selectedId,
          ...log.errorSummary(e),
        }),
      );
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selectedId, resetParams, debouncedRerender, rerenderCurrent]);

  // Apply a complete params set (from a preset / paste / snapshot restore): commit + persist.
  const applyDevelopParams = useCallback(
    (next: DevelopParams) => {
      if (selectedId === null) return;
      commit(selectedId, next);
    },
    [selectedId, commit],
  );

  // Transient apply for hover-preview: update the store + re-render WITHOUT persisting. The caller
  // restores the prior params on hover-end (also via this, no persist), so the edit on disk is never
  // touched by a hover.
  const previewDevelopParams = useCallback(
    (next: DevelopParams) => {
      useDevelopStore.setState({ params: next });
      if (!useDevelopStore.getState().showBefore) rerenderCurrent();
    },
    [rerenderCurrent],
  );

  // Re-render when the crop tool opens/closes.
  const cropMode = useDevelopStore((s) => s.cropMode);
  useEffect(() => {
    const id = useAppStore.getState().selectedId;
    if (id !== null && !useDevelopStore.getState().showBefore) {
      rerenderCurrent();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [cropMode]);

  return {
    params,
    previewUrl,
    renderFrame,
    renderTick,
    renderError,
    retryRender,
    onParamChange,
    onCurveChange,
    onHslChange,
    onCropChange,
    onColorBalanceChange,
    onChannelMixChange,
    onBorderChange,
    onDenoiseChange,
    resetKeys,
    reset,
    applyDevelopParams,
    previewDevelopParams,
    undo,
    redo,
    revertToOpened,
    addMask,
    updateMask,
    updateMaskAdjust,
    updateMaskComponentKind,
    addComponent,
    updateComponent,
    deleteComponent,
    appendStroke,
    appendAiPoint,
    deleteMask,
  };
}

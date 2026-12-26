import { expect, test } from "@playwright/test";

test("an existing JPEG is reported and the batch continues with a distinct name", async ({ page }) => {
  await page.goto("/");
  await page.waitForSelector("[data-testid=thumb-cell]");
  const result = await page.evaluate(async () => {
    const modulePath = "/src/lib/export.ts";
    const storePath = "/src/store/app.ts";
    const { runExportBatch } = await import(modulePath);
    const { useAppStore } = await import(storePath);
    const w = window as Window & {
      __darkroomExistingExport?: string;
      __darkroomIpcLog: { cmd: string; payload?: { dest?: string } }[];
    };
    w.__darkroomExistingExport = "/out/IMG_1234.jpg";
    const targets = ["IMG_1234.CR3", "img_1234.jpg"].map((filename, id) => ({
      id: id + 1, filename, path: `/src/${filename}`, contentHash: "fixture", captureDate: null, importedAt: 0,
    }));
    await runExportBatch(targets, {
      dir: "/out", template: "{original}", format: "jpeg", quality: 92,
    });
    return {
      toast: useAppStore.getState().toast,
      order: w.__darkroomIpcLog.filter((x) => ["develop_get_edit", "export_image"].includes(x.cmd)).map((x) => x.cmd),
      attempts: w.__darkroomIpcLog.filter((x) => x.cmd === "export_image").map((x) => x.payload?.dest),
    };
  });
  expect(result.order.slice(-4)).toEqual(["develop_get_edit", "develop_get_edit", "export_image", "export_image"]);
  expect(result.attempts).toEqual(["/out/IMG_1234.jpg", "/out/img_1234-1.jpg"]);
  expect(result.toast).toContain("Exported 1, 1 failed");
  expect(result.toast).toContain("IMG_1234.jpg");
  expect(result.toast).toContain("already exists");
});

test("an unreadable edit refuses export before pixels are requested", async ({ page }) => {
  await page.goto("/");
  await page.waitForSelector("[data-testid=thumb-cell]");
  const result = await page.evaluate(async () => {
    const modulePath = "/src/lib/export.ts";
    const storePath = "/src/store/app.ts";
    const { runExportBatch, toExportTarget } = await import(modulePath);
    const { useAppStore } = await import(storePath);
    const w = window as Window & {
      __darkroomEditUnreadable: boolean;
      __darkroomIpcLog: { cmd: string }[];
    };
    w.__darkroomEditUnreadable = true;
    const target = toExportTarget(useAppStore.getState().libraryImages[0]);
    await runExportBatch([target], {
      dir: "/out", template: "{original}", format: "jpeg", quality: 92,
    });
    return {
      toast: useAppStore.getState().toast, name: target.filename,
      attempts: w.__darkroomIpcLog.filter((x) => x.cmd === "export_image").length,
    };
  });
  expect(result.attempts).toBe(0);
  expect(result.toast).toContain(result.name);
  expect(result.toast).toContain("Unreadable edit");
});

test("the session report survives close and lets only the failed target retry", async ({ page }) => {
  await page.goto("/");
  await page.waitForSelector("[data-testid=thumb-cell]");
  const report = await page.evaluate(async () => {
    const modulePath = "/src/lib/export.ts";
    const storePath = "/src/store/app.ts";
    const { runExportBatch } = await import(modulePath);
    const { useAppStore } = await import(storePath);
    const targets = ["a.CR3", "b.CR3", "c.CR3"].map((filename, i) => ({
      id: i + 1, filename, path: `/src/${filename}`, contentHash: "fixture", captureDate: null, importedAt: 0,
    }));
    window.__darkroomExistingExport = "/out/b.jpg";
    const report = await runExportBatch(targets, {
      dir: "/out", template: "{original}", format: "jpeg", quality: 92,
    });
    useAppStore.getState().setExportTargets(targets);
    return report;
  });
  expect(report.map((x: { actual: string | null }) => x.actual)).toEqual(["/out/a.jpg", null, "/out/c.jpg"]);
  await expect(page.getByText("Last export results (3)")).toBeVisible();
  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  await page.evaluate(async () => {
    const path = "/src/store/app.ts";
    const { useAppStore } = await import(path);
    const state = useAppStore.getState();
    state.setExportTargets(state.exportReport.map((r: { target: unknown }) => r.target));
  });
  const button = page.getByRole("button", { name: "Review retry with current edits" });
  await expect(button).toHaveCount(1);
  await button.click();
  const names = await page.evaluate(async () => {
    const path = "/src/store/app.ts";
    const { useAppStore } = await import(path);
    return useAppStore.getState().exportTargets.map((t: { filename: string }) => t.filename);
  });
  expect(names).toEqual(["b.CR3"]);
});

test("Stop cancels active export, retains published results and leaves later batches usable", async ({ page }) => {
  await page.goto("/");
  await page.waitForSelector("[data-testid=thumb-cell]");
  const result = await page.evaluate(async () => {
    const modulePath = "/src/lib/export.ts";
    const { runExportBatch } = await import(modulePath);
    const targets = ["a.CR3", "b.CR3", "c.CR3"].map((filename, i) => ({
      id: i + 1, filename, path: `/src/${filename}`, contentHash: "fixture", captureDate: null, importedAt: 0,
    }));
    const controller = new AbortController();
    const attempts: string[] = [];
    const progress: string[] = [];
    window.__darkroomBeforeExport = async (dest: string) => {
      attempts.push(dest);
      if (dest === "/out/b.jpg") {
        controller.abort();
        controller.abort();
      }
    };
    const opts = { dir: "/out", template: "{original}", format: "jpeg", quality: 92 };
    const report = await runExportBatch(targets, opts, controller.signal,
      (label: string) => progress.push(label));
    const retry = await runExportBatch([targets[2]], opts);
    delete window.__darkroomBeforeExport;
    return {
      outcomes: report.map((r: { status: string }) => r.status),
      first: report[0].actual, attempts, progress, retry: retry[0].actual,
    };
  });
  expect(result.outcomes).toEqual(["written", "cancelled", "not started"]);
  expect(result.first).toBe("/out/a.jpg");
  expect(result.progress[1]).toContain("b.CR3 · 1 complete · 2 remaining");
  expect(result.attempts).toEqual(["/out/a.jpg", "/out/b.jpg", "/out/c.jpg"]);
  expect(result.retry).toBe("/out/c.jpg");
});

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
      id: id + 1, filename, captureDate: null, importedAt: 0,
    }));
    await runExportBatch(targets, {
      dir: "/out", template: "{original}", format: "jpeg", quality: 92,
    });
    return {
      toast: useAppStore.getState().toast,
      attempts: w.__darkroomIpcLog.filter((x) => x.cmd === "export_image").map((x) => x.payload?.dest),
    };
  });
  expect(result.attempts).toEqual(["/out/IMG_1234.jpg", "/out/img_1234-1.jpg"]);
  expect(result.toast).toContain("Exported 1, 1 failed");
  expect(result.toast).toContain("IMG_1234.jpg");
  expect(result.toast).toContain("already exists");
});

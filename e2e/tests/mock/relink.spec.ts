import { expect, test } from "@playwright/test";

test("Locate pins the previously selected path and fingerprint", async ({ page }) => {
  await page.goto("/");
  const cell = page.locator("[data-testid=thumb-cell]").first();
  await cell.click();
  const id = Number(await cell.getAttribute("data-image-id"));
  await page.getByRole("button", { name: "Locate missing original…" }).click();
  const [actual, expected] = await page.evaluate(async (id) => {
    const path = "/src/store/app.ts";
    const { useAppStore } = await import(path);
    const photo = useAppStore.getState().libraryImages.find((row: { id: number }) => row.id === id);
    const request = window.__darkroomIpcLog?.find((item) => item.cmd === "locate_original");
    return [request?.payload, { imageId: id, source: [photo.path, photo.contentHash] }];
  }, id);
  expect(actual).toMatchObject(expected);
  expect(actual.selected).toBeTruthy();
});

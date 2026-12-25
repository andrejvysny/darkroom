import { expect, test } from "@playwright/test";

test("Move requires a second explicit action and cancellation resets the mode", async ({ page }) => {
  await page.goto("/");
  await page.waitForSelector("[data-testid=thumb-cell]");
  const open = async () => {
    await page.getByRole("button", { name: "Import", exact: true }).click();
    await page.getByRole("button", { name: "Select source folder" }).click();
    await expect(page.getByRole("button", { name: /^Reference/ })).toHaveAttribute("aria-pressed", "true");
    await expect(page.getByRole("button", { name: "Import 5 selected" })).toBeEnabled();
  };
  const commits = () => page.evaluate(() =>
    window.__darkroomIpcLog?.filter((x) => x.cmd === "import_commit") ?? []);
  const review = async () => {
    await page.getByRole("button", { name: /^Move…/ }).click();
    await page.getByRole("button", { name: "Review move…" }).click();
    const modal = page.getByRole("alertdialog", { name: "Review move" });
    await expect(modal).toContainText("Move 5 files?");
    await expect(modal).toContainText("/Users/you/Pictures/Darkroom");
    await expect(modal.getByRole("button", { name: "Cancel move" })).toBeFocused();
    expect(await commits()).toEqual([]);
  };
  await open();
  await review();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("button", { name: /^Reference/ })).toHaveAttribute("aria-pressed", "true");
  await review();
  await page.keyboard.press("Escape");
  await open();
  await review();
  await page.getByRole("button", { name: "Move and trash originals" }).click();
  await expect.poll(async () => (await commits()).length).toBe(1);
  expect((await commits())[0].payload).toMatchObject({ mode: "move", dest: "/Users/you/Pictures/Darkroom" });
});

import { test, expect } from "@playwright/test";

// Regression: switching photos mid-edit must not drop the previous photo's save.
//
// The old `useDevelop.ts` debounced persistence through ONE shared timer keyed on nothing, so
// `debouncedPersist(B, …)` cleared the timer that was still holding A's `develop_set_edit`.
// Editing A, switching to B and editing B inside the debounce window therefore loses A's edit
// entirely — nothing else (not even the WAL checkpoint on quit) can recover it, because it never
// left the JavaScript timeout.
//
// Runs against `src/dev/tauriMock.ts` (project `mock`), which records every invocation on
// `window.__darkroomIpcLog`.

const DEBOUNCE_MS = 500;

/** `develop_set_edit` image ids seen so far, in call order. */
async function savedIds(
  page: import("@playwright/test").Page,
): Promise<number[]> {
  return page.evaluate(
    `(window.__darkroomIpcLog ?? [])
       .filter((c) => c.cmd === "develop_set_edit")
       .map((c) => c.payload?.imageId)`,
  );
}

test("editing A then switching to B inside the debounce still persists A", async ({
  page,
}) => {
  // Install before navigation so the app never mixes native and controlled timers. Let startup
  // run normally, then freeze browser time only for the edit/switch sequence below.
  await page.clock.install();
  await page.goto("/");
  await page.waitForSelector("[data-testid=thumb-cell]");

  const ids = await page.evaluate(
    `Array.from(document.querySelectorAll("[data-image-id]"))
       .map((e) => Number(e.getAttribute("data-image-id")))
       .slice(0, 2)`,
  );
  expect(ids.length).toBe(2);
  const [a, b] = ids as number[];

  await page.click(`[data-image-id="${a}"]`);
  await page.click("[data-testid=nav-develop]");
  const exposure = page.locator("[data-testid=slider-exposure]");
  await exposure.waitFor();

  await page.clock.pauseAt((await page.evaluate(() => Date.now())) + 60_000);
  const editTime = await page.evaluate(() => Date.now());

  // Ignore everything the image-open path issued; only the edits below matter.
  await page.evaluate("window.__darkroomIpcLog.length = 0");

  await exposure.click({ position: { x: 140, y: 7 } }); // edit A
  expect(
    await savedIds(page),
    "A must still be pending before switching",
  ).toEqual([]);
  await page.click(`[data-image-id="${b}"]`); // switch before A's save fires
  await exposure.click({ position: { x: 40, y: 7 } }); // edit B

  // Prove the debounce could not expire during these actions, regardless of host/browser load.
  // The switch may explicitly flush A; its timer cannot produce a vacuous pass.
  expect(await page.evaluate(() => Date.now())).toBe(editTime);

  await page.clock.runFor(DEBOUNCE_MS * 4);

  const saved = await savedIds(page);
  expect(
    saved,
    `develop_set_edit image ids: ${JSON.stringify(saved)}`,
  ).toContain(a);
  expect(saved).toContain(b);
});

test("a continuous gesture still persists while it is happening", async ({
  page,
}) => {
  await page.goto("/");
  await page.waitForSelector("[data-testid=thumb-cell]");
  await page.click("[data-testid=thumb-cell]");
  await page.click("[data-testid=nav-develop]");
  const exposure = page.locator("[data-testid=slider-exposure]");
  await exposure.waitFor();
  await page.evaluate("window.__darkroomIpcLog.length = 0");

  // Keep editing for well over MAX_WAIT_MS without ever pausing long enough for the idle debounce.
  const start = Date.now();
  for (let i = 0; Date.now() - start < 2400; i++) {
    await exposure.click({ position: { x: 40 + (i % 12) * 8, y: 7 } });
    await page.waitForTimeout(120); // shorter than the idle debounce, so only max-wait can fire
  }
  const elapsed = Date.now() - start;
  const during = await savedIds(page);

  // Without a max-wait, an eight-second drag would sit entirely unsaved. Two full MAX_WAIT_MS
  // windows elapsed, so two saves must have landed mid-gesture.
  expect(elapsed).toBeGreaterThan(2 * 1000);
  expect(
    during.length,
    `saves during a ${elapsed} ms gesture: ${during.length}`,
  ).toBeGreaterThanOrEqual(2);
});

test("leaving Develop persists the pending edit immediately", async ({
  page,
}) => {
  await page.goto("/");
  await page.waitForSelector("[data-testid=thumb-cell]");
  await page.click("[data-testid=thumb-cell]");
  await page.click("[data-testid=nav-develop]");
  const exposure = page.locator("[data-testid=slider-exposure]");
  await exposure.waitFor();
  await page.evaluate("window.__darkroomIpcLog.length = 0");

  await exposure.click({ position: { x: 120, y: 7 } });
  await page.click("[data-testid=nav-library]"); // unmounts Develop mid-debounce
  await page.waitForSelector("[data-testid=library-search]");
  await page.waitForTimeout(200);

  expect((await savedIds(page)).length).toBeGreaterThan(0);
});

test("the quit barrier's flush request saves and is acknowledged", async ({
  page,
}) => {
  await page.clock.install();
  await page.goto("/");
  await page.waitForSelector("[data-testid=thumb-cell]");
  await page.click("[data-testid=thumb-cell]");
  await page.click("[data-testid=nav-develop]");
  const exposure = page.locator("[data-testid=slider-exposure]");
  await exposure.waitFor();
  await page.clock.pauseAt((await page.evaluate(() => Date.now())) + 60_000);
  await page.evaluate("window.__darkroomIpcLog.length = 0");

  // Edit, then immediately do what ⌘Q does: the backend holds the exit and asks for a flush.
  await exposure.click({ position: { x: 100, y: 7 } });
  expect(await savedIds(page)).toEqual([]);
  await page.evaluate(
    `window.__darkroomEmit("app:flush-edits", { barrierId: 42 })`,
  );
  await page.waitForFunction(
    `(window.__darkroomIpcLog ?? []).some((c) => c.cmd === "develop_flush_ack")`,
  );

  const ack = await page.evaluate(
    `(window.__darkroomIpcLog ?? []).filter((c) => c.cmd === "develop_flush_ack").pop()`,
  );
  const payload = (
    ack as {
      payload?: {
        barrierId?: number;
        ok?: boolean;
        saved?: { imageId: number; revision: number }[];
      };
    }
  ).payload;
  expect(payload?.ok).toBe(true);
  // The ack echoes the barrier and names the committed revision of what it saved.
  expect(payload?.barrierId).toBe(42);
  expect(payload?.saved?.length).toBeGreaterThan(0);
  expect(payload?.saved?.[0].revision).toBeGreaterThan(0);
  expect((await savedIds(page)).length).toBeGreaterThan(0);
});

test("failed quits keep the edit and Retry saves it once after recovery", async ({ page }) => {
  await page.clock.install();
  await page.goto("/");
  await page.getByTestId("thumb-cell").first().click();
  await page.getByTestId("nav-develop").click();
  const exposure = page.getByTestId("slider-exposure");
  await exposure.waitFor();
  await page.clock.pauseAt((await page.evaluate(() => Date.now())) + 60_000);
  await page.evaluate("window.__darkroomRefuseEdits = true; window.__darkroomIpcLog.length = 0");
  await exposure.click({ position: { x: 120, y: 7 } });
  for (const barrierId of [41, 42]) {
    await page.evaluate(`window.__darkroomEmit("app:flush-edits", { barrierId: ${barrierId} })`);
    await expect.poll(() => page.evaluate(
      `window.__darkroomIpcLog.filter(c => c.cmd === "develop_flush_ack").pop()?.payload`,
    )).toMatchObject({ barrierId, ok: false, saved: [] });
  }
  const banner = page.getByTestId("develop-save-error");
  await expect(banner).toContainText("Catalog save failed");
  const [id] = await savedIds(page);
  await expect(banner).toContainText(`#${id}`);
  await page.evaluate("window.__darkroomRefuseEdits = false");
  await banner.getByRole("button", { name: "Retry save" }).click();
  await expect(banner).toBeHidden();
  await page.clock.runFor(4000);
  expect(await savedIds(page)).toEqual([id, id, id]);
});

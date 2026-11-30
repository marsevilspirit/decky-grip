import { expect, test, type Page } from "@playwright/test";

const appId = "1113000";
const guideA = "3414883877";
const guideB = "3414883878";
const action = (page: Page) =>
  page.getByRole("button", { name: "用 Decky AI 整理", exact: true });

// The simulated peer only uses public window events, including synchronous replies.
function installAi() {
  const prefix = "decky-ai:guide:v1:";
  const receive = (event: Event) => {
    const { requestId, taskId } = (event as CustomEvent).detail;
    const kind = event.type.slice(prefix.length);
    const calls = JSON.parse(sessionStorage.getItem(kind) ?? "[]");
    calls.push((event as CustomEvent).detail);
    sessionStorage.setItem(kind, JSON.stringify(calls));
    const result =
      kind === "probe"
        ? { canPrepare: true }
        : kind === "get-status"
          ? JSON.parse(sessionStorage.getItem(taskId) ?? "null")
          : null;
    if (result)
      window.dispatchEvent(
        new CustomEvent(prefix + "reply", {
          detail: { version: 1, ok: true, requestId, result },
        }),
      );
  };
  for (const kind of ["probe", "prepare", "get-status"])
    window.addEventListener(prefix + kind, receive);
  window.addEventListener(
    prefix + "unavailable",
    () => {
      for (const kind of ["probe", "prepare", "get-status"])
        window.removeEventListener(prefix + kind, receive);
    },
    { once: true },
  );
}

type Prepare = {
  version: number;
  requestId: string;
  appId: string;
  guideId: string;
};
const prepares = (page: Page): Promise<Prepare[]> =>
  page.evaluate(() => JSON.parse(sessionStorage.getItem("prepare") ?? "[]"));
const openGuide = async (page: Page, guideId: string) => {
  await page.keyboard.press("F2");
  await page.locator(`[data-grip-guide-choice="${appId}:${guideId}"]`).click();
  await expect(page.locator("[data-fixture-route]")).toHaveAttribute(
    "data-fixture-route",
    guideId,
  );
};
const offlineCheck = "**/fixture/rpc/get_guide_download_status";
const associationCheck = "**/fixture/rpc/get_reader_position";
test.beforeEach(async ({ page }) => {
  await page.route(associationCheck, (route) => {
    const [key] = route.request().postDataJSON().args;
    const associated = [guideA, guideB].some((id) => key === appId + ":" + id);
    return route.fulfill({
      json: associated
        ? {
            scrollTop: 0,
            sectionId: null,
            anchorText: null,
            anchorOffset: 0,
            updatedAt: 1,
          }
        : null,
    });
  });
});

test("standalone reading and updates work, then a late AI plugin appears only for a complete download", async ({
  page,
}) => {
  let complete = false;
  let checks = 0;
  await page.route(offlineCheck, (route) => {
    checks++;
    return route.fulfill({
      json: {
        state: complete ? "complete" : "partial",
        completed: complete ? 2 : 1,
        total: 2,
      },
    });
  });
  await page.clock.install();
  await page.goto("/?scenario=journey");
  await expect(page.getByRole("region", { name: "指南正文" })).toBeVisible();
  await expect(action(page)).toHaveCount(0);
  const update = page.getByRole("button", { name: "更新指南" });
  await Promise.all([
    page.waitForResponse((r) => r.url().endsWith("/fixture/guide/" + guideA)),
    update.click(),
  ]);
  await expect(action(page)).toHaveCount(0);

  await page.clock.fastForward(3_000);
  await page.evaluate(installAi);
  // Simulate installing Decky AI after the first reader probe already timed out.
  await page.clock.fastForward(10_000);
  await expect.poll(() => checks).toBeGreaterThan(0);
  await expect(action(page)).toHaveCount(0);
  complete = true;
  await update.click();
  await expect(action(page)).toBeVisible();
  await expect(page.getByText(/本篇攻略的图文.*所选模型/)).toBeVisible();
  expect(await prepares(page)).toEqual([]);

  await action(page).click();
  await expect.poll(() => prepares(page)).toHaveLength(1);
  const calls = await prepares(page);
  expect(calls).toEqual([
    { version: 1, appId, guideId: guideA, requestId: expect.any(String) },
  ]);
  await page.evaluate(() =>
    window.dispatchEvent(
      new CustomEvent("decky-ai:guide:v1:unavailable", {
        detail: { version: 1 },
      }),
    ),
  );
  await expect(action(page)).toHaveCount(0);
  await expect(update).toBeEnabled();
  await page.evaluate(installAi);
  await page.clock.fastForward(10_000);
  await expect(action(page)).toBeEnabled();
  expect(await prepares(page)).toEqual(calls);
});

test("a late prepare reply belongs to its guide and an earlier ready push is recovered by task ID", async ({
  page,
}) => {
  await page.addInitScript(installAi);
  await page.route(offlineCheck, (route) =>
    route.fulfill({ json: { state: "complete", completed: 1, total: 1 } }),
  );
  await page.goto("/?scenario=journey");
  await expect(action(page)).toBeVisible();
  expect(await prepares(page)).toEqual([]);
  await action(page).click();
  await expect.poll(() => prepares(page)).toHaveLength(1);
  const [request] = await prepares(page);
  await openGuide(page, guideB);
  await expect(action(page)).toBeEnabled();

  const queued = {
    appId,
    guideId: guideA,
    taskId: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    revision: "rev-A",
    state: "queued",
    sequence: 0,
  };
  await page.evaluate(
    ({ queued, request }) => {
      const ready = {
        ...queued,
        state: "ready",
        sequence: 2,
        sceneCount: 7,
        reusedIndex: false,
      };
      sessionStorage.setItem(queued.taskId, JSON.stringify(ready));
      window.dispatchEvent(
        new CustomEvent("decky-ai:guide:v1:status", {
          detail: { version: 1, task: ready },
        }),
      );
      window.dispatchEvent(
        new CustomEvent("decky-ai:guide:v1:reply", {
          detail: {
            version: 1,
            requestId: request.requestId,
            ok: true,
            result: queued,
          },
        }),
      );
    },
    { queued, request },
  );
  await expect(page.getByText(/7 个场景/)).toHaveCount(0);
  await openGuide(page, guideA);
  await expect(page.getByText(/7 个场景/)).toBeVisible();
  await page.evaluate((task) => {
    window.dispatchEvent(
      new CustomEvent("decky-ai:guide:v1:status", {
        detail: {
          version: 1,
          task: { ...task, sequence: 1, state: "running" },
        },
      }),
    );
  }, queued);
  await expect(page.getByText(/7 个场景/)).toBeVisible();
  expect(await prepares(page)).toEqual([request]);
});

test("checks disk again on click and never submits a guide that lost its offline files", async ({
  page,
}) => {
  await page.addInitScript(installAi);
  let state = "complete";
  await page.route(offlineCheck, (route) =>
    route.fulfill({ json: { state, completed: 0, total: 0 } }),
  );
  await page.goto("/?scenario=journey");
  await expect(action(page)).toBeVisible();
  state = "missing";
  await action(page).click();
  await expect(action(page)).toHaveCount(0);
  expect(await prepares(page)).toEqual([]);
  await expect(
    page.getByRole("button", { name: "搜索指南正文" }),
  ).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("region", { name: "指南正文" })).toBeVisible();
  await expect(page.getByRole("button", { name: "更新指南" })).toBeEnabled();
});

test("a complete guide without a saved association with this game stays readable", async ({
  page,
}) => {
  await page.addInitScript(installAi);
  await page.route(offlineCheck, (route) =>
    route.fulfill({ json: { state: "complete", completed: 1, total: 1 } }),
  );
  await page.route(associationCheck, (route) =>
    route.fulfill({ body: "null", contentType: "application/json" }),
  );
  await page.goto("/?scenario=journey");
  await expect(page.getByRole("region", { name: "指南正文" })).toBeVisible();
  await Promise.all([
    page.waitForResponse(
      (r) =>
        r.url().endsWith("/get_reader_position") &&
        r.request().postDataJSON().args[0] === appId + ":" + guideB,
    ),
    openGuide(page, guideB),
  ]);
  await expect(action(page)).toHaveCount(0);
  expect(await prepares(page)).toEqual([]);
});

test("shows the model error and submits a fresh request only when the player retries", async ({
  page,
}) => {
  await page.addInitScript(installAi);
  await page.route(offlineCheck, (route) =>
    route.fulfill({ json: { state: "complete", completed: 0, total: 0 } }),
  );
  await page.goto("/?scenario=journey");
  await action(page).click();
  await expect.poll(() => prepares(page)).toHaveLength(1);
  const [first] = await prepares(page);
  await page.evaluate((request) => {
    const task = {
      appId: request.appId,
      guideId: request.guideId,
      taskId: "ffffffffffffffffffffffffffffffff",
      revision: "r1",
      state: "failed",
      sequence: 2,
      error: { code: "INSUFFICIENT_QUOTA", message: "所选模型暂时没有额度" },
    };
    window.dispatchEvent(
      new CustomEvent("decky-ai:guide:v1:reply", {
        detail: {
          version: 1,
          requestId: request.requestId,
          ok: true,
          result: task,
        },
      }),
    );
  }, first);
  await expect(
    page.getByRole("status").filter({ hasText: "所选模型暂时没有额度" }),
  ).toBeVisible();
  await openGuide(page, guideB);
  await expect(page.getByText(/所选模型暂时没有额度/)).toHaveCount(0);
  await openGuide(page, guideA);
  expect(await prepares(page)).toEqual([first]);
  await action(page).click();
  await expect.poll(() => prepares(page)).toHaveLength(2);
  const [, retry] = await prepares(page);
  expect(retry.guideId).toBe(guideA);
  expect(retry.requestId).not.toBe(first.requestId);
});

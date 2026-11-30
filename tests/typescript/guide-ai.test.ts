// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { GuideAiClient } from "../../src/reader/guide-ai";

const prefix = "decky-ai:guide:v1:";
const guide = { appId: "123", guideId: "heybox-012345abcdef" };
const queued = {
  ...guide,
  taskId: "11111111111111111111111111111111",
  revision: "r1",
  sequence: 0,
  state: "queued",
};
const running = { ...queued, sequence: 1, state: "running" };
const ready = {
  ...queued,
  sequence: 2,
  state: "ready",
  sceneCount: 3,
  reusedIndex: true,
};
const send = (kind: string, detail: object) =>
  window.dispatchEvent(
    new CustomEvent(prefix + kind, { detail: { version: 1, ...detail } }),
  );
const success = (requestId: string, result: unknown) =>
  send("reply", { requestId, ok: true, result });
const failure = (requestId: string, code: string, message = code) =>
  send("reply", { requestId, ok: false, error: { code, message } });

describe("Decky AI v1 reader client", () => {
  let client: GuideAiClient;
  let requests: { kind: string; requestId: string; taskId?: string }[];
  let peer: AbortController;
  let compatible: boolean;
  const last = (kind: string) =>
    requests.filter((r) => r.kind === kind).pop()!.requestId;
  const start = () => {
    client.connect(window);
    client.prepare(guide, 1);
    return last("prepare");
  };

  beforeEach(() => {
    vi.useFakeTimers();
    client = new GuideAiClient(vi.fn(), vi.fn());
    requests = [];
    compatible = true;
    peer = new AbortController();
    for (const kind of ["probe", "get-status", "prepare"]) {
      window.addEventListener(
        prefix + kind,
        (event) => {
          const detail = (event as CustomEvent).detail;
          requests.push({ kind, ...detail });
          if (kind === "probe" && compatible)
            success(detail.requestId, { canPrepare: true });
        },
        { signal: peer.signal },
      );
    }
  });
  afterEach(() => {
    client.disconnect();
    peer.abort();
    vi.useRealTimers();
  });

  it("rejects unsolicited, incompatible and expired capability replies", () => {
    compatible = false;
    client.connect(window);
    const id = last("probe");
    success("other-probe", { canPrepare: true });
    send("response", { requestId: id, ok: true, result: { canPrepare: true } });
    send("reply", {
      requestId: id,
      version: "1",
      ok: true,
      result: { canPrepare: true },
    });
    expect(client.canPrepare()).toBe(false);
    success(id, { canPrepare: "true" });
    expect(client.canPrepare()).toBe(false);
    vi.advanceTimersByTime(10_000);
    const timedOut = last("probe");
    vi.advanceTimersByTime(3_000);
    success(timedOut, { canPrepare: true });
    client.prepare(guide, 1);
    expect(client.canPrepare()).toBe(false);
    expect(requests.every((r) => r.kind === "probe")).toBe(true);
  });

  it("keeps only newer snapshots for the accepted task, game, guide and revision", () => {
    const id = start();
    client.prepare(guide, 1);
    expect(requests.filter((r) => r.kind === "prepare")).toHaveLength(1);
    send("reply", { requestId: id, ok: true, result: queued });
    expect(requests[requests.length - 1]).toMatchObject({
      kind: "get-status",
      taskId: queued.taskId,
    });
    for (const mismatch of [
      { taskId: "other" },
      { appId: "456" },
      { guideId: "9" },
      { revision: "older" },
    ])
      send("status", { task: { ...ready, ...mismatch } });
    expect(client.progress(guide, 1)).toEqual(queued);
    expect(client.progress({ ...guide, appId: "456" }, 1)).toBeNull();
    expect(client.progress(guide, 2)).toBeNull();
    send("status", { task: ready });
    send("status", { task: { ...ready, sceneCount: 99 } });
    success(last("get-status"), running);
    expect(client.progress(guide, 1)).toEqual(ready);
  });

  it.each([
    { ...ready, taskId: "bad-task" },
    { ...ready, sceneCount: 0 },
  ])("rejects an invalid v1 task snapshot", (invalid) => {
    success(start(), invalid);
    expect(client.progress(guide, 1)).toMatchObject({ state: "error" });
  });

  it("lets a player explicitly recheck a ready index", () => {
    const first = start();
    success(first, ready);
    client.prepare(guide, 1);
    expect(requests.filter((r) => r.kind === "prepare")).toHaveLength(2);
    expect(last("prepare")).not.toBe(first);
  });

  it("ignores a status lookup timeout after a newer pushed result", () => {
    success(start(), queued);
    send("status", { task: ready });
    vi.advanceTimersByTime(30_000);
    expect(client.canPrepare()).toBe(true);
    expect(client.progress(guide, 1)).toEqual(ready);
  });

  it("accepts a slow admission and late replies even after its wait expires", () => {
    const request = start();
    vi.advanceTimersByTime(20_000);
    expect(client.progress(guide, 1)?.state).toBe("submitting");
    vi.advanceTimersByTime(60_000);
    expect(client.progress(guide, 1)?.state).toBe("unconfirmed");
    success(request, ready);
    expect(client.progress(guide, 1)).toEqual(ready);
  });

  it("recovers an interrupted admission with the original click ID only on player request", () => {
    const request = start();
    client.disconnect();
    client.connect(window);
    expect(requests.filter((r) => r.kind === "prepare")).toHaveLength(1);
    client.prepare(guide, 1);
    expect(last("prepare")).toBe(request);
    success(request, ready);
    expect(client.progress(guide, 1)).toEqual(ready);
  });

  it("recovers a dropped terminal push and keeps tracking through a lost status reply", () => {
    success(start(), running);
    success(last("get-status"), running);
    vi.advanceTimersByTime(5_000);
    expect(requests.filter((r) => r.kind === "get-status")).toHaveLength(2);
    const unanswered = last("get-status");
    vi.advanceTimersByTime(20_000);
    expect(client.progress(guide, 1)).toEqual(running);
    expect(last("get-status")).not.toBe(unanswered);
    success(last("get-status"), ready);
    expect(client.progress(guide, 1)).toEqual(ready);
    const calls = requests.filter((r) => r.kind !== "probe");
    vi.advanceTimersByTime(60_000);
    expect(requests.filter((r) => r.kind !== "probe")).toEqual(calls);
  });

  it("rechecks an accepted task after a missed heartbeat and page close without sending prepare again", () => {
    success(start(), running);
    success(last("get-status"), running);
    compatible = false;
    vi.advanceTimersByTime(8_000);
    expect(client.canPrepare()).toBe(false);
    client.disconnect();
    const count = requests.length;
    send("status", { task: ready });
    vi.advanceTimersByTime(60_000);
    expect(requests).toHaveLength(count);
    compatible = true;
    client.connect(window);
    client.refresh(guide, 1);
    expect(requests[requests.length - 1]).toMatchObject({
      kind: "get-status",
      taskId: queued.taskId,
    });
    success(last("get-status"), ready);
    expect(client.progress(guide, 1)).toEqual(ready);
    expect(requests.filter((r) => r.kind === "prepare")).toHaveLength(1);
  });

  it.each(["BACKEND_UNAVAILABLE", "PLUGIN_UNLOADED", "unavailable"])(
    "ends pending operations on %s and ignores late replies after reload",
    (code) => {
      const id = start();
      if (code === "unavailable") send("unavailable", {});
      else failure(id, code);
      expect(client.canPrepare()).toBe(false);
      vi.advanceTimersByTime(5_000);
      expect(client.canPrepare()).toBe(true);
      success(id, ready);
      send("status", { task: ready });
      expect(client.progress(guide, 1)).toBeNull();
      expect(requests.filter((r) => r.kind === "prepare")).toHaveLength(1);
    },
  );

  it("retries a failed or forgotten task only on demand, using a fresh request ID", () => {
    const first = start();
    success(first, queued);
    send("status", {
      task: {
        ...queued,
        state: "failed",
        sequence: 2,
        error: { code: "GUIDE_CHANGED", message: "攻略已更新，请重试" },
      },
    });
    expect(client.progress(guide, 1)).toMatchObject({
      state: "failed",
      error: { message: "攻略已更新，请重试" },
    });
    client.prepare(guide, 2);
    const second = last("prepare");
    expect(second).not.toBe(first);
    success(second, {
      ...ready,
      taskId: "22222222222222222222222222222222",
      revision: "r2",
    });
    success(last("get-status"), running);
    expect(client.progress(guide, 2)).toMatchObject({
      state: "ready",
      taskId: "22222222222222222222222222222222",
      reusedIndex: true,
    });
    client.disconnect();
    client.connect(window);
    client.refresh(guide, 2);
    failure(last("get-status"), "TASK_NOT_FOUND");
    expect(client.progress(guide, 2)).toMatchObject({
      state: "error",
      error: { code: "TASK_NOT_FOUND" },
    });
    expect(requests.filter((r) => r.kind === "prepare")).toHaveLength(2);
    client.prepare(guide, 2);
    expect(last("prepare")).not.toBe(second);
  });
});

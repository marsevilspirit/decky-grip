import type { GuideDownloadStatus } from "../backend";
import { makeGuideKey, type GuideIdentity } from "../steam/guide-key";
import type { ReaderPosition } from "./types";

const PREFIX = "decky-ai:guide:v1:";
const PROBE_INTERVAL_MS = 5_000;
const TIMEOUT_MS = { probe: 2_000, prepare: 45_000, "get-status": 10_000 };

interface GuideError {
  code: string;
  message: string;
}

type Task = GuideIdentity & {
  taskId: string;
  revision: string;
  sequence: number;
} & (
    | { state: "queued" | "running" }
    | { state: "ready"; sceneCount: number; reusedIndex: boolean }
    | { state: "failed"; error: GuideError }
  );

export type GuideAiProgress =
  | Task
  | { state: "submitting" | "unconfirmed"; requestId: string }
  | { state: "error"; error: GuideError };

type Reply = { ok: true; result: unknown } | { ok: false; error: GuideError };
type GameModeWindow = Window & typeof globalThis;

function newRequestId(): string {
  return (
    crypto.randomUUID?.() ??
    Array.from(crypto.getRandomValues(new Uint32Array(4)), (word) =>
      word.toString(16).padStart(8, "0"),
    ).join("")
  );
}

export function isPreparingGuide(progress: GuideAiProgress | null) {
  return (
    progress?.state === "submitting" ||
    progress?.state === "queued" ||
    progress?.state === "running"
  );
}

function object(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function isGuideError(value: unknown): value is GuideError {
  return (
    object(value) &&
    typeof value.code === "string" &&
    typeof value.message === "string"
  );
}

function isTask(value: unknown): value is Task {
  if (
    !object(value) ||
    typeof value.taskId !== "string" ||
    !/^[0-9a-f]{32}$/.test(value.taskId) ||
    typeof value.revision !== "string" ||
    !value.revision ||
    typeof value.appId !== "string" ||
    typeof value.guideId !== "string"
  )
    return false;
  switch (value.state) {
    case "queued":
      return value.sequence === 0;
    case "running":
      return value.sequence === 1;
    case "ready":
      return (
        value.sequence === 2 &&
        typeof value.sceneCount === "number" &&
        Number.isSafeInteger(value.sceneCount) &&
        value.sceneCount > 0 &&
        typeof value.reusedIndex === "boolean"
      );
    case "failed":
      return value.sequence === 2 && isGuideError(value.error);
    default:
      return false;
  }
}

function unavailableError(error: GuideError) {
  return (
    error.code === "BACKEND_UNAVAILABLE" || error.code === "PLUGIN_UNLOADED"
  );
}

/** Task IDs survive reader navigation. Window listeners and probes live only on the reader route. */
export class GuideAiClient {
  private target: GameModeWindow | null = null;
  private probeTimer?: ReturnType<typeof setInterval>;
  private probing = false;
  private available = false;
  private readonly listeners = new Set<() => void>();
  private readonly lookups = new Set<string>();
  private readonly pending = new Map<
    string,
    {
      receive: (reply: Reply | null) => void;
      timeout: ReturnType<typeof setTimeout>;
    }
  >();
  private readonly guides = new Map<
    string,
    { fetchedAt: number; progress: GuideAiProgress }
  >();

  constructor(
    private readonly getDownloadStatus: (
      guideId: string,
    ) => Promise<GuideDownloadStatus>,
    private readonly getReaderPosition: (
      guideKey: string,
    ) => Promise<ReaderPosition | null>,
  ) {}

  readonly subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };
  readonly canPrepare = () => this.available;

  async isOffline(identity: GuideIdentity): Promise<boolean> {
    try {
      const [status, position] = await Promise.all([
        this.getDownloadStatus(identity.guideId),
        this.getReaderPosition(makeGuideKey(identity)),
      ]);
      return status.state === "complete" && position != null;
    } catch {
      return false;
    }
  }

  progress(identity: GuideIdentity, fetchedAt: number): GuideAiProgress | null {
    const guide = this.guides.get(makeGuideKey(identity));
    return guide?.fetchedAt === fetchedAt ? guide.progress : null;
  }

  connect(target: GameModeWindow) {
    this.disconnect();
    this.target = target;
    target.addEventListener(PREFIX + "reply", this.onReply);
    target.addEventListener(PREFIX + "status", this.onStatus);
    target.addEventListener(PREFIX + "unavailable", this.onUnavailable);
    this.probeTimer = setInterval(this.probe, PROBE_INTERVAL_MS);
    this.probe();
    return () => this.disconnect();
  }

  disconnect() {
    if (!this.target) return;
    this.target.removeEventListener(PREFIX + "reply", this.onReply);
    this.target.removeEventListener(PREFIX + "status", this.onStatus);
    this.target.removeEventListener(PREFIX + "unavailable", this.onUnavailable);
    clearInterval(this.probeTimer);
    this.target = null;
    this.reset(false);
  }

  prepare(identity: GuideIdentity, fetchedAt: number) {
    const prior = this.progress(identity, fetchedAt);
    if (!this.available || isPreparingGuide(prior)) return;
    const key = makeGuideKey(identity);
    const requestId =
      prior?.state === "unconfirmed" ? prior.requestId : newRequestId();
    const previous = this.guides.get(key)?.progress;
    if (previous && "requestId" in previous) {
      clearTimeout(this.pending.get(previous.requestId)?.timeout);
      this.pending.delete(previous.requestId);
    }
    this.setProgress(key, fetchedAt, { state: "submitting", requestId });
    this.request(
      "prepare",
      { appId: identity.appId, guideId: identity.guideId },
      (reply) => {
        const current = this.progress(identity, fetchedAt);
        if (
          !current ||
          !("requestId" in current) ||
          current.requestId !== requestId
        )
          return;
        if (!reply) {
          this.setProgress(key, fetchedAt, { state: "unconfirmed", requestId });
          return;
        }
        const task = reply.ok ? reply.result : null;
        if (
          isTask(task) &&
          task.appId === identity.appId &&
          task.guideId === identity.guideId
        ) {
          this.setProgress(key, fetchedAt, task);
          // A status push may already have arrived before we knew which task was ours.
          if (task.state === "queued" || task.state === "running")
            this.refresh(identity, fetchedAt);
        } else {
          this.setProgress(key, fetchedAt, {
            state: "error",
            error: reply.ok
              ? {
                  code: "INVALID_RESPONSE",
                  message: "Decky AI 返回的任务与本篇攻略不匹配。",
                }
              : reply.error,
          });
        }
      },
      requestId,
    );
  }

  refresh(identity: GuideIdentity, fetchedAt: number) {
    const prior = this.progress(identity, fetchedAt);
    if (!this.available || !prior || !("taskId" in prior)) return;
    if (this.lookups.has(prior.taskId)) return;
    this.lookups.add(prior.taskId);
    this.request("get-status", { taskId: prior.taskId }, (reply) => {
      this.lookups.delete(prior.taskId);
      // A missing reply does not cancel an accepted job. Keep its ID for the next probe or push.
      if (!reply) return;
      if (reply.ok) {
        if (
          isTask(reply.result) &&
          reply.result.taskId === prior.taskId &&
          reply.result.appId === identity.appId &&
          reply.result.guideId === identity.guideId
        )
          this.updateTask(reply.result);
      } else if (
        reply.error.code === "TASK_NOT_FOUND" &&
        this.progress(identity, fetchedAt) === prior
      ) {
        this.setProgress(makeGuideKey(identity), fetchedAt, {
          state: "error",
          error: reply.error,
        });
      }
    });
  }

  private readonly probe = () => {
    if (this.probing) return;
    this.probing = true;
    this.request("probe", {}, (reply) => {
      this.probing = false;
      if (!(
        reply?.ok &&
        object(reply.result) &&
        reply.result.canPrepare === true
      )) {
        this.reset(reply !== null);
        return;
      }
      if (!this.available) {
        this.available = true;
        this.notify();
      }
      for (const { progress, fetchedAt } of this.guides.values()) {
        if (progress.state === "queued" || progress.state === "running")
          this.refresh(progress, fetchedAt);
      }
    });
  };

  private request(
    kind: "probe" | "prepare" | "get-status",
    fields: Record<string, string>,
    receive: (reply: Reply | null) => void,
    requestId = newRequestId(),
  ) {
    const target = this.target;
    if (!target) return;
    const timeout = setTimeout(() => {
      // A queued admission can still succeed after the UI wait expires.
      if (kind !== "prepare") this.pending.delete(requestId);
      receive(null);
    }, TIMEOUT_MS[kind]);
    this.pending.set(requestId, { receive, timeout });
    target.dispatchEvent(
      new target.CustomEvent(PREFIX + kind, {
        detail: { version: 1, requestId, ...fields },
      }),
    );
  }

  private readonly onReply = (event: Event) => {
    const detail: unknown = (event as CustomEvent).detail;
    if (
      !object(detail) ||
      detail.version !== 1 ||
      typeof detail.requestId !== "string"
    )
      return;
    const request = this.pending.get(detail.requestId);
    if (!request) return;
    let reply: Reply;
    if (detail.ok === true && "result" in detail)
      reply = { ok: true, result: detail.result };
    else if (detail.ok === false && isGuideError(detail.error))
      reply = { ok: false, error: detail.error };
    else return;
    clearTimeout(request.timeout);
    this.pending.delete(detail.requestId);
    if (!reply.ok && unavailableError(reply.error)) this.reset(true);
    else request.receive(reply);
  };

  private readonly onStatus = (event: Event) => {
    const detail: unknown = (event as CustomEvent).detail;
    if (object(detail) && detail.version === 1 && isTask(detail.task))
      this.updateTask(detail.task);
  };

  private updateTask(task: Task) {
    const key = `${task.appId}:${task.guideId}`;
    const entry = this.guides.get(key);
    const prior = entry?.progress;
    if (
      !entry ||
      !prior ||
      !("taskId" in prior) ||
      prior.taskId !== task.taskId ||
      prior.revision !== task.revision ||
      prior.sequence >= task.sequence
    )
      return;
    this.setProgress(key, entry.fetchedAt, task);
  }

  private setProgress(
    key: string,
    fetchedAt: number,
    progress: GuideAiProgress,
  ) {
    if (progress.state === "failed" && unavailableError(progress.error)) {
      this.reset(true);
      return;
    }
    this.guides.set(key, { fetchedAt, progress });
    this.notify();
  }

  private readonly onUnavailable = (event: Event) => {
    if ((event as CustomEvent).detail?.version === 1) this.reset(true);
  };

  private reset(forgetTasks: boolean) {
    for (const request of this.pending.values()) clearTimeout(request.timeout);
    this.pending.clear();
    this.lookups.clear();
    this.probing = false;
    for (const [key, entry] of this.guides) {
      if (forgetTasks) this.guides.delete(key);
      else if (entry.progress.state === "submitting") {
        entry.progress = {
          state: "unconfirmed",
          requestId: entry.progress.requestId,
        };
      }
    }
    this.available = false;
    this.notify();
  }

  private notify() {
    for (const listener of this.listeners) listener();
  }
}

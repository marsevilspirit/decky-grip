import type { CapturedReaderPosition } from "./anchor";
import type { DownloadedGuide, ReaderPosition } from "./types";
import {
  isHeyboxGuideId,
  makeGuideKey,
  type GuideIdentity,
} from "../steam/guide-key";

export interface ReaderSessionBackend {
  getGuidePublication?(guideId: string, appId: string): Promise<string | null>;
  getCachedGuide(guideId: string): Promise<DownloadedGuide | null>;
  getGuide(
    identity: GuideIdentity,
    forceRefresh?: boolean,
  ): Promise<DownloadedGuide>;
  getReaderPosition(guideKey: string): Promise<ReaderPosition | null>;
  saveReaderPosition(
    guideKey: string,
    scrollTop: number,
    sectionId: string | null,
    anchorText: string | null,
    anchorOffset: number,
  ): Promise<ReaderPosition>;
}

export interface ReaderSessionSnapshot {
  guide: DownloadedGuide;
  position: ReaderPosition | null;
  positionWarning: string | null;
}

export interface ReaderSessionLoadOptions {
  forceRefresh?: boolean;
}

export function retainGuideForStaleRefresh(
  existing: ReaderSessionSnapshot | null,
  refreshed: ReaderSessionSnapshot,
  forceRefresh: boolean,
): ReaderSessionSnapshot {
  if (
    !forceRefresh ||
    !refreshed.guide.stale ||
    !existing ||
    existing.guide.guideId !== refreshed.guide.guideId ||
    existing.guide.publicationId !== refreshed.guide.publicationId
  ) {
    return refreshed;
  }
  return { ...refreshed, guide: existing.guide };
}

interface ActiveLoad {
  forceRefresh: boolean;
  promise: Promise<ReaderSessionSnapshot>;
}

interface ActivePreload {
  promise: Promise<ReaderSessionSnapshot | null>;
  token: object;
}

interface StagedHandoff {
  position: CapturedReaderPosition;
  token: object;
}

interface PositionSaveState {
  confirmed: ReaderPosition | null;
  generation: number;
  latestToken: object;
  pending: number;
}

const STAGED_POSITION_UPDATED_AT = 0;
const MAX_RETAINED_SESSIONS = 2;

interface PositionLoadResult {
  position: ReaderPosition | null;
  warning: string | null;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function stagedReaderPosition(
  position: CapturedReaderPosition,
): ReaderPosition {
  return { ...position, updatedAt: STAGED_POSITION_UPDATED_AT };
}

/**
 * Keeps reader data alive for the lifetime of a loaded plugin instance.
 * Consumers should create one cache beside the plugin controller and pass it to
 * every reader route mount.
 */
export class ReaderSessionCache {
  private readonly snapshots = new Map<string, ReaderSessionSnapshot>();
  private readonly opens = new Map<string, ActiveLoad>();
  private readonly activeLoads = new Map<string, ActiveLoad>();
  private readonly activePreloads = new Map<string, ActivePreload>();
  private readonly stagedHandoffs = new Map<string, StagedHandoff>();
  private readonly stagedSaves = new Map<string, Promise<void>>();
  private readonly positionOperations = new Map<string, Promise<void>>();
  private readonly positionSaveStates = new Map<string, PositionSaveState>();
  private accessOperation: Promise<void> = Promise.resolve();
  private generation = 0;
  private contentGeneration = 0;

  constructor(
    private readonly backend: ReaderSessionBackend,
    private readonly onStagedSaveError: (error: unknown) => void = () => {},
  ) {}

  acceptOfflineGuide(guide: DownloadedGuide): void {
    // In-flight preloads must not put the previous body back after publication.
    this.contentGeneration += 1;
    for (const [key, snapshot] of this.snapshots) {
      if (snapshot.guide.guideId === guide.guideId)
        this.snapshots.set(key, { ...snapshot, guide });
    }
  }

  peek(identity: GuideIdentity): ReaderSessionSnapshot | null {
    const guideKey = makeGuideKey(identity);
    const snapshot = this.snapshots.get(guideKey) ?? null;
    if (snapshot) {
      this.rememberSnapshot(guideKey, snapshot);
    }
    return snapshot;
  }

  /** A Heybox document needs a current edition check before it can be displayed. */
  peekForOpen(identity: GuideIdentity): ReaderSessionSnapshot | null {
    return isHeyboxGuideId(identity.guideId) ? null : this.peek(identity);
  }

  load(
    identity: GuideIdentity,
    options: ReaderSessionLoadOptions = {},
  ): Promise<ReaderSessionSnapshot> {
    if (isHeyboxGuideId(identity.guideId))
      return this.openHeybox(identity, options);
    return this.loadSession(identity, options);
  }

  private async publication(identity: GuideIdentity): Promise<string | null> {
    if (!this.backend.getGuidePublication)
      throw new Error("无法确认当前离线版本");
    return this.backend.getGuidePublication(identity.guideId, identity.appId);
  }

  // A later navigation starts a new observation. An old page may only release its own one.
  invalidateOpen(
    identity: GuideIdentity,
    owner?: Promise<ReaderSessionSnapshot>,
  ): void {
    const key = makeGuideKey(identity);
    if (!owner || this.opens.get(key)?.promise === owner)
      this.opens.delete(key);
  }

  private openHeybox(
    identity: GuideIdentity,
    options: ReaderSessionLoadOptions,
  ): Promise<ReaderSessionSnapshot> {
    const key = makeGuideKey(identity);
    const forceRefresh = options.forceRefresh ?? false;
    const active = this.opens.get(key);
    if (active && (!forceRefresh || active.forceRefresh)) return active.promise;

    this.activePreloads.delete(key);
    const currentPublication = async () => {
      const id = await this.publication(identity);
      if (this.opens.get(key)?.promise !== promise)
        throw new Error("打开请求已过期");
      return id;
    };
    const read = async () => {
      const cached = this.snapshots.get(key);
      if (cached && !forceRefresh) {
        const id = await currentPublication();
        const current = this.snapshots.get(key);
        if (current && (current.guide.publicationId ?? null) === id)
          return this.reuseSnapshot(key, current);
        if (cached.guide.publicationId && id === null)
          throw new Error("指南发布版本已撤回");
      }

      const loaded = await this.loadSession(identity, options, true);
      const id = await currentPublication();
      if (
        (loaded.guide.publicationId ?? null) !== id ||
        this.snapshots.get(key)?.guide !== loaded.guide
      )
        throw new Error("指南版本已变化，请重新打开");
      return loaded;
    };
    const promise = read().finally(() =>
      this.invalidateOpen(identity, promise),
    );
    this.opens.set(key, { forceRefresh, promise });
    return promise;
  }

  private reuseSnapshot(
    key: string,
    snapshot: ReaderSessionSnapshot,
  ): ReaderSessionSnapshot {
    this.rememberSnapshot(key, snapshot);
    const staged = this.stagedHandoffs.get(key);
    if (staged && snapshot.positionWarning === null)
      this.persistStagedHandoff(key, staged, this.generation);
    return snapshot;
  }

  private loadSession(
    identity: GuideIdentity,
    options: ReaderSessionLoadOptions,
    reloadBody = false,
  ): Promise<ReaderSessionSnapshot> {
    const guideKey = makeGuideKey(identity);
    // A foreground request permanently revokes the write token of any older
    // preload, even if its newer snapshot is later evicted by the LRU.
    this.activePreloads.delete(guideKey);
    const forceRefresh = options.forceRefresh ?? false;
    const cached = this.snapshots.get(guideKey);
    if (cached && !forceRefresh && !reloadBody)
      return Promise.resolve(this.reuseSnapshot(guideKey, cached));

    const active = this.activeLoads.get(guideKey);
    if (active) {
      if (!forceRefresh || active.forceRefresh) {
        return active.promise;
      }
      return active.promise.then(
        () => this.loadSession(identity, { forceRefresh: true }),
        () => this.loadSession(identity, { forceRefresh: true }),
      );
    }

    const generation = this.generation;
    const record = {} as ActiveLoad;
    const promise = this.fetch(
      identity,
      guideKey,
      forceRefresh,
      generation,
    ).finally(() => {
      if (this.activeLoads.get(guideKey) === record) {
        this.activeLoads.delete(guideKey);
      }
    });
    record.forceRefresh = forceRefresh;
    record.promise = promise;
    this.activeLoads.set(guideKey, record);
    return promise;
  }

  preload(identity: GuideIdentity): Promise<ReaderSessionSnapshot | null> {
    const result = this.preloadSession(identity);
    if (!isHeyboxGuideId(identity.guideId)) return result;
    const generation = this.generation;
    return result.then(async (snapshot) => {
      if (!snapshot) return null;
      const id = await this.publication(identity);
      return generation === this.generation &&
        id === (snapshot.guide.publicationId ?? null)
        ? snapshot
        : null;
    });
  }

  private preloadSession(
    identity: GuideIdentity,
  ): Promise<ReaderSessionSnapshot | null> {
    const guideKey = makeGuideKey(identity);
    const cached = this.snapshots.get(guideKey);
    if (cached) {
      this.rememberSnapshot(guideKey, cached);
      return Promise.resolve(cached);
    }

    // Foreground loads always win. A preload may join one, but load() never
    // waits for an active preload before starting its foreground request.
    const activeLoad = this.activeLoads.get(guideKey);
    if (activeLoad) {
      return activeLoad.promise;
    }
    const activePreload = this.activePreloads.get(guideKey);
    if (activePreload) {
      return activePreload.promise;
    }

    const generation = this.generation;
    const record = { token: {} } as ActivePreload;
    const promise = this.fetchCached(
      identity,
      guideKey,
      generation,
      record.token,
    ).finally(() => {
      if (this.activePreloads.get(guideKey) === record) {
        this.activePreloads.delete(guideKey);
      }
    });
    record.promise = promise;
    this.activePreloads.set(guideKey, record);
    return promise;
  }

  stageHandoff(
    identity: GuideIdentity,
    position: CapturedReaderPosition,
  ): void {
    const guideKey = makeGuideKey(identity);
    const cached = this.snapshots.get(guideKey);
    if (
      this.positionSaveStates.has(guideKey) ||
      (cached?.position &&
        cached.position.updatedAt !== STAGED_POSITION_UPDATED_AT)
    ) {
      return;
    }

    const staged: StagedHandoff = {
      position: { ...position },
      token: {},
    };
    this.stagedHandoffs.set(guideKey, staged);
    if (cached) {
      const next = {
        guide: cached.guide,
        position: stagedReaderPosition(staged.position),
        positionWarning: cached.positionWarning,
      };
      this.rememberSnapshot(guideKey, next);
      if (cached.positionWarning === null) {
        this.persistStagedHandoff(guideKey, staged, this.generation);
      }
    }
  }

  savePosition(
    identity: GuideIdentity,
    position: CapturedReaderPosition,
  ): Promise<ReaderPosition> {
    return this.queuePositionSave(identity, position);
  }

  rememberAccess(
    identity: GuideIdentity,
    position: CapturedReaderPosition | null,
  ): Promise<ReaderPosition> {
    const guideKey = makeGuideKey(identity);
    const cachedPosition = this.snapshots.get(guideKey)?.position;
    const saved = this.queuePositionSave(
      identity,
      cachedPosition ??
        position ?? {
          scrollTop: 0,
          sectionId: null,
          anchorText: null,
          anchorOffset: 0,
        },
      this.accessOperation,
      !cachedPosition,
    );
    this.accessOperation = saved.then(
      () => undefined,
      () => undefined,
    );
    return saved;
  }

  private queuePositionSave(
    identity: GuideIdentity,
    position: CapturedReaderPosition,
    before?: Promise<void>,
    readStoredPosition = false,
  ): Promise<ReaderPosition> {
    const guideKey = makeGuideKey(identity);
    const generation = this.generation;
    this.stagedHandoffs.delete(guideKey);
    let state = this.positionSaveStates.get(guideKey);
    if (!state || state.generation !== generation) {
      const cachedPosition = this.snapshots.get(guideKey)?.position ?? null;
      state = {
        confirmed:
          cachedPosition?.updatedAt === STAGED_POSITION_UPDATED_AT
            ? null
            : cachedPosition,
        generation,
        latestToken: {},
        pending: 0,
      };
      this.positionSaveStates.set(guideKey, state);
    }
    const token = {};
    state.latestToken = token;
    state.pending += 1;
    const optimisticPosition = stagedReaderPosition(position);
    const cached = this.snapshots.get(guideKey);
    if (cached && !readStoredPosition) {
      this.rememberSnapshot(guideKey, {
        ...cached,
        position: optimisticPosition,
      });
    }
    return this.enqueuePositionOperation(guideKey, async () => {
      if (before) {
        await before;
      }
      if (readStoredPosition) {
        // Resolve cold-cache access inside the save queue so it cannot replay
        // an old bookmark over a scroll saved while a download was finishing.
        const stored = await this.backend.getReaderPosition(guideKey);
        state.confirmed = stored;
        position = stored ?? position;
      }
      return this.persistPosition(
        guideKey,
        position,
        optimisticPosition,
        state,
        token,
      );
    }).finally(() => {
      state.pending -= 1;
      if (
        state.pending === 0 &&
        this.positionSaveStates.get(guideKey) === state
      ) {
        this.positionSaveStates.delete(guideKey);
      }
    });
  }

  private async persistPosition(
    guideKey: string,
    position: CapturedReaderPosition,
    optimisticPosition: ReaderPosition,
    state: PositionSaveState,
    token: object,
  ): Promise<ReaderPosition> {
    try {
      const saved = await this.backend.saveReaderPosition(
        guideKey,
        position.scrollTop,
        position.sectionId,
        position.anchorText,
        position.anchorOffset,
      );
      if (
        state.generation === this.generation &&
        this.positionSaveStates.get(guideKey) === state
      ) {
        state.confirmed = saved;
        const cached = this.snapshots.get(guideKey);
        if (cached && state.latestToken === token) {
          this.rememberSnapshot(guideKey, {
            ...cached,
            position: saved,
            positionWarning: null,
          });
        }
      }
      return saved;
    } catch (error: unknown) {
      if (
        state.generation === this.generation &&
        this.positionSaveStates.get(guideKey) === state &&
        state.latestToken === token
      ) {
        const cached = this.snapshots.get(guideKey);
        if (cached?.position === optimisticPosition) {
          this.rememberSnapshot(guideKey, {
            ...cached,
            position: state.confirmed,
          });
        }
      }
      throw error;
    }
  }

  private enqueuePositionOperation<T>(
    guideKey: string,
    operation: () => Promise<T>,
  ): Promise<T> {
    const previous = this.positionOperations.get(guideKey);
    const pending = previous ? previous.then(operation) : operation();
    const settled = pending.then(
      () => undefined,
      () => undefined,
    );
    this.positionOperations.set(guideKey, settled);
    void settled.then(() => {
      if (this.positionOperations.get(guideKey) === settled) {
        this.positionOperations.delete(guideKey);
      }
    });
    return pending;
  }

  async retryPosition(identity: GuideIdentity): Promise<ReaderSessionSnapshot> {
    const guideKey = makeGuideKey(identity);
    const existing = this.snapshots.get(guideKey);
    if (!existing) {
      return this.load(identity);
    }
    const generation = this.generation;
    const previousPosition = existing.position;
    const positionResult = await this.loadPosition(guideKey);
    const current = this.snapshots.get(guideKey) ?? existing;
    const positionChanged = current.position !== previousPosition;
    const staged = this.stagedHandoffs.get(guideKey);
    const adoptedHandoff =
      !positionChanged &&
      positionResult.position === null &&
      positionResult.warning === null
        ? staged
        : undefined;
    const snapshot: ReaderSessionSnapshot = {
      ...current,
      position: positionChanged
        ? current.position
        : positionResult.warning !== null
          ? current.position
          : adoptedHandoff
            ? stagedReaderPosition(adoptedHandoff.position)
            : positionResult.position,
      positionWarning: positionChanged
        ? current.positionWarning
        : positionResult.warning,
    };
    if (generation === this.generation) {
      this.rememberSnapshot(guideKey, snapshot);
      if (adoptedHandoff) {
        this.persistStagedHandoff(guideKey, adoptedHandoff, generation);
      }
    }
    return isHeyboxGuideId(identity.guideId) ? this.load(identity) : snapshot;
  }

  clear(): void {
    this.generation += 1;
    this.snapshots.clear();
    this.opens.clear();
    this.activeLoads.clear();
    this.activePreloads.clear();
    this.stagedHandoffs.clear();
    this.stagedSaves.clear();
    this.positionSaveStates.clear();
  }

  private async fetch(
    identity: GuideIdentity,
    guideKey: string,
    forceRefresh: boolean,
    generation: number,
  ): Promise<ReaderSessionSnapshot> {
    const contentGeneration = this.contentGeneration;
    const previousPosition = this.snapshots.get(guideKey)?.position ?? null;
    const [guide, positionResult] = await Promise.all([
      this.backend.getGuide(identity, forceRefresh),
      this.loadPosition(guideKey),
    ]);
    if (!forceRefresh && contentGeneration !== this.contentGeneration)
      return this.fetch(identity, guideKey, false, generation);
    const backendPosition = positionResult.position;
    const currentSnapshot = this.snapshots.get(guideKey) ?? null;
    const positionChanged =
      currentSnapshot !== null && currentSnapshot.position !== previousPosition;
    const staged = this.stagedHandoffs.get(guideKey);
    const adoptedHandoff =
      !positionChanged && backendPosition === null ? staged : undefined;
    const snapshot = {
      guide,
      position: positionChanged
        ? (currentSnapshot?.position ?? null)
        : positionResult.warning !== null
          ? (currentSnapshot?.position ??
            previousPosition ??
            (adoptedHandoff
              ? stagedReaderPosition(adoptedHandoff.position)
              : null))
          : adoptedHandoff
            ? stagedReaderPosition(adoptedHandoff.position)
            : backendPosition,
      positionWarning: positionChanged
        ? (currentSnapshot?.positionWarning ?? null)
        : positionResult.warning,
    };

    if (generation === this.generation) {
      if (!positionChanged && backendPosition !== null && staged) {
        this.stagedHandoffs.delete(guideKey);
      }
      this.rememberSnapshot(guideKey, snapshot);
      if (adoptedHandoff && positionResult.warning === null) {
        this.persistStagedHandoff(guideKey, adoptedHandoff, generation);
      }
    }
    return snapshot;
  }

  private async fetchCached(
    identity: GuideIdentity,
    guideKey: string,
    generation: number,
    token: object,
  ): Promise<ReaderSessionSnapshot | null> {
    const contentGeneration = this.contentGeneration;
    const guide = await this.backend.getCachedGuide(identity.guideId);
    if (guide === null) {
      return null;
    }
    const positionResult = await this.loadPosition(guideKey);
    if (contentGeneration !== this.contentGeneration)
      return this.snapshots.get(guideKey) ?? null;
    const backendPosition = positionResult.position;
    const previousPosition = this.snapshots.get(guideKey)?.position ?? null;
    const staged = this.stagedHandoffs.get(guideKey);
    const adoptedHandoff = backendPosition === null ? staged : undefined;
    const snapshot = {
      guide,
      position:
        positionResult.warning !== null
          ? (previousPosition ??
            (adoptedHandoff
              ? stagedReaderPosition(adoptedHandoff.position)
              : null))
          : adoptedHandoff
            ? stagedReaderPosition(adoptedHandoff.position)
            : backendPosition,
      positionWarning: positionResult.warning,
    };

    if (generation === this.generation) {
      const foregroundSnapshot = this.snapshots.get(guideKey);
      if (foregroundSnapshot) {
        this.rememberSnapshot(guideKey, foregroundSnapshot);
        return foregroundSnapshot;
      }
      if (this.activePreloads.get(guideKey)?.token !== token) {
        return snapshot;
      }
      if (backendPosition !== null && staged) {
        this.stagedHandoffs.delete(guideKey);
      }
      this.rememberSnapshot(guideKey, snapshot);
      // Preloading remains read-only. A later foreground load will persist an
      // adopted handoff through the normal cached-snapshot path.
    }
    return snapshot;
  }

  private persistStagedHandoff(
    guideKey: string,
    staged: StagedHandoff,
    generation: number,
  ): void {
    if (this.stagedSaves.has(guideKey)) {
      return;
    }

    const { position } = staged;
    let operation: Promise<void>;
    operation = this.enqueuePositionOperation(guideKey, async () => {
      if (
        generation !== this.generation ||
        this.stagedHandoffs.get(guideKey)?.token !== staged.token
      ) {
        return;
      }
      const saved = await this.backend.saveReaderPosition(
        guideKey,
        position.scrollTop,
        position.sectionId,
        position.anchorText,
        position.anchorOffset,
      );
      const saveState = this.positionSaveStates.get(guideKey);
      if (saveState?.generation === generation) {
        saveState.confirmed = saved;
      }
      if (
        generation !== this.generation ||
        this.stagedHandoffs.get(guideKey)?.token !== staged.token
      ) {
        return;
      }
      this.stagedHandoffs.delete(guideKey);
      const cached = this.snapshots.get(guideKey);
      if (cached) {
        this.rememberSnapshot(guideKey, {
          ...cached,
          position: saved,
          positionWarning: null,
        });
      }
    })
      .catch((error: unknown) => {
        if (
          generation === this.generation &&
          this.stagedHandoffs.get(guideKey)?.token === staged.token
        ) {
          this.onStagedSaveError(error);
        }
      })
      .finally(() => {
        if (this.stagedSaves.get(guideKey) === operation) {
          this.stagedSaves.delete(guideKey);
          const latest = this.stagedHandoffs.get(guideKey);
          if (
            generation === this.generation &&
            latest &&
            latest.token !== staged.token
          ) {
            this.persistStagedHandoff(guideKey, latest, generation);
          }
        }
      });
    this.stagedSaves.set(guideKey, operation);
  }

  private rememberSnapshot(
    guideKey: string,
    snapshot: ReaderSessionSnapshot,
  ): void {
    this.snapshots.delete(guideKey);
    this.snapshots.set(guideKey, snapshot);
    while (this.snapshots.size > MAX_RETAINED_SESSIONS) {
      const oldestKey = this.snapshots.keys().next().value;
      if (oldestKey === undefined) {
        return;
      }
      this.snapshots.delete(oldestKey);
    }
  }

  private async loadPosition(guideKey: string): Promise<PositionLoadResult> {
    return this.enqueuePositionOperation(guideKey, async () => {
      try {
        const position = await this.backend.getReaderPosition(guideKey);
        const saveState = this.positionSaveStates.get(guideKey);
        if (saveState?.generation === this.generation) {
          saveState.confirmed = position;
        }
        return { position, warning: null };
      } catch (error: unknown) {
        return {
          position: null,
          warning: `阅读位置加载失败，正文仍可使用：${errorMessage(error)}`,
        };
      }
    });
  }
}

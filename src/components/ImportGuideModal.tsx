import {
  DialogButton as Button,
  DialogBody,
  DialogBodyText,
  DialogControlsSection,
  DialogFooter,
  DialogHeader,
  DropdownItem,
  ModalRoot,
  ProgressBar,
  TextField,
} from "@decky/ui";
import { useEffect, useRef, useState, useSyncExternalStore } from "react";

import { parseHeyboxUrl } from "../import/heybox";
import type { GuideDownloadTasks } from "../reader/download";
import { makeGuideKey, type GuideIdentity } from "../steam/guide-key";
import { BusyLabel } from "./BusyLabel";
import { PhoneImport } from "./PhoneImport";

export interface ImportGame {
  data: string;
  label: string;
}

export interface ImportGuideDraft {
  text: string;
  game: ImportGame | null;
  identity: GuideIdentity | null;
}

type OfflineLinkState =
  { state: "complete" } | { state: "missing"; reimportPublicationId: string };

export function ImportGuideModal({
  games,
  downloads,
  offlineLink,
  initialDraft,
  onDraftChange,
  onOpen,
  closeModal,
}: {
  games: ImportGame[];
  downloads: GuideDownloadTasks;
  offlineLink?: {
    check: (identity: GuideIdentity) => Promise<OfflineLinkState | null>;
    link: (
      identity: GuideIdentity,
      reimportPublicationId?: string,
    ) => Promise<void>;
  };
  initialDraft?: ImportGuideDraft;
  onDraftChange?: (draft: ImportGuideDraft) => void;
  onOpen: (identity: GuideIdentity) => Promise<void>;
  closeModal?: () => void;
}) {
  const [draft, setDraft] = useState<ImportGuideDraft>(() => ({
    text: initialDraft?.text ?? "",
    game: initialDraft?.game ?? games[0] ?? null,
    identity: initialDraft?.identity ?? null,
  }));
  const draftRef = useRef(draft);
  const { text, game, identity } = draft;
  const appId = game?.data ?? "";
  const gameOptions =
    game && !games.some((candidate) => candidate.data === game.data)
      ? [game, ...games]
      : games;
  const [error, setError] = useState<string | null>(null);
  const [opening, setOpening] = useState(false);
  const mounted = useRef(true);
  const openingRef = useRef(false);
  const starting = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const task = useSyncExternalStore(downloads.subscribe, () =>
    identity ? downloads.getSnapshot(identity.guideId) : null,
  );
  const busy = task?.phase === "downloading" || task?.phase === "canceling";
  const locked = busy || opening;
  const [offline, setOffline] = useState<
    | ((OfflineLinkState | { state: "unknown" }) & { guide: GuideIdentity })
    | null
  >(null);
  const [confirmedRecovery, setConfirmedRecovery] = useState<string | null>(
    null,
  );
  const [checkVersion, setCheckVersion] = useState(0);
  let localGuideId: string | undefined;
  try {
    localGuideId = parseHeyboxUrl(text).guideId;
  } catch {
    // An incomplete share link is normal while typing.
  }
  useEffect(() => {
    let current = true;
    setOffline(null);
    if (appId && localGuideId && offlineLink) {
      const selected = { appId, guideId: localGuideId };
      void offlineLink
        .check(selected)
        .catch(() => null)
        .then((available) => {
          if (current)
            setOffline({
              guide: selected,
              ...(available ?? { state: "unknown" }),
            });
        });
    }
    return () => {
      current = false;
    };
  }, [appId, localGuideId, offlineLink, task?.phase, checkVersion]);
  const selectedOffline =
    offline?.guide.appId === appId && offline.guide.guideId === localGuideId
      ? offline
      : null;
  const recovery =
    selectedOffline?.state === "missing" ? selectedOffline : null;
  const checkingOffline = !!offlineLink && !!localGuideId && !selectedOffline;
  const needsRecoveryLink =
    recovery !== null && confirmedRecovery !== recovery.reimportPublicationId;
  const readTarget =
    selectedOffline?.state === "complete"
      ? selectedOffline.guide
      : !offlineLink && task?.phase === "complete"
        ? identity
        : null;
  const progress = task?.progress;
  const updateDraft = (change: Partial<ImportGuideDraft>) => {
    if (change.text !== undefined || change.game !== undefined)
      setConfirmedRecovery(null);
    const next = { ...draftRef.current, ...change };
    draftRef.current = next;
    setDraft(next);
    // Save on edits, not on close: Steam may dismiss the modal through its native return path.
    onDraftChange?.(next);
    setError(null);
  };
  const changeLink = (link: string) => {
    if (starting.current || openingRef.current || busy) return;
    updateDraft({ text: link, identity: null });
  };
  const start = () => {
    if (
      starting.current ||
      openingRef.current ||
      busy ||
      checkingOffline ||
      needsRecoveryLink
    )
      return;
    try {
      const parsed = parseHeyboxUrl(text);
      const next = { appId, guideId: parsed.guideId };
      makeGuideKey(next);
      const existing = downloads.getSnapshot(next.guideId);
      if (
        existing?.phase === "downloading" ||
        existing?.phase === "canceling"
      ) {
        throw new Error("这篇攻略正在后台导入，请等待完成后再为所选游戏导入");
      }
      updateDraft({ identity: next });
      starting.current = true;
      void downloads.start(next, true).finally(() => {
        starting.current = false;
      });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    }
  };
  const runModalAction = async (action: () => Promise<void>) => {
    if (openingRef.current) return;
    openingRef.current = true;
    setOpening(true);
    setError(null);
    try {
      await action();
    } catch (cause) {
      if (mounted.current) {
        setError(cause instanceof Error ? cause.message : String(cause));
        setCheckVersion((version) => version + 1);
      }
    } finally {
      openingRef.current = false;
      if (mounted.current) setOpening(false);
    }
  };
  const linkForRecovery = () => {
    if (!offlineLink || !recovery || starting.current || busy) return;
    void runModalAction(async () => {
      await offlineLink.link(recovery.guide, recovery.reimportPublicationId);
      if (mounted.current) {
        updateDraft({ identity: null });
        setConfirmedRecovery(recovery.reimportPublicationId);
      }
    });
  };
  const open = () => {
    if (!readTarget || starting.current || busy) return;
    void runModalAction(async () => {
      if (offlineLink) await offlineLink.link(readTarget);
      if (!mounted.current) return;
      await onOpen(readTarget);
      if (mounted.current) closeModal?.();
    });
  };
  return (
    <ModalRoot closeModal={closeModal} onCancel={closeModal}>
      <DialogHeader>导入小黑盒攻略</DialogHeader>
      <DialogBody>
        <DialogBodyText>
          粘贴公开文章的分享链接或分享文字，确认所属游戏后保存。无需登录小黑盒。
        </DialogBodyText>
        <DialogControlsSection>
          <TextField
            label="分享链接"
            value={text}
            disabled={locked}
            onChange={(event) => changeLink(event.target.value)}
          />
          <PhoneImport disabled={locked} onLink={changeLink} />
          {gameOptions.length ? (
            <DropdownItem
              label="保存到游戏"
              selectedOption={appId}
              rgOptions={gameOptions}
              disabled={locked}
              onChange={(option) => {
                if (starting.current || openingRef.current || busy) return;
                const next = gameOptions.find(
                  (candidate) => candidate.data === String(option.data),
                );
                if (next) updateDraft({ game: next, identity: null });
              }}
            />
          ) : (
            <DialogBodyText>
              <div role="alert">
                请先在 Steam 中打开目标游戏的库页面，再来导入。
              </div>
            </DialogBodyText>
          )}
        </DialogControlsSection>
        <DialogBodyText>
          导入时临时加载网页，正文和全部图片保存后才算完成。关闭此窗口不取消下载。
        </DialogBodyText>
        <DialogBodyText>
          <div role="status" aria-live="polite">
            {busy && (
              <BusyLabel>
                {task.phase === "canceling"
                  ? "正在取消…"
                  : !progress
                    ? "正在渲染文章、收集完整图片…"
                    : progress.publishing
                      ? "正在保存完整离线版本…"
                      : progress.total === 0
                        ? "正文已就绪，无需下载图片…"
                        : `正在下载图片 ${progress.completed}/${progress.total}`}
              </BusyLabel>
            )}
            {recovery &&
              !needsRecoveryLink &&
              !busy &&
              `已关联到${game?.label}。请保存完整图文以重新下载。`}
            {readTarget &&
              task?.phase === "complete" &&
              "正文和图片已完整保存。在游戏内按 Y 即可切换到这篇攻略。"}
            {task?.phase === "canceled" && "已取消，原有离线版本保留。"}
          </div>
        </DialogBodyText>
        {task?.phase === "downloading" && progress && progress.total > 0 && (
          <div role="group" aria-label="图片下载进度">
            <ProgressBar
              nProgress={(progress.completed / progress.total) * 100}
              focusable={false}
            />
          </div>
        )}
        {(error || task?.error) && (
          <DialogBodyText>
            <div role="alert">{error || task?.error}</div>
          </DialogBodyText>
        )}
      </DialogBody>
      <DialogFooter>
        <Button
          disabled={
            locked ||
            !appId ||
            !text.trim() ||
            checkingOffline ||
            needsRecoveryLink
          }
          onClick={start}
        >
          {task?.phase === "failed" ? "重试导入" : "保存完整图文"}
        </Button>
        {busy && (
          <Button
            disabled={task.phase === "canceling" || task.progress?.publishing}
            onClick={() => identity && downloads.cancel(identity.guideId)}
          >
            取消导入
          </Button>
        )}
        {recovery && (
          <Button
            disabled={locked}
            aria-busy={opening}
            onClick={linkForRecovery}
          >
            {opening ? (
              <BusyLabel>正在关联…</BusyLabel>
            ) : needsRecoveryLink ? (
              "关联本游戏以重新下载"
            ) : (
              "重新确认关联"
            )}
          </Button>
        )}
        {readTarget && (
          <Button disabled={locked} aria-busy={opening} onClick={open}>
            {opening ? (
              <BusyLabel>正在打开…</BusyLabel>
            ) : offlineLink ? (
              "关联并阅读离线版"
            ) : (
              "立即阅读"
            )}
          </Button>
        )}
        <Button onClick={closeModal}>关闭</Button>
      </DialogFooter>
    </ModalRoot>
  );
}

import { DialogBodyText, DialogButton } from "@decky/ui";
import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import {
  isPreparingGuide,
  type GuideAiClient,
  type GuideAiProgress,
} from "../reader/guide-ai";
import type { GuideIdentity } from "../steam/guide-key";

interface Props {
  client: GuideAiClient;
  identity: GuideIdentity;
  fetchedAt: number;
  onFocusRemoved: () => void;
}

function statusText(progress: GuideAiProgress | null) {
  switch (progress?.state) {
    case "submitting":
      return "正在提交整理请求…";
    case "unconfirmed":
      return "尚未收到受理回包，可再次点击核对原请求。";
    case "queued":
      return "已排队，等待整理。";
    case "running":
      return "Decky AI 正在整理本篇攻略…";
    case "ready":
      return `已整理 ${progress.sceneCount} 个场景${progress.reusedIndex ? "（复用已有索引）" : ""}。`;
    case "error":
    case "failed":
      return `整理失败：${progress.error.message}`;
    default:
      return null;
  }
}

function OfflineGuideAiAction({
  client,
  identity,
  fetchedAt,
  onFocusRemoved,
}: Props) {
  const [complete, setComplete] = useState(false);
  const [checkingClick, setCheckingClick] = useState(false);
  const checking = useRef(false);
  const view = useRef<object | null>(null);
  const group = useRef<HTMLDivElement | null>(null);
  const setGroup = useCallback(
    (node: HTMLDivElement | null) => {
      const previous = group.current;
      if (!node && previous?.contains(previous.ownerDocument.activeElement))
        onFocusRemoved();
      group.current = node;
    },
    [onFocusRemoved],
  );
  const description = useId();
  const { appId, guideId } = identity;
  const progress = useSyncExternalStore(client.subscribe, () =>
    client.progress(identity, fetchedAt),
  );

  useEffect(() => {
    const current = {};
    view.current = current;
    void client.isOffline({ appId, guideId }).then((offline) => {
      if (view.current !== current) return;
      setComplete(offline);
      if (offline) client.refresh({ appId, guideId }, fetchedAt);
    });
    return () => {
      view.current = null;
    };
  }, [client, appId, guideId, fetchedAt]);

  const busy = isPreparingGuide(progress);
  async function prepare() {
    const current = view.current;
    if (!current || checking.current || busy || !client.canPrepare()) return;
    checking.current = true;
    setCheckingClick(true);
    // A warm reader can outlive its files. Recheck disk before sending the player's request.
    const offline = await client.isOffline(identity);
    checking.current = false;
    if (view.current !== current) return;
    setCheckingClick(false);
    setComplete(offline);
    if (offline) client.prepare(identity, fetchedAt);
  }

  if (!complete) return null;
  return (
    <div ref={setGroup} style={{ marginBottom: 16 }}>
      <DialogBodyText>
        <div id={description}>
          首次整理此版本时，本篇攻略的图文会发送给所选模型服务。
        </div>
      </DialogBodyText>
      <DialogButton
        aria-describedby={description}
        disabled={checkingClick || busy}
        onClick={() => void prepare()}
        style={{
          boxSizing: "border-box",
          minWidth: 0,
          width: "100%",
          whiteSpace: "normal",
        }}
      >
        用 Decky AI 整理
      </DialogButton>
      <div role="status" aria-live="polite">
        <DialogBodyText>
          {checkingClick ? "正在核验离线资料…" : statusText(progress)}
        </DialogBodyText>
      </div>
    </div>
  );
}

export function GuideAiAction(props: Props) {
  const available = useSyncExternalStore(
    props.client.subscribe,
    props.client.canPrepare,
  );
  return available ? <OfflineGuideAiAction {...props} /> : null;
}

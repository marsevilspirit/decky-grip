// @vitest-environment happy-dom
import { act, createElement, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, expect, it, vi } from "vitest";
import {
  ImportGuideModal,
  type ImportGame,
  type ImportGuideDraft,
} from "../../src/components/ImportGuideModal";
import {
  GuideDownloadTasks,
  type GuideImageDownloadProgress,
} from "../../src/reader/download";

vi.mock("../../src/components/PhoneImport", () => ({
  PhoneImport: ({ onLink }: { onLink: (text: string) => void }) =>
    createElement(
      "button",
      {
        type: "button",
        onClick: () =>
          onLink("https://www.xiaoheihe.cn/app/bbs/link/4aec6fe8edfc"),
      },
      "接收手机链接",
    ),
}));

vi.mock("@decky/ui", async () => {
  const { mockDialogButton } = await import("./helpers/decky-ui");
  return {
    ModalRoot: ({
      children,
      closeModal,
      onCancel,
    }: {
      children: ReactNode;
      closeModal?: () => void;
      onCancel?: () => void;
    }) =>
      createElement(
        "form",
        {
          onSubmit: (event) => {
            event.preventDefault();
            closeModal?.();
          },
          onKeyDown: (event) => {
            if (event.key !== "Escape") return;
            event.preventDefault();
            event.stopPropagation();
            if (!event.repeat) onCancel?.();
          },
        },
        children,
      ),
    Button: (props: Record<string, unknown>) => createElement("button", props),
    DialogButton: mockDialogButton(),
    DialogHeader: (props: Record<string, unknown>) =>
      createElement("div", { ...props, className: "DialogHeader" }),
    DialogBody: (props: Record<string, unknown>) =>
      createElement("div", { ...props, className: "DialogBody" }),
    DialogBodyText: (props: Record<string, unknown>) =>
      createElement("div", { ...props, className: "DialogBodyText" }),
    DialogControlsSection: (props: Record<string, unknown>) =>
      createElement("div", { ...props, className: "DialogControlsSection" }),
    DialogFooter: (props: Record<string, unknown>) =>
      createElement("div", { ...props, className: "DialogFooter" }),
    ProgressBar: ({
      indeterminate,
      nProgress,
    }: {
      indeterminate?: boolean;
      nProgress?: number;
    }) =>
      createElement("div", {
        role: "progressbar",
        "aria-valuemin": 0,
        "aria-valuemax": 100,
        "aria-valuenow": nProgress,
        "data-steam-progress": indeterminate ? "indeterminate" : "determinate",
        "data-progress-percent": nProgress,
      }),
    Spinner: () => createElement("span", null, "busy"),
    TextField: ({ label, ...props }: { label: string }) =>
      createElement("input", { "aria-label": label, ...props }),
    DropdownItem: ({
      label,
      selectedOption,
      rgOptions,
      disabled,
      onChange,
    }: {
      label: string;
      selectedOption: string;
      rgOptions: Array<{ data: string; label: string }>;
      disabled: boolean;
      onChange: (option: { data: string }) => void;
    }) =>
      createElement(
        "select",
        {
          "aria-label": label,
          value: selectedOption,
          disabled,
          onChange: (event: { target: { value: string } }) =>
            onChange({ data: event.target.value }),
        },
        rgOptions.map((option) =>
          createElement(
            "option",
            { key: option.data, value: option.data },
            option.label,
          ),
        ),
      ),
  };
});

const host = document.createElement("div");
document.body.appendChild(host);
let root = createRoot(host);
afterEach(async () => {
  await act(async () => root.unmount());
  root = createRoot(host);
});
const button = (label: string) =>
  Array.from(host.querySelectorAll("button")).find(
    (node) => node.textContent === label,
  )!;
async function share(
  value = "https://www.xiaoheihe.cn/app/bbs/link/249c72219fed",
) {
  const input = host.querySelector("input")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(
      HTMLInputElement.prototype,
      "value",
    )!.set!.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

it("links an installed copy to the selected game only on click, then opens it without importing", async () => {
  const save = vi.fn(async () => {});
  const link = vi
    .fn(async () => {})
    .mockRejectedValueOnce(new Error("本地版本已变化"));
  const check = vi.fn(async () => ({ state: "complete" as const }));
  const open = vi.fn(async () => {});
  const guideId = "heybox-249c72219fed";
  await act(async () =>
    root.render(
      <ImportGuideModal
        games={[
          { data: "1", label: "已关联游戏" },
          { data: "2", label: "新游戏" },
        ]}
        downloads={new GuideDownloadTasks(save)}
        offlineLink={{ check, link }}
        onOpen={open}
      />,
    ),
  );
  await share();
  expect(button("关联并阅读离线版")).toBeTruthy();
  await act(async () => {
    const select = host.querySelector("select")!;
    select.value = "2";
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  const target = { appId: "2", guideId };
  expect(check).toHaveBeenLastCalledWith(target);
  expect(link).not.toHaveBeenCalled();
  expect(button("立即阅读")).toBeUndefined();
  await act(async () => button("关联并阅读离线版").click());
  expect(link).toHaveBeenCalledExactlyOnceWith(target);
  expect(host.querySelector('[role="alert"]')?.textContent).toBe(
    "本地版本已变化",
  );
  expect(open).not.toHaveBeenCalled();
  await act(async () => button("关联并阅读离线版").click());
  expect(link).toHaveBeenCalledTimes(2);
  expect(open).toHaveBeenCalledExactlyOnceWith(target);
  expect(save).not.toHaveBeenCalled();
});

it("requires consent for a withdrawn edition and a separate successful download before reading", async () => {
  const guideId = "heybox-249c72219fed";
  const game = { data: "2", label: "本游戏" };
  const target = { appId: game.data, guideId };
  let reimportPublicationId = "a".repeat(32);
  let ready = false;
  const save = vi.fn(async () => {});
  const downloads = new GuideDownloadTasks(save);
  await downloads.start(target); // The previous completed task predates withdrawal.
  save
    .mockClear()
    .mockRejectedValueOnce(Error("获取失败"))
    .mockImplementation(async () => {
      ready = true;
    });
  let finishCheck!: () => void;
  const firstCheck = new Promise<void>((resolve) => {
    finishCheck = resolve;
  });
  const link = vi
    .fn(async () => {})
    .mockImplementationOnce(async () => {
      reimportPublicationId = "b".repeat(32);
      throw Error("撤回的指南版本已变化，请重新检查");
    });
  await act(async () =>
    root.render(
      <ImportGuideModal
        games={[game]}
        downloads={downloads}
        onOpen={async () => {}}
        initialDraft={{
          game,
          text: "https://www.xiaoheihe.cn/app/bbs/link/249c72219fed",
          identity: target,
        }}
        offlineLink={{
          check: async () => {
            await firstCheck;
            return ready
              ? { state: "complete" }
              : { state: "missing", reimportPublicationId };
          },
          link,
        }}
      />,
    ),
  );
  // A previous completed task cannot start a download while the current token is being read.
  await act(async () => button("保存完整图文").click());
  expect(save).not.toHaveBeenCalled();
  expect(link).not.toHaveBeenCalled();
  await act(async () => finishCheck());
  expect(button("关联并阅读离线版")).toBeUndefined();
  expect(host.textContent).not.toContain("已完整保存");
  expect(button("保存完整图文").classList.contains("Disabled")).toBe(true);
  await act(async () => button("关联本游戏以重新下载").click());
  expect(link).toHaveBeenCalledExactlyOnceWith(target, "a".repeat(32));
  expect(save).not.toHaveBeenCalled();
  expect(button("保存完整图文").classList.contains("Disabled")).toBe(true);
  await act(async () => button("关联本游戏以重新下载").click());
  expect(link).toHaveBeenLastCalledWith(target, "b".repeat(32));
  expect(save).not.toHaveBeenCalled();
  expect(button("关联并阅读离线版")).toBeUndefined();
  await act(async () => button("保存完整图文").click());
  expect(host.textContent).toContain("获取失败");
  expect(host.textContent).toContain("已关联到本游戏");
  expect(button("关联并阅读离线版")).toBeUndefined();
  await act(async () => button("重试导入").click());
  expect(save).toHaveBeenCalledTimes(2);
  expect(link).toHaveBeenCalledTimes(2);
  expect(button("关联并阅读离线版")).toBeTruthy();
});

it("confirms the game, shows immediate rendering feedback, and waits for the offline job before success", async () => {
  let finish!: () => void;
  const save = vi.fn(
    () =>
      new Promise<void>((resolve) => {
        finish = resolve;
      }),
  );
  const downloads = new GuideDownloadTasks(save);
  const onOpen = vi.fn(async () => {});
  const close = vi.fn();
  await act(async () =>
    root.render(
      <ImportGuideModal
        downloads={downloads}
        onOpen={onOpen}
        closeModal={close}
        games={[{ data: "1113000", label: "女神异闻录4 黄金版" }]}
      />,
    ),
  );
  await share();
  await act(async () => button("保存完整图文").click());
  expect(host.querySelector(".DialogHeader")?.textContent).toBe(
    "导入小黑盒攻略",
  );
  expect(
    host.querySelector(".DialogBody .DialogControlsSection"),
  ).not.toBeNull();
  expect(
    host.querySelector(".DialogFooter")?.contains(button("取消导入")),
  ).toBe(true);
  expect(save).toHaveBeenCalledWith(
    { appId: "1113000", guideId: "heybox-249c72219fed" },
    expect.any(Function),
    expect.any(AbortSignal),
    true,
  );
  expect(host.textContent).toContain("正在渲染文章");
  expect(host.textContent).not.toContain("正文和图片已完整保存");
  expect(close).not.toHaveBeenCalled();
  await act(async () => button("接收手机链接").click());
  expect(host.querySelector("input")?.value).toContain("249c72219fed");
  expect(host.textContent).toContain("正在渲染文章");
  await act(async () => finish());
  expect(host.textContent).toContain("正文和图片已完整保存");
  expect(close).not.toHaveBeenCalled();
  await act(async () => button("立即阅读").click());
  expect(onOpen).toHaveBeenCalledWith({
    appId: "1113000",
    guideId: "heybox-249c72219fed",
  });
  expect(close).toHaveBeenCalledOnce();
});

it("never labels a partial-image failure successful and does not invent a game association", async () => {
  const downloads = new GuideDownloadTasks(async () => {
    throw new Error("图片仅保存 2/3，尚未完整离线");
  });
  await act(async () =>
    root.render(
      <ImportGuideModal
        downloads={downloads}
        onOpen={async () => {}}
        games={[]}
      />,
    ),
  );
  await share();
  expect(button("保存完整图文").classList.contains("Disabled")).toBe(true);
  await act(async () => root.unmount());
  root = createRoot(host);
  await act(async () =>
    root.render(
      <ImportGuideModal
        downloads={downloads}
        onOpen={async () => {}}
        games={[{ data: "1113000", label: "P4G" }]}
      />,
    ),
  );
  await share();
  await act(async () => button("保存完整图文").click());
  expect(host.querySelector('[role="alert"]')?.textContent).toContain("2/3");
  expect(host.textContent).not.toContain("正文和图片已完整保存");
  expect(button("重试导入")).toBeTruthy();
});

it("does not reuse another game's active import as a successful association", async () => {
  const downloads = new GuideDownloadTasks(() => new Promise(() => {}));
  void downloads.start({ appId: "1", guideId: "heybox-249c72219fed" });
  await act(async () =>
    root.render(
      <ImportGuideModal
        downloads={downloads}
        onOpen={async () => {}}
        games={[{ data: "2", label: "另一款游戏" }]}
      />,
    ),
  );
  await share();
  await act(async () => button("保存完整图文").click());
  expect(host.querySelector('[role="alert"]')?.textContent).toContain(
    "正在后台导入",
  );
  expect(host.textContent).not.toContain("正文和图片已完整保存");
});

it.each(["text", "phone", "game"])(
  "clears the prior guide's success feedback when the %s selection changes",
  async (field) => {
    const save = vi.fn(async () => {});
    await act(async () =>
      root.render(
        <ImportGuideModal
          downloads={new GuideDownloadTasks(save)}
          onOpen={async () => {}}
          games={[
            { data: "1113000", label: "P4G" },
            { data: "1", label: "另一款游戏" },
          ]}
        />,
      ),
    );
    await share();
    await act(async () => button("保存完整图文").click());
    expect(host.textContent).toContain("正文和图片已完整保存");
    if (field === "text") {
      await share("https://www.xiaoheihe.cn/app/bbs/link/8a79701fa858");
    } else if (field === "phone") {
      await act(async () => button("接收手机链接").click());
    } else {
      await act(async () => {
        const select = host.querySelector("select")!;
        select.value = "1";
        select.dispatchEvent(new Event("change", { bubbles: true }));
      });
    }
    expect(host.textContent).not.toContain("正文和图片已完整保存");
    expect(button("立即阅读")).toBeUndefined();
    expect(save).toHaveBeenCalledOnce();
    expect(button("保存完整图文").classList.contains("Disabled")).toBe(false);
  },
);

it("shows image progress without implying that zero images or publication means completion", async () => {
  let report!: (progress: GuideImageDownloadProgress) => void;
  let finish!: () => void;
  const downloads = new GuideDownloadTasks(
    (_identity, onProgress) =>
      new Promise<void>((resolve) => {
        report = onProgress;
        finish = resolve;
      }),
  );
  await act(async () =>
    root.render(
      <ImportGuideModal
        downloads={downloads}
        onOpen={async () => {}}
        games={[{ data: "1", label: "游戏" }]}
      />,
    ),
  );
  await share();
  await act(async () => button("保存完整图文").click());
  await act(async () => report({ completed: 0, total: 0 }));
  expect(host.textContent).toContain("无需下载图片");
  expect(host.textContent).not.toContain("0/0");
  expect(host.querySelector('[role="progressbar"]')).toBeNull();
  await act(async () => report({ completed: 0, total: 4 }));
  expect(
    host
      .querySelector("[data-progress-percent]")
      ?.getAttribute("data-progress-percent"),
  ).toBe("0");
  await act(async () => report({ completed: 2, total: 4 }));
  const progress = host.querySelector('[role="progressbar"]');
  expect(host.querySelectorAll('[role="progressbar"]')).toHaveLength(1);
  expect(progress?.getAttribute("aria-valuenow")).toBe("50");
  expect(progress?.getAttribute("aria-valuemax")).toBe("100");
  expect(progress?.getAttribute("data-steam-progress")).toBe("determinate");
  expect(progress?.getAttribute("data-progress-percent")).toBe("50");
  expect(host.querySelector("progress")).toBeNull();
  expect(host.textContent).toContain("正在下载图片 2/4");
  await act(async () => report({ completed: 4, total: 4, publishing: true }));
  expect(progress?.getAttribute("data-progress-percent")).toBe("100");
  expect(host.textContent).toContain("正在保存完整离线版本");
  expect(button("取消导入").classList.contains("Disabled")).toBe(true);
  expect(host.textContent).not.toContain("正文和图片已完整保存");
  await act(async () => finish());
  expect(host.querySelector('[role="progressbar"]')).toBeNull();
  expect(host.textContent).toContain("正文和图片已完整保存");
});

it("shows opening feedback immediately, prevents duplicate opens, and allows retry after failure", async () => {
  let reject!: (reason: Error) => void;
  const onOpen = vi.fn(
    () =>
      new Promise<void>((_resolve, fail) => {
        reject = fail;
      }),
  );
  const close = vi.fn();
  await act(async () =>
    root.render(
      <ImportGuideModal
        downloads={new GuideDownloadTasks(async () => {})}
        onOpen={onOpen}
        closeModal={close}
        games={[{ data: "1", label: "游戏" }]}
      />,
    ),
  );
  await share();
  await act(async () => button("保存完整图文").click());
  await act(async () => {
    const read = button("立即阅读");
    read.click();
    read.click();
  });
  expect(onOpen).toHaveBeenCalledOnce();
  expect(host.textContent).toContain("正在打开");
  expect(
    host
      .querySelector('button[aria-busy="true"]')
      ?.classList.contains("Disabled"),
  ).toBe(true);
  expect(host.querySelector("input")?.disabled).toBe(true);
  await act(async () => reject(new Error("阅读器暂时不可用")));
  expect(host.querySelector('[role="alert"]')?.textContent).toBe(
    "阅读器暂时不可用",
  );
  expect(button("立即阅读").classList.contains("Disabled")).toBe(false);
  expect(close).not.toHaveBeenCalled();
  onOpen.mockResolvedValueOnce();
  await act(async () => button("立即阅读").click());
  expect(onOpen).toHaveBeenCalledTimes(2);
  expect(close).toHaveBeenCalledOnce();
  expect(host.querySelector('[role="alert"]')).toBeNull();
});

it("shows cancellation immediately and waits for cleanup before allowing another import", async () => {
  let cleanup!: () => void;
  const close = vi.fn();
  const downloads = new GuideDownloadTasks(
    (_identity, report, signal) =>
      new Promise<void>((_resolve, reject) => {
        report({ completed: 1, total: 3 });
        cleanup = () => reject(signal.reason);
      }),
  );
  await act(async () =>
    root.render(
      <ImportGuideModal
        downloads={downloads}
        onOpen={async () => {}}
        closeModal={close}
        games={[{ data: "1", label: "游戏" }]}
      />,
    ),
  );
  await share();
  await act(async () => button("保存完整图文").click());
  await act(async () => button("取消导入").click());
  expect(host.textContent).toContain("正在取消");
  expect(button("保存完整图文").classList.contains("Disabled")).toBe(true);
  expect(button("取消导入").classList.contains("Disabled")).toBe(true);
  expect(host.querySelector('[role="progressbar"]')).toBeNull();
  expect(close).not.toHaveBeenCalled();
  await act(async () => cleanup());
  expect(host.textContent).toContain("已取消，原有离线版本保留");
  expect(host.textContent).not.toContain("正文和图片已完整保存");
  expect(button("保存完整图文").classList.contains("Disabled")).toBe(false);
  expect(close).not.toHaveBeenCalled();
});

it("does not close a replacement modal after an unmounted reader-open request finishes", async () => {
  let finish!: () => void;
  const close = vi.fn();
  await act(async () =>
    root.render(
      <ImportGuideModal
        downloads={new GuideDownloadTasks(async () => {})}
        onOpen={() =>
          new Promise<void>((resolve) => {
            finish = resolve;
          })
        }
        closeModal={close}
        games={[{ data: "1", label: "游戏" }]}
      />,
    ),
  );
  await share();
  await act(async () => button("保存完整图文").click());
  await act(async () => button("立即阅读").click());
  await act(async () => root.unmount());
  root = createRoot(host);
  await act(async () => finish());
  expect(close).not.toHaveBeenCalled();
});

it("closing the modal leaves an in-progress download running", async () => {
  let signal!: AbortSignal;
  let finish!: () => void;
  const downloads = new GuideDownloadTasks(
    (_identity, _progress, nextSignal) =>
      new Promise<void>((resolve) => {
        signal = nextSignal;
        finish = resolve;
      }),
  );
  const close = vi.fn();
  await act(async () =>
    root.render(
      <ImportGuideModal
        downloads={downloads}
        onOpen={async () => {}}
        closeModal={close}
        games={[{ data: "1", label: "游戏" }]}
      />,
    ),
  );
  await share();
  await act(async () => button("保存完整图文").click());
  await act(async () => button("关闭").click());
  expect(close).toHaveBeenCalledOnce();
  await act(async () => root.unmount());
  root = createRoot(host);
  expect(signal.aborted).toBe(false);
  await act(async () => finish());
  expect(downloads.getSnapshot("heybox-249c72219fed")?.phase).toBe("complete");
});

it.each(["button", "native cancel"])(
  "restores the same draft and live task after %s, including completion while closed",
  async (dismissal) => {
    let report!: (progress: GuideImageDownloadProgress) => void;
    let finish!: () => void;
    let signal!: AbortSignal;
    const save = vi.fn(
      (_identity, onProgress, nextSignal) =>
        new Promise<void>((resolve) => {
          report = onProgress;
          signal = nextSignal;
          finish = resolve;
        }),
    );
    const downloads = new GuideDownloadTasks(save);
    const onOpen = vi.fn(async () => {});
    const close = vi.fn();
    let draft: ImportGuideDraft | undefined;
    const render = async (games: ImportGame[]) => {
      await act(async () =>
        root.render(
          <ImportGuideModal
            downloads={downloads}
            games={games}
            initialDraft={draft}
            onDraftChange={(next) => {
              draft = next;
            }}
            onOpen={onOpen}
            closeModal={close}
          />,
        ),
      );
    };
    const dismiss = async () => {
      await act(async () => {
        if (dismissal === "button") button("关闭").click();
        else
          host.querySelector("input")!.dispatchEvent(
            new KeyboardEvent("keydown", {
              key: "Escape",
              bubbles: true,
              cancelable: true,
            }),
          );
      });
      await act(async () => root.unmount());
      root = createRoot(host);
    };
    await render([
      { data: "1", label: "当前游戏" },
      { data: "2", label: "先前选择的游戏" },
    ]);
    await share();
    await act(async () => {
      const select = host.querySelector("select")!;
      select.value = "2";
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => button("保存完整图文").click());
    await act(async () => report({ completed: 2, total: 4 }));
    await dismiss();
    expect(close).toHaveBeenCalledOnce();
    expect(signal.aborted).toBe(false);
    await act(async () => report({ completed: 3, total: 4 }));
    await render([{ data: "3", label: "新打开的游戏" }]);
    expect(host.querySelector("input")!.value).toContain("249c72219fed");
    const select = host.querySelector("select")!;
    expect(select.value).toBe("2");
    expect(select.selectedOptions[0]?.textContent).toBe("先前选择的游戏");
    expect(host.textContent).toContain("正在下载图片 3/4");
    expect(
      host.querySelector('[role="progressbar"]')?.getAttribute("aria-valuenow"),
    ).toBe("75");
    expect(host.querySelector("input")!.disabled).toBe(true);
    await act(async () => {
      button("保存完整图文").click();
      select.value = "3";
      select.dispatchEvent(new Event("change", { bubbles: true }));
      button("接收手机链接").click();
    });
    expect(draft?.game?.data).toBe("2");
    expect(draft?.identity).toEqual({
      appId: "2",
      guideId: "heybox-249c72219fed",
    });
    expect(save).toHaveBeenCalledOnce();
    await dismiss();
    await act(async () => finish());
    await render([]);
    expect(host.textContent).toContain("正文和图片已完整保存");
    expect(host.textContent).not.toContain("请先在 Steam 中打开目标游戏");
    expect(host.querySelector("select")!.value).toBe("2");
    expect(save).toHaveBeenCalledOnce();
    await act(async () => button("立即阅读").click());
    expect(onOpen).toHaveBeenCalledExactlyOnceWith({
      appId: "2",
      guideId: "heybox-249c72219fed",
    });
  },
);

it("restores a failed task and retries only on explicit activation without rebinding its game", async () => {
  let fail!: (error: Error) => void;
  const save = vi.fn(
    (_identity, report) =>
      new Promise<void>((_resolve, reject) => {
        report({ completed: 1, total: 3 });
        fail = reject;
      }),
  );
  const downloads = new GuideDownloadTasks(save);
  let draft: ImportGuideDraft | undefined;
  const render = async (games: ImportGame[]) =>
    act(async () =>
      root.render(
        <ImportGuideModal
          downloads={downloads}
          games={games}
          initialDraft={draft}
          onDraftChange={(next) => {
            draft = next;
          }}
          onOpen={async () => {}}
        />,
      ),
    );
  await render([{ data: "2", label: "游戏" }]);
  await share();
  await act(async () => button("保存完整图文").click());
  await act(async () => root.unmount());
  root = createRoot(host);
  await act(async () => fail(new Error("图片仅保存 1/3，尚未完整离线")));
  await render([{ data: "3", label: "新游戏" }]);
  expect(host.querySelector('[role="alert"]')?.textContent).toContain("1/3");
  expect(host.textContent).not.toContain("正文和图片已完整保存");
  expect(host.querySelector("select")!.value).toBe("2");
  expect(downloads.getSnapshot("heybox-249c72219fed")?.progress).toEqual({
    completed: 1,
    total: 3,
  });
  expect(save).toHaveBeenCalledOnce();
  save.mockResolvedValueOnce();
  await act(async () => {
    button("重试导入").click();
    button("重试导入").click();
  });
  expect(save).toHaveBeenCalledTimes(2);
  expect(save.mock.calls[1][0]).toEqual({
    appId: "2",
    guideId: "heybox-249c72219fed",
  });
  expect(host.textContent).toContain("正文和图片已完整保存");
});

it.each(["text", "phone", "game"])(
  "saves %s edits before any close handler and drops only the old task selection",
  async (field) => {
    const downloads = new GuideDownloadTasks(async () => {});
    let draft: ImportGuideDraft = {
      text: "https://www.xiaoheihe.cn/app/bbs/link/249c72219fed",
      game: { data: "2", label: "游戏" },
      identity: { appId: "2", guideId: "heybox-249c72219fed" },
    };
    await downloads.start(draft.identity!);
    const render = async (games: ImportGame[]) =>
      act(async () =>
        root.render(
          <ImportGuideModal
            downloads={downloads}
            games={games}
            initialDraft={draft}
            onDraftChange={(next) => {
              draft = next;
            }}
            onOpen={async () => {}}
          />,
        ),
      );
    await render([{ data: "3", label: "另一款游戏" }]);
    expect(button("立即阅读")).toBeTruthy();
    if (field === "text")
      await share("https://www.xiaoheihe.cn/app/bbs/link/8a79701fa858");
    else if (field === "phone")
      await act(async () => button("接收手机链接").click());
    else
      await act(async () => {
        const select = host.querySelector("select")!;
        select.value = "3";
        select.dispatchEvent(new Event("change", { bubbles: true }));
      });
    expect(draft.identity).toBeNull();
    expect(draft.game?.data).toBe(field === "game" ? "3" : "2");
    expect(draft.text).toContain(
      field === "text"
        ? "8a79701fa858"
        : field === "phone"
          ? "4aec6fe8edfc"
          : "249c72219fed",
    );
    await act(async () => root.unmount());
    root = createRoot(host);
    await render([]);
    expect(host.querySelector("input")!.value).toBe(draft.text);
    expect(host.querySelector("select")!.value).toBe(draft.game!.data);
    expect(button("立即阅读")).toBeUndefined();
    expect(host.textContent).not.toContain("正文和图片已完整保存");
    expect(downloads.getSnapshot("heybox-249c72219fed")?.phase).toBe(
      "complete",
    );
  },
);

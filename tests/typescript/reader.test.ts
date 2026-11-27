import { describe, expect, it } from "vitest";

import {
  captureReaderPosition,
  closestAnchorScrollTop,
  normalizeAnchorText,
  ReaderAnchorIndex,
  restoreReaderPosition,
} from "../../src/reader/anchor";
import {
  guideChoicesForReader,
  RecentGuideIndex,
  resolveGuideForReaderOpen,
} from "../../src/reader/recent-guide";
import { RuntimeStatusStore } from "../../src/runtime-status";

interface FakeAnchorText extends Partial<Text> {
  contentBottom: number;
  contentTop: number;
  textContent: string;
}

interface FakeAnchorRoot extends Partial<HTMLElement> {
  nodes: FakeAnchorText[];
}

function makeAnchorDom() {
  let treeWalkerCalls = 0;
  let visualScale = 1;
  let scroller: HTMLElement;
  const sections: HTMLElement[] = [];
  const document = {
    defaultView: {
      NodeFilter: { SHOW_TEXT: 4 },
      getComputedStyle: () => ({ zoom: "1" }),
    },
    createTreeWalker: (root: FakeAnchorRoot) => {
      treeWalkerCalls += 1;
      let index = 0;
      return {
        nextNode: () => root.nodes[index++] ?? null,
      };
    },
    createRange: () => {
      let selected: FakeAnchorText;
      return {
        selectNodeContents: (node: FakeAnchorText) => {
          selected = node;
        },
        getBoundingClientRect: () =>
          ({
            bottom: (selected.contentBottom - scroller.scrollTop) * visualScale,
            height:
              (selected.contentBottom - selected.contentTop) * visualScale,
            left: 0,
            right: 500,
            top: (selected.contentTop - scroller.scrollTop) * visualScale,
            width: 500,
          }) as DOMRect,
      };
    },
  };
  const content = {
    dataset: {},
    nodes: [],
    ownerDocument: document,
    querySelectorAll: () => sections,
  } as unknown as HTMLElement;
  scroller = {
    clientHeight: 100,
    getBoundingClientRect: () =>
      ({
        bottom: 100 * visualScale,
        height: 100 * visualScale,
        top: 0,
      }) as DOMRect,
    offsetHeight: 100,
    ownerDocument: document,
    parentElement: null,
    scrollHeight: 1_000,
    scrollTop: 0,
  } as unknown as HTMLElement;

  const addSection = (
    id: string,
    nodes: Array<{ bottom: number; text: string; top: number }>,
  ) => {
    const section = {
      dataset: { guideSectionId: id },
      nodes: [] as FakeAnchorText[],
      ownerDocument: document,
    } as unknown as HTMLElement & FakeAnchorRoot;
    section.nodes = nodes.map(
      ({ bottom, text, top }) =>
        ({
          contentBottom: bottom,
          contentTop: top,
          nodeType: 3,
          ownerDocument: document as unknown as Document,
          parentElement: section,
          textContent: text,
        }) as unknown as FakeAnchorText,
    );
    sections.push(section);
  };

  return {
    addSection,
    content,
    scroller,
    setVisualScale: (scale: number) => {
      visualScale = scale;
    },
    treeWalkerCalls: () => treeWalkerCalls,
  };
}

describe("GRIP Reader helpers", () => {
  it("normalizes visible text without changing its words", () => {
    expect(normalizeAnchorText("  4/23\n  去河堤  下方 ")).toBe(
      "4/23 去河堤 下方",
    );
  });

  it("restores a repeated text anchor nearest the saved pixel fallback", () => {
    expect(closestAnchorScrollTop([220, 4_080, 8_100], 4_040)).toBe(4_080);
    expect(closestAnchorScrollTop([], 4_040)).toBeNull();
  });

  it("falls back to the same text globally when its saved section changed", () => {
    const dom = makeAnchorDom();
    dom.addSection("old", [{ bottom: 40, text: "其他段落", top: 20 }]);
    dom.addSection("new", [
      { bottom: 440, text: "移动后的目标段落", top: 400 },
    ]);
    const index = new ReaderAnchorIndex(dom.content);

    restoreReaderPosition(
      dom.scroller,
      dom.content,
      {
        anchorOffset: 20,
        anchorText: "移动后的目标段落",
        scrollTop: 100,
        sectionId: "old",
        updatedAt: 1,
      },
      index,
    );

    expect(dom.scroller.scrollTop).toBe(380);
  });

  it("does not accumulate device-pixel drift from fractional anchor rounding on reopen", () => {
    const dom = makeAnchorDom();
    dom.addSection("1", [{ bottom: 80, text: "同一段落", top: 55.1875 }]);
    let scrollTop = Math.fround(47 / 1.5);
    Object.defineProperty(dom.scroller, "scrollTop", {
      get: () => scrollTop,
      set: (value: number) => {
        scrollTop = Math.fround(Math.floor(value * 1.5) / 1.5);
      },
    });
    const original = scrollTop;
    for (let reopen = 0; reopen < 40; reopen++) {
      const captured = captureReaderPosition(dom.scroller, dom.content);
      dom.scroller.scrollTop = 0;
      restoreReaderPosition(dom.scroller, dom.content, {
        ...captured,
        // DOM rects and scrollTop have slightly different floating-point precision in CEF.
        anchorOffset: captured.anchorOffset + 0.000001,
        updatedAt: 1,
      });
      expect(dom.scroller.scrollTop).toBe(original);
    }
  });

  it("captures the settled text offset during Steam's entrance transform", () => {
    const dom = makeAnchorDom();
    dom.addSection("1", [{ bottom: 330, text: "同一段落", top: 300 }]);
    dom.scroller.scrollTop = 240;
    dom.setVisualScale(0.95);

    expect(captureReaderPosition(dom.scroller, dom.content)).toMatchObject({
      scrollTop: 240,
      anchorText: "同一段落",
      anchorOffset: 60,
    });
  });

  it("indexes each mounted section once across repeated saves and restores", () => {
    const dom = makeAnchorDom();
    dom.addSection("10", [
      { bottom: 24, text: "第一段", top: 4 },
      { bottom: 224, text: "目标段落", top: 200 },
    ]);
    const index = new ReaderAnchorIndex(dom.content);

    expect(index.size).toBe(2);
    expect(dom.treeWalkerCalls()).toBe(1);
    expect(
      captureReaderPosition(dom.scroller, dom.content, index),
    ).toMatchObject({ anchorText: "第一段", sectionId: "10" });
    expect(
      captureReaderPosition(dom.scroller, dom.content, index),
    ).toMatchObject({ anchorText: "第一段", sectionId: "10" });
    restoreReaderPosition(
      dom.scroller,
      dom.content,
      {
        anchorOffset: 20,
        anchorText: "目标段落",
        scrollTop: 180,
        sectionId: "10",
        updatedAt: 1,
      },
      index,
    );
    expect(dom.treeWalkerCalls()).toBe(1);

    dom.addSection("11", [{ bottom: 424, text: "后来挂载", top: 400 }]);
    expect(index.refresh()).toBe(1);
    expect(index.size).toBe(3);
    expect(dom.treeWalkerCalls()).toBe(2);
    expect(index.refresh()).toBe(0);
    expect(dom.treeWalkerCalls()).toBe(2);
  });

  it("anchors a text-free viewport to nearby text across layout changes", () => {
    const source = makeAnchorDom();
    source.addSection("10", [
      { bottom: 20, text: "图片上方", top: 0 },
      { bottom: 420, text: "图片下方", top: 400 },
    ]);
    source.scroller.scrollTop = 200;

    const captured = captureReaderPosition(source.scroller, source.content);

    expect(captured).toMatchObject({
      anchorOffset: 200,
      anchorText: "图片下方",
      scrollTop: 200,
      sectionId: "10",
    });

    const restored = makeAnchorDom();
    restored.addSection("10", [
      { bottom: 20, text: "图片上方", top: 0 },
      { bottom: 520, text: "图片下方", top: 500 },
    ]);
    restoreReaderPosition(restored.scroller, restored.content, {
      ...captured,
      updatedAt: 1,
    });

    expect(restored.scroller.scrollTop).toBe(300);
  });

  it("replaces persisted recent-guide seeds after a store repair", () => {
    const index = new RecentGuideIndex();
    index.seed([
      {
        identity: { appId: "1113000", guideId: "10" },
        updatedAt: 100,
      },
    ]);
    index.remember({ appId: "222", guideId: "20" });

    index.seed([]);

    expect(index.find("1113000")).toBeNull();
    expect(index.find("222")).toEqual({ appId: "222", guideId: "20" });
  });

  it("merges newer reader history without dropping other app seeds", () => {
    const index = new RecentGuideIndex();
    index.seed([
      {
        identity: { appId: "1113000", guideId: "10" },
        updatedAt: 100,
      },
      {
        identity: { appId: "222", guideId: "20" },
        updatedAt: 200,
      },
    ]);

    index.merge([
      {
        identity: { appId: "1113000", guideId: "11" },
        updatedAt: 300,
      },
    ]);

    expect(index.find("1113000")).toEqual({
      appId: "1113000",
      guideId: "11",
    });
    expect(index.find("222")).toEqual({ appId: "222", guideId: "20" });
    expect(index.find()).toEqual({ appId: "1113000", guideId: "11" });
  });

  it("clears both persisted and session-local recent guides after cache cleanup", () => {
    const status = new RuntimeStatusStore();
    status.seedRecentGuides([
      { identity: { appId: "1113000", guideId: "11" }, updatedAt: 1 },
    ]);
    status.rememberGuide({ appId: "222", guideId: "20" });
    status.clearRecentGuides();
    expect(status.getRecentGuide()).toBeNull();
    expect(status.getRecentGuide("1113000")).toBeNull();
    expect(status.getRecentGuide("222")).toBeNull();
    status.mergeRecentGuides([
      { identity: { appId: "1113000", guideId: "12" }, updatedAt: 2 },
    ]);
    expect(status.getRecentGuide()).toEqual({
      appId: "1113000",
      guideId: "12",
    });
  });

  it("opens a known guide without waiting for pending recent-guide history", async () => {
    const identity = { appId: "1113000", guideId: "11" };
    const pendingHistory = new Promise<void>(() => undefined);

    for (const requestedIdentity of [identity, undefined]) {
      let opened: typeof identity | null | undefined;
      void resolveGuideForReaderOpen(
        requestedIdentity,
        () => identity,
        pendingHistory,
      ).then((resolved) => {
        opened = resolved;
      });
      await Promise.resolve();
      expect(opened).toEqual(identity);
    }
  });

  it("retries guide resolution after recent-guide history is ready", async () => {
    const identity = { appId: "1113000", guideId: "11" };
    let resolveHistory!: () => void;
    const pendingHistory = new Promise<void>((resolve) => {
      resolveHistory = resolve;
    });
    let resolveCalls = 0;
    const resolveIdentity = () => (++resolveCalls === 1 ? null : identity);
    const resolved = resolveGuideForReaderOpen(
      undefined,
      resolveIdentity,
      pendingHistory,
    );

    expect(resolveCalls).toBe(1);
    resolveHistory();
    await expect(resolved).resolves.toEqual(identity);
    expect(resolveCalls).toBe(2);
  });

  it("keeps runtime recent guides partitioned when switching A to B and back", () => {
    const recentGuides = new RecentGuideIndex();
    recentGuides.seed([
      {
        identity: { appId: "1113000", guideId: "10" },
        updatedAt: 100,
      },
      {
        identity: { appId: "222", guideId: "20" },
        updatedAt: 200,
      },
    ]);

    const runtimeGuideA = { appId: "1113000", guideId: "11" };
    const runtimeGuideB = { appId: "222", guideId: "21" };
    recentGuides.remember(runtimeGuideA);
    recentGuides.remember(runtimeGuideB);

    expect(recentGuides.find("1113000")).toEqual(runtimeGuideA);
    expect(recentGuides.find("222")).toEqual(runtimeGuideB);
    expect(recentGuides.find()).toEqual(runtimeGuideB);
    expect(recentGuides.find("999")).toBeNull();
  });

  it("tracks A to B library switches and ignores duplicate app events", () => {
    const status = new RuntimeStatusStore("1113000");
    let notifications = 0;
    const unsubscribe = status.subscribe(() => {
      notifications += 1;
    });

    status.setGuideLibraryAppId("222");
    status.setGuideLibraryAppId("222");
    status.refreshGuideLibrary();

    expect(status.getSnapshot().guideLibraryAppId).toBe("222");
    expect(status.getSnapshot().guideLibraryRevision).toBe(2);
    expect(notifications).toBe(2);
    unsubscribe();
  });

  it("keeps reader guide choices inside one app and puts the current guide first", () => {
    const current = {
      appId: "1113000",
      guideId: "10",
      updatedAt: 300,
      cache: {
        author: "Alice",
        fetchedAt: 1,
        sectionTitle: "四月",
        stale: false,
        title: "当前攻略",
      },
    };
    const sameGame = {
      appId: "1113000",
      guideId: "11",
      updatedAt: 200,
      cache: null,
    };
    const otherGame = {
      appId: "222",
      guideId: "20",
      updatedAt: 400,
      cache: null,
    };

    expect(guideChoicesForReader([sameGame, otherGame], current)).toEqual([
      current,
      sameGame,
    ]);
    expect(
      guideChoicesForReader(
        [{ ...current, cache: null }, sameGame, otherGame],
        current,
      ),
    ).toEqual([current, sameGame]);
  });
});

// @vitest-environment happy-dom

import { afterEach, describe, expect, it, vi } from "vitest";

import {
  ReaderImageHydrator,
  type CachedGuideImage,
  type GuideImageFetcher,
} from "../../src/reader/image-hydrator";
import { downloadGuideImages } from "../../src/reader/download";
import type { DownloadedGuide, ReaderPosition } from "../../src/reader/types";

afterEach(() => vi.restoreAllMocks());

const preloadGuide: DownloadedGuide = {
  guideId: "1",
  title: "Guide",
  author: "",
  sourceUrl: "",
  fetchedAt: 1,
  fromCache: true,
  stale: false,
  sections: [
    {
      id: "first",
      title: "First",
      html: '<img data-grip-image-url="https://a/first">',
    },
    {
      id: "saved",
      title: "Saved",
      html: '<img data-grip-image-url="https://a/far"><img data-grip-image-url="https://a/before"><p>Saved text</p><img data-grip-image-url="https://a/after"><img data-grip-image-url="https://a/after"><img data-grip-image-url="https://a/next"><img data-grip-image-url="https://a/later">',
    },
    {
      id: "last",
      title: "Last",
      html: '<img data-grip-image-url="https://a/last">',
    },
  ],
};
const preloadPosition: ReaderPosition = {
  sectionId: "saved",
  anchorText: "Saved text",
  scrollTop: 1000,
  anchorOffset: 10,
  updatedAt: 1,
};

function image(url: string) {
  const candidate = {
    dataset: { gripImageUrl: url } as DOMStringMap,
    isConnected: true,
    src: "",
    width: 0,
    height: 0,
    removeAttribute(name: string) {
      if (name === "src") {
        candidate.src = "";
      }
    },
  };
  return candidate;
}

const cached: CachedGuideImage = {
  mimeType: "image/png",
  base64: "aW1hZ2U=",
  fromCache: true,
  height: 1,
  width: 1,
};

describe("reader image hydration", () => {
  it("preloads and decodes only three local images near the saved text, ready for the first open", async () => {
    const decode = vi
      .spyOn(HTMLImageElement.prototype, "decode")
      .mockResolvedValue();
    const fetch = vi.fn(async () => cached);
    let blob = 0;
    const hydrator = new ReaderImageHydrator(
      fetch,
      3,
      () => `blob:${++blob}`,
      vi.fn(),
    );
    await hydrator.preloadGuide(preloadGuide, preloadPosition, () => true);
    expect(fetch.mock.calls).toEqual([
      ["https://a/after", false],
      ["https://a/before", false],
      ["https://a/next", false],
    ]);
    expect(decode).toHaveBeenCalledTimes(3);
    hydrator.releaseImages();
    const visible = image("https://a/after");
    const far = image("https://a/far");
    hydrator.hydrateImages([visible, far], true);
    expect(visible.src).toBe("blob:1");
    expect(far.src).toBe("");
    expect(fetch).toHaveBeenCalledTimes(3);
    hydrator.setPinnedImages([visible]);
    hydrator.hydrateImages([visible]);
    expect(visible.src).toBe("blob:1");
    expect(fetch).toHaveBeenCalledTimes(3);
    await hydrator.preloadGuide(preloadGuide, null, () => true);
    expect(fetch).toHaveBeenCalledTimes(3);
    hydrator.clear();
  });

  it("only shares warmed pixels within the same guide and publication", async () => {
    vi.spyOn(HTMLImageElement.prototype, "decode").mockResolvedValue();
    const url = "https://a/first";
    const first = {
      ...preloadGuide,
      publicationId: "a".repeat(32),
      sections: preloadGuide.sections.slice(0, 1),
    };
    const next = { ...first, publicationId: "b".repeat(32) };
    const other = { ...next, guideId: "2" };
    const fetch = vi.fn<GuideImageFetcher>(async () => cached);
    let count = 0;
    const hydrator = new ReaderImageHydrator(
      fetch,
      1,
      () => `blob:${++count}`,
      vi.fn(),
    );
    await hydrator.preloadGuide(first, null, () => true);
    for (const [i, guide] of [first, next, other].entries()) {
      hydrator.beginDocument(guide);
      const visible = image(url);
      hydrator.hydrateImages([visible]);
      await vi.waitFor(() => expect(visible.src).toBe(`blob:${i + 1}`));
    }
    expect(fetch.mock.calls).toEqual(
      [first, next, other].map((guide) => [
        url,
        false,
        guide.guideId,
        guide.publicationId,
      ]),
    );
    hydrator.clear();
  });

  it("keeps the same byte limit and protects the nearest preloaded image from later preloads", async () => {
    vi.spyOn(HTMLImageElement.prototype, "decode").mockResolvedValue();
    const fetch = vi.fn(async () => cached);
    const revoke = vi.fn();
    let blob = 0;
    const hydrator = new ReaderImageHydrator(
      fetch,
      1,
      () => `blob:${++blob}`,
      revoke,
      6,
      1,
    );
    const old = image("https://a/old");
    hydrator.hydrateImages([old]);
    await vi.waitFor(() => expect(old.src).toBe("blob:1"));
    hydrator.releaseImages();
    await hydrator.preloadGuide(preloadGuide, preloadPosition, () => true);
    expect(revoke).toHaveBeenCalledWith("blob:1");
    expect(blob).toBe(2);
    const visible = image("https://a/after");
    hydrator.hydrateImages([visible]);
    expect(visible.src).toBe("blob:2");
    hydrator.clear();
    expect(visible.src).toBe("");
  });

  it("discards late local preloads on cleanup and does not touch the network for missing images", async () => {
    const makeBlob = vi.fn(() => "blob:late");
    let release!: (value: CachedGuideImage | null) => void;
    const fetch = vi.fn<GuideImageFetcher>(
      () =>
        new Promise<CachedGuideImage | null>((resolve) => {
          release = resolve;
        }),
    );
    const hydrator = new ReaderImageHydrator(fetch, 3, makeBlob, vi.fn());
    const pending = hydrator.preloadGuide(
      preloadGuide,
      preloadPosition,
      () => true,
    );
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledOnce());
    hydrator.clear();
    release(cached);
    await pending;
    expect(makeBlob).not.toHaveBeenCalled();
    fetch.mockResolvedValue(null);
    await hydrator.preloadGuide(preloadGuide, preloadPosition, () => true);
    expect(
      fetch.mock.calls.every(([, allowDownload]) => allowDownload === false),
    ).toBe(true);
    expect(makeBlob).not.toHaveBeenCalled();
    fetch.mockClear();
    await hydrator.preloadGuide(preloadGuide, preloadPosition, () => false);
    await hydrator.preloadGuide(
      preloadGuide,
      { ...preloadPosition, sectionId: null },
      () => true,
    );
    expect(fetch).not.toHaveBeenCalled();
  });

  it("reuses bounded warm blobs across page lifetimes without retaining old nodes", async () => {
    const fetchImage = vi.fn(async () => cached);
    const revoke = vi.fn();
    let nextBlob = 0;
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      1,
      () => `blob:${++nextBlob}`,
      revoke,
      6,
      1,
    );
    const first = image("https://a/warm");
    hydrator.setPinnedImages([first]);
    hydrator.hydrateImages([first]);
    await vi.waitFor(() => expect(first.src).toBe("blob:1"));
    for (let reopen = 0; reopen < 20; reopen += 1) {
      hydrator.releaseImages();
      const next = image("https://a/warm");
      hydrator.setPinnedImages([next]);
      hydrator.hydrateImages([next]);
      expect(next.src).toBe("blob:1");
    }
    expect(fetchImage).toHaveBeenCalledOnce();
    expect(revoke).not.toHaveBeenCalled();
    hydrator.releaseImages();
    const other = image("https://a/other");
    hydrator.hydrateImages([other]);
    await vi.waitFor(() => expect(other.src).toBe("blob:2"));
    expect(revoke).toHaveBeenCalledWith("blob:1");
    expect(first.src).toBe("blob:1");
    hydrator.clear();
    expect(other.src).toBe("");
    expect(revoke).toHaveBeenCalledWith("blob:2");
  });

  it("drops a closed page's in-flight result without losing the next page's request", async () => {
    let release!: (result: CachedGuideImage) => void;
    const fetchImage = vi
      .fn()
      .mockImplementationOnce(
        () =>
          new Promise<CachedGuideImage>((resolve) => {
            release = resolve;
          }),
      )
      .mockResolvedValue(cached);
    const makeObjectUrl = vi.fn(() => "blob:new-page");
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      1,
      makeObjectUrl,
      vi.fn(),
    );
    const old = image("https://a/pending");
    hydrator.hydrateImages([old]);
    hydrator.releaseImages();
    const next = image("https://a/pending");
    hydrator.hydrateImages([next]);
    expect(fetchImage).toHaveBeenCalledOnce();
    release(cached);
    await vi.waitFor(() => expect(next.src).toBe("blob:new-page"));
    expect(fetchImage).toHaveBeenCalledTimes(2);
    expect(makeObjectUrl).toHaveBeenCalledOnce();
    expect(old.src).toBe("");
  });

  it("reads and retries missing images locally until an explicit download saves them", async () => {
    const target = image("https://a/first");
    let localImage: CachedGuideImage | null = null;
    const fetchImage = vi.fn<GuideImageFetcher>(async () => localImage);
    const downloadImage = vi.fn(async () => {
      localImage = cached;
      return { saved: true as const };
    });
    const makeObjectUrl = vi.fn(() => "blob:downloaded");
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      1,
      makeObjectUrl,
      vi.fn(),
    );

    hydrator.hydrateImages([target]);
    await vi.waitFor(() =>
      expect(target.dataset.gripImageState).toBe("unavailable"),
    );
    expect(fetchImage).toHaveBeenLastCalledWith("https://a/first", false);
    hydrator.retryImage(target);
    await vi.waitFor(() => expect(fetchImage).toHaveBeenCalledTimes(2));
    await vi.waitFor(() =>
      expect(target.dataset.gripImageState).toBe("unavailable"),
    );
    expect(fetchImage.mock.calls).toEqual([
      ["https://a/first", false],
      ["https://a/first", false],
    ]);
    expect(makeObjectUrl).not.toHaveBeenCalled();
    expect(downloadImage).not.toHaveBeenCalled();

    await downloadGuideImages(
      { ...preloadGuide, sections: [preloadGuide.sections[0]] },
      downloadImage,
    );
    expect(downloadImage).toHaveBeenCalledExactlyOnceWith("https://a/first");
    hydrator.retryImage(target);
    await vi.waitFor(() => expect(target.src).toBe("blob:downloaded"));
    expect(target.dataset.gripImageState).toBe("ready");
    expect(fetchImage).toHaveBeenCalledTimes(3);
    expect(fetchImage).toHaveBeenLastCalledWith("https://a/first", false);
    hydrator.clear();
  });

  it("retries only the failed URL, guards double presses and replaces failed decode blobs", async () => {
    const failed = image("https://a/failed");
    const healthy = image("https://a/healthy");
    let release!: (result: CachedGuideImage) => void;
    const fetchImage = vi
      .fn()
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce(cached)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            release = resolve;
          }),
      )
      .mockResolvedValue(cached);
    let nextBlob = 0;
    const revoke = vi.fn();
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      1,
      () => `blob:${++nextBlob}`,
      revoke,
    );
    hydrator.hydrateImages([failed, healthy]);
    await vi.waitFor(() => expect(healthy.src).toBe("blob:1"));
    expect(failed.dataset.gripImageState).toBe("unavailable");
    hydrator.hydrateImages([failed]);
    expect(fetchImage).toHaveBeenCalledTimes(2);
    hydrator.retryImage(failed);
    hydrator.retryImage(failed);
    expect(fetchImage).toHaveBeenCalledTimes(3);
    expect(failed.dataset.gripImageState).toBe("loading");
    release(cached);
    await vi.waitFor(() => expect(failed.src).toBe("blob:2"));
    expect(healthy.src).toBe("blob:1");
    failed.dataset.gripImageState = "unavailable";
    hydrator.retryImage(failed);
    await vi.waitFor(() => expect(failed.src).toBe("blob:3"));
    expect(revoke).toHaveBeenCalledWith("blob:2");
    expect(healthy.src).toBe("blob:1");
    expect(fetchImage.mock.calls.map(([url]) => url)).toEqual([
      "https://a/failed",
      "https://a/healthy",
      "https://a/failed",
      "https://a/failed",
    ]);
  });

  it("loads inert URLs through a bounded RPC and assigns only blob URLs", async () => {
    let active = 0;
    let maximumActive = 0;
    const releases: Array<() => void> = [];
    const fetchImage = vi.fn(
      async () =>
        new Promise<CachedGuideImage>((resolve) => {
          active += 1;
          maximumActive = Math.max(maximumActive, active);
          releases.push(() => {
            active -= 1;
            resolve(cached);
          });
        }),
    );
    const images = [
      image("https://a/1"),
      image("https://a/2"),
      image("https://a/3"),
    ];
    let nextBlob = 0;
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      2,
      () => `blob:grip-${++nextBlob}`,
      vi.fn(),
    );

    hydrator.hydrateImages(images);
    expect(fetchImage).toHaveBeenCalledTimes(2);
    expect(maximumActive).toBe(2);
    releases.shift()?.();
    await vi.waitFor(() => expect(fetchImage).toHaveBeenCalledTimes(3));
    while (releases.length > 0) {
      releases.shift()?.();
      await Promise.resolve();
    }
    await vi.waitFor(() =>
      expect(
        images.every((candidate) => candidate.src.startsWith("blob:")),
      ).toBe(true),
    );

    expect(images.map((candidate) => candidate.src)).toEqual([
      "blob:grip-1",
      "blob:grip-2",
      "blob:grip-3",
    ]);
    expect(fetchImage).toHaveBeenCalledWith("https://a/1", false);
    expect(images.every((candidate) => candidate.src.startsWith("blob:"))).toBe(
      true,
    );
  });

  it("does not refetch an image across progressive render passes", async () => {
    const target = image("https://a/image");
    const fetchImage = vi.fn(async () => cached);
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      1,
      () => "blob:cached",
      vi.fn(),
    );

    hydrator.hydrateImages([target]);
    await vi.waitFor(() => expect(target.src).toBe("blob:cached"));
    hydrator.hydrateImages([target]);

    expect(fetchImage).toHaveBeenCalledOnce();
    expect(target.src).toBe("blob:cached");
  });

  it("shares one RPC and one Blob URL across duplicate image nodes", async () => {
    const first = image("https://a/shared");
    const second = image("https://a/shared");
    const fetchImage = vi.fn(async () => cached);
    const makeObjectUrl = vi.fn(() => "blob:shared");
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      1,
      makeObjectUrl,
      vi.fn(),
    );

    hydrator.hydrateImages([first, second]);
    await vi.waitFor(() => expect(second.src).toBe("blob:shared"));

    expect(fetchImage).toHaveBeenCalledOnce();
    expect(makeObjectUrl).toHaveBeenCalledOnce();
    expect(first.src).toBe("blob:shared");
    expect(second.src).toBe("blob:shared");
  });

  it("hydrates only selected nodes and bounds resident Blob bytes", async () => {
    const first = image("https://a/first");
    const second = image("https://a/second");
    const revoke = vi.fn();
    let blob = 0;
    const hydrator = new ReaderImageHydrator(
      vi.fn(async () => cached),
      1,
      () => `blob:${++blob}`,
      revoke,
      6,
      64,
    );

    hydrator.hydrateImages([first]);
    await vi.waitFor(() => expect(first.src).toBe("blob:1"));
    expect(first.src).toBe("blob:1");
    expect(second.src).toBe("");

    hydrator.hydrateImages([second]);
    await vi.waitFor(() => expect(second.src).toBe("blob:2"));
    expect(first.src).toBe("");
    expect(second.src).toBe("blob:2");
    expect(revoke).toHaveBeenCalledWith("blob:1");
  });

  it("rejects a single image whose decoded canvas exceeds the frontend quota", async () => {
    const target = image("https://a/large");
    const makeObjectUrl = vi.fn(() => "blob:large");
    const hydrator = new ReaderImageHydrator(
      vi.fn(async () => ({ ...cached, height: 4_097, width: 4_096 })),
      1,
      makeObjectUrl,
      vi.fn(),
    );

    hydrator.hydrateImages([target]);
    await vi.waitFor(() =>
      expect(target.dataset.gripImageState).toBe("unavailable"),
    );

    expect(makeObjectUrl).not.toHaveBeenCalled();
    expect(target.dataset.gripImageState).toBe("unavailable");
  });

  it.each([
    [2, 8, true],
    [2, 6, false],
    [256, 1024, true],
    [0, 8, false],
    [1.5, 8, false],
    [257, 2048, false],
  ])(
    "accounts for GIF frames in the byte quota (%s frames, %s bytes)",
    async (frameCount, quota, accepted) => {
      const target = image("https://a/animated");
      const makeObjectUrl = vi.fn(() => "blob:animated");
      const hydrator = new ReaderImageHydrator(
        vi.fn(async () => ({ ...cached, mimeType: "image/gif", frameCount })),
        1,
        makeObjectUrl,
        vi.fn(),
        quota,
      );
      hydrator.hydrateImages([target]);
      await vi.waitFor(() => {
        if (accepted) expect(target.src).toBe("blob:animated");
        else expect(target.dataset.gripImageState).toBe("unavailable");
      });
      expect(makeObjectUrl).toHaveBeenCalledTimes(accepted ? 1 : 0);
      hydrator.clear();
    },
  );

  it("displays the largest backend-accepted image and preserves dimensions after eviction", async () => {
    const target = image("https://a/large");
    const other = image("https://a/other");
    const hydrator = new ReaderImageHydrator(
      vi.fn(async () => ({ ...cached, height: 4_096, width: 4_096 })),
      1,
      () => "blob:large",
      vi.fn(),
    );
    hydrator.hydrateImages([target]);
    await vi.waitFor(() => expect(target.src).toBe("blob:large"));
    hydrator.hydrateImages([other]);
    await vi.waitFor(() => expect(other.src).toBe("blob:large"));
    expect(target.src).toBe("");
    expect(target.width).toBe(4_096);
    expect(target.height).toBe(4_096);
    hydrator.clear();
    expect(other.width).toBe(4_096);
    expect(other.height).toBe(4_096);
  });

  it("offers a capacity fallback until another visible image leaves the viewport", async () => {
    const first = image("https://a/first");
    const second = image("https://a/second");
    const revoke = vi.fn();
    let blob = 0;
    const hydrator = new ReaderImageHydrator(
      vi.fn(async () => cached),
      1,
      () => `blob:${++blob}`,
      revoke,
      6,
      64,
    );

    hydrator.setPinnedImages([first, second]);
    hydrator.hydrateImages([first, second]);
    await vi.waitFor(() =>
      expect(second.dataset.gripImageState).toBe("capacity"),
    );

    expect(first.src).toBe("blob:1");
    expect(first.dataset.gripImageState).toBe("ready");
    expect(second.src).toBe("");
    expect(second.dataset.gripImageState).toBe("capacity");
    expect(revoke).not.toHaveBeenCalled();

    hydrator.setPinnedImages([second]);
    hydrator.hydrateImages([second]);
    await vi.waitFor(() => expect(second.src).toBe("blob:2"));

    expect(first.src).toBe("");
    expect(second.src).toBe("blob:2");
    expect(second.dataset.gripImageState).toBe("ready");
    expect(revoke).toHaveBeenCalledWith("blob:1");
  });

  it("bounds distinct pending URLs and retries overflow as slots open", async () => {
    const images = [
      image("https://a/1"),
      image("https://a/2"),
      image("https://a/3"),
    ];
    const releases: Array<() => void> = [];
    const fetchImage = vi.fn(
      () =>
        new Promise<CachedGuideImage>((resolve) => {
          releases.push(() => resolve(cached));
        }),
    );
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      1,
      () => "blob:cached",
      vi.fn(),
      32 * 1024 * 1024,
      64,
      2,
    );

    hydrator.hydrateImages(images);
    expect(fetchImage).toHaveBeenCalledOnce();
    expect(images[2].dataset.gripImageState).toBe("deferred");

    releases.shift()?.();
    await vi.waitFor(() => expect(fetchImage).toHaveBeenCalledTimes(2));
    releases.shift()?.();
    await vi.waitFor(() => expect(fetchImage).toHaveBeenCalledTimes(3));
    releases.shift()?.();
    await vi.waitFor(() =>
      expect(images[2].dataset.gripImageState).toBe("ready"),
    );

    expect(fetchImage).toHaveBeenCalledTimes(3);
    expect(images[2].dataset.gripImageState).toBe("ready");
  });

  it("evicts a nearby preload for a visible image without refetching it on unchanged viewport updates", async () => {
    const nearby = image("https://a/nearby");
    const visible = image("https://a/visible");
    const fetchImage = vi.fn(async () => ({
      ...cached,
      width: 4096,
      height: 4096,
    }));
    const live = new Set<string>();
    let sequence = 0;
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      3,
      () => {
        const url = `blob:${++sequence}`;
        live.add(url);
        return url;
      },
      (url) => live.delete(url),
    );
    hydrator.setPinnedImages([], [nearby]);
    hydrator.hydrateImages([nearby]);
    await vi.waitFor(() => expect(nearby.src).toBe("blob:1"));
    hydrator.setPinnedImages([visible], [nearby, visible]);
    hydrator.hydrateImages([visible, nearby]);
    await vi.waitFor(() => expect(visible.src).toBe("blob:2"));
    expect(nearby.src).toBe("");
    expect(live.size).toBe(1); // One 4096² image already consumes the entire 64 MiB budget.
    for (let count = 0; count < 3; count++) {
      hydrator.setPinnedImages([visible], [nearby, visible]);
      hydrator.hydrateImages([visible, nearby]);
    }
    expect(fetchImage).toHaveBeenCalledTimes(2);
    hydrator.clear();
  });

  it("lets a user prioritize an over-budget visible image without growing the decoded budget or thrashing", async () => {
    const first = image("https://a/first");
    const second = image("https://a/second");
    const fetchImage = vi.fn(async () => ({
      ...cached,
      width: 4096,
      height: 4096,
    }));
    const live = new Set<string>();
    let sequence = 0;
    let maximum = 0;
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      3,
      () => {
        const url = `blob:${++sequence}`;
        live.add(url);
        maximum = Math.max(maximum, live.size);
        return url;
      },
      (url) => live.delete(url),
    );
    hydrator.setPinnedImages([first, second]);
    hydrator.hydrateImages([first, second]);
    await vi.waitFor(() =>
      expect(second.dataset.gripImageState).toBe("capacity"),
    );
    hydrator.retryImage(second);
    hydrator.retryImage(second);
    await vi.waitFor(() => expect(second.src).toBe("blob:2"));
    expect(first.dataset.gripImageState).toBe("capacity");
    expect(first.src).toBe("");
    hydrator.setPinnedImages([first, second]);
    hydrator.hydrateImages([first, second]);
    expect(fetchImage).toHaveBeenCalledTimes(3);
    hydrator.retryImage(first);
    await vi.waitFor(() => expect(first.src).toBe("blob:3"));
    expect(second.dataset.gripImageState).toBe("capacity");
    expect(maximum).toBe(1);
    hydrator.clear();
  });

  it("prioritizes newly visible work while retaining the default 3 RPC, 48 pending URL and 64 entry limits", async () => {
    const nearby = Array.from({ length: 70 }, (_, index) =>
      image(`https://a/${index}`),
    );
    const visible = image("https://a/visible");
    const release: Array<() => void> = [];
    let active = 0;
    let maximumActive = 0;
    const fetchImage = vi.fn(
      (url: string) =>
        new Promise<CachedGuideImage>((resolve) => {
          active++;
          maximumActive = Math.max(maximumActive, active);
          release.push(() => {
            active--;
            resolve(cached);
          });
          void url;
        }),
    );
    const live = new Set<string>();
    let sequence = 0;
    let maximumEntries = 0;
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      3,
      () => {
        const url = `blob:${++sequence}`;
        live.add(url);
        maximumEntries = Math.max(maximumEntries, live.size);
        return url;
      },
      (url) => live.delete(url),
    );
    const pendingCount = () =>
      [...nearby, visible].filter((entry) =>
        ["queued", "loading"].includes(entry.dataset.gripImageState ?? ""),
      ).length;
    hydrator.setPinnedImages([], nearby);
    hydrator.hydrateImages(nearby);
    expect(fetchImage).toHaveBeenCalledTimes(3);
    expect(pendingCount()).toBe(48);
    hydrator.setPinnedImages([visible], [...nearby, visible]);
    hydrator.hydrateImages([visible]);
    expect(pendingCount()).toBe(48);
    release.shift()!();
    await vi.waitFor(() => expect(fetchImage).toHaveBeenCalledTimes(4));
    expect(fetchImage.mock.calls[3]).toEqual(["https://a/visible", false]);
    while (release.length) {
      release.shift()!();
      for (let count = 0; count < 8; count++) await Promise.resolve();
      expect(pendingCount()).toBeLessThanOrEqual(48);
    }
    expect(maximumActive).toBe(3);
    expect(maximumEntries).toBe(64);
    expect(visible.src).not.toBe("");
    hydrator.clear();
    expect(live.size).toBe(0);
  });

  it("rehydrates a reused image node after a guide refresh clears blobs", async () => {
    const target = image("https://a/image");
    const fetchImage = vi.fn(async () => cached);
    let blob = 0;
    const hydrator = new ReaderImageHydrator(
      fetchImage,
      1,
      () => `blob:cached-${++blob}`,
      vi.fn(),
    );

    hydrator.hydrateImages([target]);
    await vi.waitFor(() => expect(target.src).toBe("blob:cached-1"));
    hydrator.clear();
    hydrator.hydrateImages([target]);
    await vi.waitFor(() => expect(target.src).toBe("blob:cached-2"));

    expect(fetchImage).toHaveBeenCalledTimes(2);
    expect(target.src).toBe("blob:cached-2");
  });

  it("drops a late image result before creating a blob after cleanup", async () => {
    let resolveImage!: (value: CachedGuideImage) => void;
    const target = image("https://a/image");
    const revoke = vi.fn();
    const makeObjectUrl = vi.fn(() => "blob:late");
    const hydrator = new ReaderImageHydrator(
      () =>
        new Promise((resolve) => {
          resolveImage = resolve;
        }),
      1,
      makeObjectUrl,
      revoke,
    );

    hydrator.hydrateImages([target]);
    hydrator.clear();
    resolveImage(cached);
    await Promise.resolve();
    await Promise.resolve();

    expect(target.src).toBe("");
    expect(makeObjectUrl).not.toHaveBeenCalled();
    expect(revoke).not.toHaveBeenCalled();
  });
});

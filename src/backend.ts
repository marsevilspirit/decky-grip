import { callable } from "@decky/api";

import type { DownloadedGuide, ReaderPosition } from "./reader/types";

export interface StoredPosition {
  scroll_top: number;
  updated_at_ms: number;
}

export interface PositionSnapshot {
  scrollTop: number;
  updatedAt: number;
}

export type PositionSnapshots = Record<string, PositionSnapshot>;

export interface HotkeyStatus {
  available: boolean;
  button: "L4";
  device: string | null;
  running: boolean;
}

export interface GuideImagePayload {
  mimeType: "image/gif" | "image/jpeg" | "image/png" | "image/webp";
  base64: string;
  fromCache: boolean;
  width: number;
  height: number;
  frameCount?: number;
}

export interface GuideDownloadStatus {
  reimportPublicationId?: string;
  state: "missing" | "partial" | "complete";
  completed: number;
  total: number;
}

export interface CacheClearResult {
  filesRemoved: number;
  bytesRemoved: number;
}

export interface GuideLibraryCache {
  title: string;
  author: string;
  fetchedAt: number;
  sectionTitle: string | null;
  stale: boolean;
}

export interface GuideLibraryEntry {
  appId: string;
  guideId: string;
  updatedAt: number;
  cache: GuideLibraryCache | null;
}

export interface ReaderCacheStats {
  guides: {
    files: number;
    bytes: number;
    diskLimitBytes: number;
    memoryEntries: number;
    memoryBytes: number;
    memoryLimitBytes: number;
  };
  images: {
    files: number;
    diskBytes: number;
    diskLimitBytes: number;
    offlineBytes: number;
    memoryEntries: number;
    memoryBytes: number;
    memoryLimitBytes: number;
  };
}

export interface PositionStoreRepairResult {
  repaired: boolean;
  backup: string | null;
  error?: string;
}

export interface PositionStoresRepairResult {
  positions: PositionStoreRepairResult;
  readerPositions: PositionStoreRepairResult;
}

export const getPositions = callable<[], PositionSnapshots>("get_positions");

export const savePosition = callable<
  [guideKey: string, scrollTop: number],
  StoredPosition
>("save_position");

export const getHotkeyStatus = callable<[], HotkeyStatus>("get_hotkey_status");

export const getGuide = callable<
  [guideId: string, forceRefresh?: boolean],
  DownloadedGuide
>("get_guide");

export const getCachedGuide = callable<
  [guideId: string, background?: boolean],
  DownloadedGuide | null
>("get_cached_guide");

export const getGuideDownloadStatus = callable<
  [guideId: string],
  GuideDownloadStatus
>("get_guide_download_status");

export const getGuidePublication = callable<
  [guideId: string, appId: string],
  string | null
>("get_guide_publication");

export const linkOfflineGuide = callable<
  [guideId: string, appId: string, reimportPublicationId?: string],
  boolean
>("link_offline_guide");

export const getGuideLibrary = callable<
  [appId: string | null],
  GuideLibraryEntry[]
>("get_guide_library");

export const getGuideImage = callable<
  [
    url: string,
    allowDownload?: boolean,
    guideId?: string,
    publicationId?: string,
  ],
  GuideImagePayload | null
>("get_guide_image");

export const prepareGuide = callable<
  [guideId: string, forceRefresh: boolean],
  import("./reader/download").PreparedGuide
>("prepare_guide");
export const captureHeybox = callable<
  [sourceUrl: string, marker: string],
  import("./import/heybox").RenderedHeyboxGuide
>("capture_heybox");
export const cancelHeyboxCapture = callable<[marker: string], void>(
  "cancel_heybox_capture",
);
export interface PhoneImportSession {
  id: string;
  url: string;
  expiresAt: number;
}
export const startPhoneImport = callable<[], PhoneImportSession>(
  "start_phone_import",
);
export const getPhoneImport = callable<
  [sessionId: string],
  { state: "waiting" | "submitted" | "expired"; text?: string }
>("get_phone_import");
export const stopPhoneImport = callable<[sessionId: string], void>(
  "stop_phone_import",
);
export const prepareImportedGuide = callable<
  [
    guide: import("./import/heybox").RenderedHeyboxGuide,
    forceRefresh?: boolean,
  ],
  import("./reader/download").PreparedGuide
>("prepare_imported_guide");
export const commitGuide = callable<
  [guideId: string, token: string],
  DownloadedGuide
>("commit_guide");
export const commitImportedGuide = callable<
  [guideId: string, token: string, appId: string],
  DownloadedGuide
>("commit_imported_guide");
export const discardGuide = callable<[guideId: string, token: string], boolean>(
  "discard_guide",
);

export const refreshGuideImage = callable<
  [guideId: string, token: string, url: string],
  import("./reader/download").GuideImageDownloadResult
>("refresh_guide_image");

export const downloadGuideImage = callable<
  [url: string],
  import("./reader/download").GuideImageDownloadResult
>("download_guide_image");

export const clearGuideCache = callable<[], CacheClearResult>(
  "clear_guide_cache",
);

export const clearImageCache = callable<[], CacheClearResult>(
  "clear_image_cache",
);

export const removeOfflineGuide = callable<[guideId: string], CacheClearResult>(
  "remove_offline_guide",
);

export const setImageCacheLimit = callable<
  [bytes: number],
  ReaderCacheStats["images"]
>("set_image_cache_limit");

export const getReaderCacheStats = callable<[], ReaderCacheStats>(
  "get_reader_cache_stats",
);

export const repairPositionStores = callable<[], PositionStoresRepairResult>(
  "repair_position_stores",
);

export const getReaderPosition = callable<
  [guideKey: string],
  ReaderPosition | null
>("get_reader_position");

export const saveReaderPosition = callable<
  [
    guideKey: string,
    scrollTop: number,
    sectionId: string | null,
    anchorText: string | null,
    anchorOffset: number,
  ],
  ReaderPosition
>("save_reader_position");

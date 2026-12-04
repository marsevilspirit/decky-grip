mod editions;
mod local_input;
mod local_reimport;
mod retire;
use crate::byte_lru::ByteLru;
use crate::guide_html::{
    MAX_LABEL_CHARS, MAX_PAGE_NODES, MAX_PAGE_TEXT_CHARS, MAX_SANITIZED_HTML_BYTES, MAX_SECTIONS,
    heybox_id, localize_guide_images, localized_image_urls, parse_guide_html,
    sanitize_fragment_with_stats, sanitize_import_fragment, source_url as guide_source_url,
    valid_guide_id, valid_resource_id,
};
use crate::guide_images::{GuideImageCache, OrphanImages, StagedImages};
use crate::guide_sources::{Publication, Scope, supersedes_legacy_body};
use crate::reader_positions::ReaderPositionStore;
use crate::storage::{
    AtomicReplaceError, FileSignature, KeyLockPool, ReadError, atomic_replace, lock,
    read_bounded_regular_file, signature, sync_directory,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs::{self, FileTimes, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

pub const MAX_DOWNLOAD_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_IMPORT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CACHE_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_DISK_CACHE_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_MEMORY_CACHE_BYTES: usize = 32 * 1024 * 1024;
const MAX_SUMMARY_CACHE_BYTES: usize = 1024 * 1024;
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
pub const CACHE_MAX_AGE_MS: u64 = 6 * 60 * 60 * 1_000;

const CACHE_SCHEMA_VERSION: u64 = 2;
static PREPARE_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_FUTURE_TIMESTAMP_MS: u64 = 24 * 60 * 60 * 1_000;
const MAX_REDIRECTS: usize = 10;

type Fetcher = dyn Fn(&str, Duration, usize) -> Result<Vec<u8>, GuideError> + Send + Sync;
type Clock = dyn Fn() -> u64 + Send + Sync;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuideErrorKind {
    Capacity,
    Validation,
    Download,
    Parse,
    Cache,
}

#[derive(Debug)]
pub struct GuideError {
    kind: GuideErrorKind,
    message: String,
}

impl GuideError {
    fn new(kind: GuideErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn download(message: impl Into<String>) -> Self {
        Self::new(GuideErrorKind::Download, message)
    }

    pub fn kind(&self) -> GuideErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    fn validation(message: impl Into<String>) -> Self {
        Self::new(GuideErrorKind::Validation, message)
    }

    fn parse(source: impl Error) -> Self {
        Self::new(GuideErrorKind::Parse, source.to_string())
    }

    pub(crate) fn cache(message: impl Into<String>) -> Self {
        Self::new(GuideErrorKind::Cache, message)
    }
}

impl fmt::Display for GuideError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for GuideError {}

struct MemoEntry {
    signature: FileSignature,
    document: Value,
}

type MemoState = ByteLru<MemoEntry>;

impl MemoState {
    fn signature(&self, guide_id: &str) -> Option<FileSignature> {
        Some(self.peek(guide_id)?.signature)
    }

    fn clone_if_signature(
        &mut self,
        guide_id: &str,
        expected: FileSignature,
        updated: FileSignature,
        promote: bool,
    ) -> Option<Value> {
        let entry = self.peek_mut(guide_id)?;
        if entry.signature != expected {
            return None;
        }
        entry.signature = updated;
        let document = entry.document.clone();
        if promote {
            self.touch(guide_id);
        }
        Some(document)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GuideLimits {
    pub max_disk_bytes: usize,
    pub max_memory_bytes: usize,
}

impl Default for GuideLimits {
    fn default() -> Self {
        Self {
            max_disk_bytes: MAX_DISK_CACHE_BYTES,
            max_memory_bytes: MAX_MEMORY_CACHE_BYTES,
        }
    }
}

pub struct GuideReader {
    cache_directory: PathBuf,
    fetcher: Arc<Fetcher>,
    now_ms: Arc<Clock>,
    limits: GuideLimits,
    guide_locks: KeyLockPool,
    memo: Mutex<MemoState>,
    summaries: Mutex<MemoState>,
    disk_lock: Mutex<()>,
    verified_edition_images: Mutex<HashMap<PathBuf, (FileSignature, String)>>,
    generation: Mutex<u64>,
    prepared: Mutex<HashMap<String, PreparedGuide>>,
    #[cfg(test)]
    fail_publish_sync: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    validation_count: AtomicU64,
}

#[derive(Clone, Copy, PartialEq)]
enum CacheRead {
    Body,
    UnretainedBody,
    Summary,
}

pub(crate) struct ImportAssociation<'a> {
    pub(crate) app: &'a str,
    pub(crate) store: &'a ReaderPositionStore,
    pub(crate) apps: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Download,
    Import,
    Refresh,
}

struct PreparedGuide {
    _legacy_pins: Option<fs::File>,
    publication_snapshot: Option<[u8; 32]>,
    imported: bool,
    refresh: Option<Arc<StagedImages>>,
    token: String,
    document: Value,
    generation: u64,
    bytes: usize,
}

impl GuideReader {
    pub fn new(cache_directory: impl Into<PathBuf>) -> Self {
        let agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .https_only(true)
            .build()
            .into();
        Self::with_fetcher(
            cache_directory,
            move |url, timeout, max_bytes| download(&agent, url, timeout, max_bytes),
            system_now_ms,
        )
    }

    pub fn with_fetcher<F, N>(cache_directory: impl Into<PathBuf>, fetcher: F, now_ms: N) -> Self
    where
        F: Fn(&str, Duration, usize) -> Result<Vec<u8>, GuideError> + Send + Sync + 'static,
        N: Fn() -> u64 + Send + Sync + 'static,
    {
        Self::with_fetcher_and_limits(cache_directory, fetcher, now_ms, GuideLimits::default())
    }

    pub fn with_fetcher_and_limits<F, N>(
        cache_directory: impl Into<PathBuf>,
        fetcher: F,
        now_ms: N,
        limits: GuideLimits,
    ) -> Self
    where
        F: Fn(&str, Duration, usize) -> Result<Vec<u8>, GuideError> + Send + Sync + 'static,
        N: Fn() -> u64 + Send + Sync + 'static,
    {
        let reader = Self::build(
            cache_directory.into(),
            Arc::new(fetcher),
            Arc::new(now_ms),
            limits,
        );
        if let Err(error) = crate::edition_files::recover(&reader.cache_directory) {
            eprintln!("grip-sidecar: skipped guide edition recovery: {error}");
        }
        {
            let _disk = lock(&reader.disk_lock);
            reader.prune_to_quota_locked(None);
        }
        reader
    }

    pub(crate) fn for_local_import(directory: PathBuf) -> Self {
        Self::build(
            directory,
            Arc::new(|_, _, _| Err(GuideError::cache("本地导入不使用网络"))),
            Arc::new(system_now_ms),
            GuideLimits::default(),
        )
    }

    fn build(
        cache_directory: PathBuf,
        fetcher: Arc<Fetcher>,
        now_ms: Arc<Clock>,
        limits: GuideLimits,
    ) -> Self {
        Self {
            cache_directory,
            fetcher,
            now_ms,
            limits,
            guide_locks: KeyLockPool::default(),
            memo: Mutex::new(MemoState::default()),
            summaries: Mutex::new(MemoState::default()),
            disk_lock: Mutex::new(()),
            verified_edition_images: Mutex::new(HashMap::new()),
            generation: Mutex::new(0),
            prepared: Mutex::new(HashMap::new()),
            #[cfg(test)]
            fail_publish_sync: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            validation_count: AtomicU64::new(0),
        }
    }

    pub fn get(&self, guide_id: &str, force_refresh: bool) -> Result<Value, GuideError> {
        validate_guide_id(guide_id)?;
        self.guide_locks
            .with(guide_id, || self.get_locked(guide_id, force_refresh))
    }

    pub fn get_cached(&self, guide_id: &str) -> Result<Option<Value>, GuideError> {
        validate_guide_id(guide_id)?;
        let Some(document) = self.read_cache(guide_id)? else {
            return Ok(None);
        };
        let now = (self.now_ms)();
        Ok(Some(with_cache_status(
            &document,
            true,
            is_stale(now, fetched_at(&document)),
        )))
    }

    /// Fetch a candidate without exposing it to readers or replacing the last offline version.
    pub fn prepare(
        &self,
        guide_id: &str,
        force_refresh: bool,
        images: &GuideImageCache,
    ) -> Result<Value, GuideError> {
        validate_guide_id(guide_id)?;
        self.guide_locks.with(guide_id, || {
            let publication = Publication::lock(&self.cache_directory, guide_id, false)
                .map_err(publication_error)?;
            if let Some(p) = &publication {
                if p.record(guide_id).map_err(publication_error)?.is_some()
                    || p.has_floor().map_err(publication_error)?
                {
                    return Err(GuideError::cache("请通过重新导入更新已登记的指南"));
                }
            }
            let generation = *lock(&self.generation);
            let (document, from_cache) = if force_refresh {
                (self.fetch_and_validate(guide_id, (self.now_ms)())?, false)
            } else {
                match self.read_cache(guide_id)? {
                    Some(document) => (document, true),
                    None => (self.fetch_and_validate(guide_id, (self.now_ms)())?, false),
                }
            };
            self.stage(
                document,
                from_cache,
                generation,
                images,
                publication.as_ref(),
                Stage::Download,
            )
        })
    }

    /// Stage untrusted browser output; only commit can publish it after all images are durable.
    pub fn prepare_import(
        &self,
        guide: &Value,
        images: &GuideImageCache,
    ) -> Result<Value, GuideError> {
        self.prepare_import_with_refresh(guide, images, false)
    }

    pub fn prepare_import_with_refresh(
        &self,
        guide: &Value,
        images: &GuideImageCache,
        force_refresh: bool,
    ) -> Result<Value, GuideError> {
        if serde_json::to_vec(guide)
            .map_err(|_| GuideError::validation("导入数据无效"))?
            .len()
            > MAX_IMPORT_BYTES
        {
            return Err(GuideError::validation("导入指南超过 4 MiB 限制"));
        }
        let object = exact_object(
            guide,
            &[
                "guideId",
                "title",
                "author",
                "sourceUrl",
                "sections",
                "imageUrls",
            ],
            "导入指南字段无效",
        )
        .map_err(|error| GuideError::validation(error.message))?;
        let guide_id = object["guideId"]
            .as_str()
            .filter(|id| heybox_id(id).is_some())
            .ok_or_else(|| GuideError::validation("仅支持小黑盒公开文章导入"))?;
        if object["sourceUrl"].as_str() != Some(guide_source_url(guide_id).as_str()) {
            return Err(GuideError::validation("小黑盒文章地址与资源 ID 不匹配"));
        }
        self.guide_locks.with(guide_id, || {
            let generation = *lock(&self.generation);
            let sections = object["sections"]
                .as_array()
                .filter(|sections| !sections.is_empty() && sections.len() <= MAX_SECTIONS)
                .ok_or_else(|| GuideError::validation("导入章节无效或过多"))?;
            let mut document = guide.clone();
            document.as_object_mut().unwrap().remove("imageUrls");
            let mut total_nodes = 0;
            let mut total_text = 0;
            let mut total_html = 0;
            for (index, section) in sections.iter().enumerate() {
                exact_object(section, &["id", "title", "html"], "导入章节字段无效")
                    .map_err(|error| GuideError::validation(error.message))?;
                let raw = section["html"]
                    .as_str()
                    .ok_or_else(|| GuideError::validation("导入正文无效"))?;
                let (html, stats) = sanitize_import_fragment(raw).map_err(GuideError::parse)?;
                total_nodes += stats.nodes;
                total_text += stats.text_chars;
                total_html += stats.output_bytes;
                if total_nodes > MAX_PAGE_NODES
                    || total_text > MAX_PAGE_TEXT_CHARS
                    || total_html > MAX_SANITIZED_HTML_BYTES
                {
                    return Err(GuideError::validation("导入正文超过解析安全限制"));
                }
                document["sections"][index]["html"] = json!(html);
            }
            document["schemaVersion"] = json!(CACHE_SCHEMA_VERSION);
            document["offline"] = json!(false);
            document["fetchedAt"] = json!((self.now_ms)());
            let document = self.validate_cached_document(guide_id, &document)?;
            let manifest = object["imageUrls"]
                .as_array()
                .ok_or_else(|| GuideError::validation("缺少完整图片清单"))?;
            let mut expected = HashSet::new();
            for value in manifest {
                let url = value
                    .as_str()
                    .and_then(|url| crate::guide_images::canonical_image_url(url).ok())
                    .ok_or_else(|| GuideError::validation("导入图片清单无效"))?;
                if !expected.insert(url) {
                    return Err(GuideError::validation("导入图片清单含重复项"));
                }
            }
            if expected != document_image_urls(&document)? {
                return Err(GuideError::validation(
                    "导入正文与完整图片清单不一致，未保存",
                ));
            }
            let publication = Publication::lock(&self.cache_directory, guide_id, true)
                .map_err(publication_error)?;
            self.stage(
                document,
                false,
                generation,
                images,
                publication.as_ref(),
                if force_refresh {
                    Stage::Refresh
                } else {
                    Stage::Import
                },
            )
        })
    }

    fn stage(
        &self,
        document: Value,
        from_cache: bool,
        generation: u64,
        images: &GuideImageCache,
        publication: Option<&Publication>,
        stage: Stage,
    ) -> Result<Value, GuideError> {
        let guide_id = document["guideId"]
            .as_str()
            .expect("validated guide id")
            .to_owned();
        let bytes = serde_json::to_vec(&document)
            .map_err(|_| GuideError::cache("指南无法编码"))?
            .len();
        let _gc_scope = self.gc_scope(publication)?;
        let _disk = lock(&self.disk_lock);
        if generation != *lock(&self.generation) {
            return Err(GuideError::cache("缓存已清理，请重新下载"));
        }
        let mut prepared = lock(&self.prepared);
        // ponytail: byte-bounded staging in memory; persistent resumable manifests only if needed.
        let used: usize = prepared
            .iter()
            .filter(|(id, _)| **id != guide_id)
            .map(|(_, candidate)| candidate.bytes)
            .sum();
        if bytes > MAX_CACHE_BYTES as usize || used + bytes > MAX_MEMORY_CACHE_BYTES {
            return Err(GuideError::cache("正在准备的指南过多，请等待其他下载完成"));
        }
        let publish = publication.is_some_and(Publication::publishes);
        let record = publication
            .map(|p| p.record(&guide_id))
            .transpose()
            .map_err(publication_error)?
            .flatten();
        let floor = publication
            .map(|p| p.has_floor())
            .transpose()
            .map_err(publication_error)?
            .unwrap_or(false);
        if (record.is_some() || floor) && !publish {
            return Err(GuideError::cache("已登记指南需要启用来源发布后重新导入"));
        }
        if stage != Stage::Refresh && (floor || record.as_ref().is_some_and(supersedes_legacy_body))
        {
            return Err(GuideError::cache("请主动重新下载此指南以更新离线图片"));
        }
        // The import dialog always asks to refresh. A guide with no prior
        // content takes the original first-download path, establishing its game.
        let refreshing = stage == Stage::Refresh
            && publish
            && (record.is_some() || floor || self.has_legacy_body(&guide_id)?);
        let refresh = if refreshing {
            Some(Arc::new(
                images
                    .start_refresh(&document_image_urls(&document)?)
                    .map_err(editions::image_error)?,
            ))
        } else {
            None
        };
        let token = format!(
            "{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            PREPARE_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let guide = with_cache_status(
            &document,
            from_cache,
            is_stale((self.now_ms)(), fetched_at(&document)),
        );
        let publication_snapshot = match publication {
            Some(p) => p.current(&guide_id, true).map_err(publication_error)?,
            None => None,
        };
        let legacy_pins = if refresh.is_none() && !document_image_urls(&document)?.is_empty() {
            Some(retire::protect_pins(&self.cache_directory)?)
        } else {
            None
        };
        prepared.insert(
            guide_id,
            PreparedGuide {
                _legacy_pins: legacy_pins,
                publication_snapshot,
                imported: stage != Stage::Download,
                refresh,
                token: token.clone(),
                document,
                generation,
                bytes,
            },
        );
        self.reclaim_images_locked(images, &prepared, OrphanImages::RetryCache);
        let mut result = json!({"token": token, "guide": guide});
        if refreshing {
            result["refreshImages"] = json!(true);
        }
        Ok(result)
    }

    pub fn commit(
        &self,
        guide_id: &str,
        token: &str,
        images: &crate::guide_images::GuideImageCache,
    ) -> Result<Value, GuideError> {
        self.commit_staged(guide_id, token, images, None, false)
    }

    pub(crate) fn commit_staged(
        &self,
        guide_id: &str,
        token: &str,
        images: &GuideImageCache,
        association: Option<ImportAssociation<'_>>,
        check_origin: bool,
    ) -> Result<Value, GuideError> {
        validate_guide_id(guide_id)?;
        self.guide_locks.with(guide_id, || {
            let publication =
                Publication::lock(&self.cache_directory, guide_id, association.is_some())
                    .map_err(publication_error)?;
            let _gc_scope = self.gc_scope(publication.as_ref())?;
            let _disk = lock(&self.disk_lock);
            let mut prepared = lock(&self.prepared);
            let candidate = prepared
                .get(guide_id)
                .filter(|candidate| {
                    candidate.token == token
                        && candidate.generation == *lock(&self.generation)
                        && (!check_origin || candidate.imported == association.is_some())
                })
                .ok_or_else(|| GuideError::cache("下载任务已失效，未替换原指南，请重试"))?;
            let urls = document_image_urls(&candidate.document)?;
            if let Some(publication) = &publication {
                if publication
                    .current(guide_id, false)
                    .map_err(publication_error)?
                    != candidate.publication_snapshot
                {
                    return Err(GuideError::cache("指南发布版本已变更，请重新导入"));
                }
            }
            let publish = publication.as_ref().is_some_and(Publication::publishes);
            if let Some(p) = &publication {
                let previous = p.record(guide_id).map_err(publication_error)?;
                let floor = p.has_floor().map_err(publication_error)?;
                if (previous.is_some() || floor) && !publish {
                    return Err(GuideError::cache(
                        "已登记指南不可用未启用的写方或普通下载令牌更新",
                    ));
                }
                if (floor || previous.as_ref().is_some_and(supersedes_legacy_body))
                    && candidate.refresh.is_none()
                {
                    return Err(GuideError::cache("请主动重新下载此指南以更新离线图片"));
                }
                let migrating =
                    publish && (previous.is_some() || self.has_legacy_body(guide_id)?);
                if let Some(binding) = association
                    .as_ref()
                    .filter(|_| candidate.refresh.is_some() || migrating)
                {
                    let pinned;
                    let staged = match &candidate.refresh {
                        Some(stage) => stage.as_ref(),
                        None => {
                            pinned = images.stage_pinned(&urls).map_err(editions::image_error)?;
                            &pinned
                        }
                    };
                    let updated = self.install_edition(
                        guide_id,
                        &candidate.document,
                        staged,
                        images,
                        p,
                        binding,
                    )?;
                    prepared.remove(guide_id);
                    self.retire_migrated(
                        images,
                        updated["publicationId"].as_str().map(|id| (guide_id, id)),
                    );
                    return Ok(updated);
                }
            }
            let (images_guard, manifest) = images
                .downloaded_guard(&urls, publish)
                .map_err(|error| GuideError::cache(error.message()))?;
            let receipt = association
                .as_ref()
                .filter(|_| publish)
                .map(|a| Publication::ready(guide_id, a.app, &a.apps, manifest))
                .transpose()
                .map_err(publication_error)?;
            let mut document = candidate.document.clone();
            document["offline"] = json!(true);
            if let Some(publication) = &publication {
                publication
                    .before_legacy_write(guide_id)
                    .map_err(publication_error)?;
            }
            let digest = self.write_cache_unlocked(&document, publish)?;
            prepared.remove(guide_id);
            if let Some(ImportAssociation { app, store, .. }) = association {
                let key = format!("{app}:{guide_id}");
                let apps = if publish {
                    store.touch_with_apps(&key, true).map(|(_, apps)| apps)
                } else {
                    store.touch(&key).map(|_| Vec::new())
                }
                .map_err(|error| {
                    GuideError::cache(format!(
                        "图文已保存，但游戏关联记录保存失败，请重试导入：{}",
                        error.message()
                    ))
                })?;
                let receipt = receipt.map(|mut receipt| {
                    receipt["appIds"] = json!(apps);
                    receipt
                });
                if let (Some(publication), Some(receipt), Some(digest)) =
                    (&publication, receipt, digest)
                {
                    publication
                        .publish(receipt, digest)
                        .map_err(publication_error)?;
                }
            }
            drop(images_guard);
            self.retire_migrated(images, None);
            self.reclaim_images_locked(images, &prepared, OrphanImages::OfflineOnly);
            Ok(with_cache_status(&document, true, false))
        })
    }

    pub fn discard(
        &self,
        guide_id: &str,
        token: &str,
        images: &GuideImageCache,
    ) -> Result<bool, GuideError> {
        validate_guide_id(guide_id)?;
        let _gc_scope = self.gc_scope(None)?;
        let _disk = lock(&self.disk_lock);
        let mut prepared = lock(&self.prepared);
        if prepared
            .get(guide_id)
            .is_some_and(|candidate| candidate.token == token)
        {
            prepared.remove(guide_id);
            self.retire_migrated(images, None);
            self.reclaim_images_locked(images, &prepared, OrphanImages::RetryCache);
            return Ok(true);
        }
        Ok(false)
    }

    fn referenced_image_urls_locked(
        &self,
        prepared: &HashMap<String, PreparedGuide>,
        excluding: Option<&str>,
    ) -> Result<HashSet<String>, GuideError> {
        let mut urls = HashSet::new();
        if let Some(entries) = read_cache_directory(&self.cache_directory)? {
            for entry in entries {
                let entry = entry.map_err(|_| GuideError::cache("无法确认共享图片，未清理图片"))?;
                let name = entry.file_name();
                let Some(id) = name
                    .to_str()
                    .and_then(|name| name.strip_suffix(".json"))
                    .filter(|id| valid_resource_id(id))
                else {
                    continue;
                };
                if Some(id) == excluding {
                    continue;
                }
                // Only these legacy bodies reference shared URL images. A withdrawn
                // immutable edition must not block cleanup of unrelated guides.
                let document = self
                    .read_selected_body(id, CacheRead::UnretainedBody, None)?
                    .ok_or_else(|| GuideError::cache("指南缓存已变化，未清理图片"))?;
                urls.extend(document_image_urls(&document)?);
            }
        }
        for (id, candidate) in prepared {
            if Some(id.as_str()) != excluding {
                urls.extend(document_image_urls(&candidate.document)?);
            }
        }
        Ok(urls)
    }

    fn reclaim_images_locked(
        &self,
        images: &GuideImageCache,
        prepared: &HashMap<String, PreparedGuide>,
        policy: OrphanImages,
    ) {
        // ponytail: scan validated bodies on download lifecycle changes, never on the reader-open path.
        let result = self
            .referenced_image_urls_locked(prepared, None)
            .and_then(|urls| {
                images
                    .reclaim_unreferenced(&urls, policy)
                    .map_err(|error| GuideError::cache(error.message()))
            });
        if let Err(error) = result {
            // Cleanup must not report a successfully published guide as a failed update.
            eprintln!("grip-sidecar: skipped unused image cleanup: {error}");
        }
    }

    pub fn cached_summary(
        &self,
        guide_id: &str,
        section_id: Option<&str>,
    ) -> Result<Option<Value>, GuideError> {
        validate_guide_id(guide_id)?;
        let Some(document) = self.read_cache_with_memo(guide_id, CacheRead::Summary)? else {
            return Ok(None);
        };
        let section_title =
            section_id.and_then(|section_id| document["sectionTitles"].get(section_id).cloned());
        Ok(Some(json!({
            "author": document["author"],
            "fetchedAt": document["fetchedAt"],
            "sectionTitle": section_title,
            "stale": is_stale((self.now_ms)(), fetched_at(&document)),
            "title": document["title"],
        })))
    }

    pub fn clear_guide_cache(&self) -> Result<Value, GuideError> {
        let _scope = self.revoke_publications()?;
        let _disk = lock(&self.disk_lock);
        {
            let mut generation = lock(&self.generation);
            *generation = generation.wrapping_add(1);
        }
        lock(&self.prepared).clear();
        let mut files_removed = 0_u64;
        let mut bytes_removed = 0_u64;
        if let Some(entries) = read_cache_directory(&self.cache_directory)? {
            for entry in entries {
                let entry =
                    entry.map_err(|_| GuideError::cache("guide cache could not be inspected"))?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if !managed_cache_name(name) {
                    continue;
                }
                let metadata = match fs::symlink_metadata(entry.path()) {
                    Ok(metadata) => metadata,
                    Err(_) => continue,
                };
                let result = if metadata.is_dir() {
                    fs::remove_dir(entry.path())
                } else {
                    fs::remove_file(entry.path())
                };
                result.map_err(|_| GuideError::cache("guide cache could not be cleared"))?;
                files_removed += 1;
                if metadata.is_file() {
                    bytes_removed = bytes_removed.saturating_add(metadata.len());
                }
            }
        }
        lock(&self.memo).clear();
        lock(&self.summaries).clear();
        Ok(json!({
            "bytesRemoved": bytes_removed,
            "filesRemoved": files_removed,
        }))
    }

    fn gc_scope(&self, held: Option<&Publication>) -> Result<Option<Scope>, GuideError> {
        if held.is_some() {
            Ok(None)
        } else {
            Scope::lock(&self.cache_directory)
                .map(Some)
                .map_err(publication_error)
        }
    }

    pub(crate) fn revoke_publications(&self) -> Result<Scope, GuideError> {
        let scope = Scope::lock(&self.cache_directory).map_err(publication_error)?;
        scope.revoke_all().map_err(publication_error)?;
        Ok(scope)
    }

    pub fn remove_offline_guide(
        &self,
        guide_id: &str,
        images: &crate::guide_images::GuideImageCache,
    ) -> Result<Value, GuideError> {
        validate_guide_id(guide_id)?;
        self.guide_locks.with(guide_id, || {
            let publication = Publication::lock(&self.cache_directory, guide_id, false).map_err(publication_error)?;
            let _gc_scope = self.gc_scope(publication.as_ref())?;
            let _disk = lock(&self.disk_lock);
            let path = self.cache_path(guide_id);
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => Some(metadata),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                _ => {
                    return Err(GuideError::cache(
                        "cached guide could not be removed safely",
                    ));
                }
            };
            let mut prepared = lock(&self.prepared);
            let urls = self.referenced_image_urls_locked(&prepared, Some(guide_id))?;
            if let Some(publication) = &publication {
                publication.pending(guide_id).map_err(publication_error)?;
            }
            let (files_removed, bytes_removed) = if let Some(metadata) = metadata {
                fs::remove_file(path)
                    .map_err(|_| GuideError::cache("cached guide could not be removed"))?;
                lock(&self.memo).remove(guide_id);
                lock(&self.summaries).remove(guide_id);
                sync_directory(&self.cache_directory).map_err(|_| {
                    GuideError::cache(
                        "cached guide was removed but its directory could not be synced",
                    )
                })?;
                (1, metadata.len())
            } else {
                (0, 0)
            };
            lock(&self.memo).remove(guide_id);
            lock(&self.summaries).remove(guide_id);
            prepared.remove(guide_id);
            // Preserve offline images until the body deletion is durable.
            let removed_images = images
                .reclaim_unreferenced(&urls, OrphanImages::All)
                .map_err(|error| GuideError::cache(error.message()))?;
            Ok(json!({
                "bytesRemoved": bytes_removed + removed_images["bytesRemoved"].as_u64().unwrap_or(0),
                "filesRemoved": files_removed + removed_images["filesRemoved"].as_u64().unwrap_or(0),
            }))
        })
    }

    pub fn cache_stats(&self) -> Result<Value, GuideError> {
        let entries = {
            let _disk = lock(&self.disk_lock);
            self.managed_entries_locked()?
        };
        let published =
            crate::edition_files::body_usage(&self.cache_directory).map_err(publication_error)?;
        let memo = lock(&self.memo);
        Ok(json!({
            "bytes": entries.iter().map(|entry| entry.size).sum::<u64>().saturating_add(published.bytes),
            "diskLimitBytes": self.limits.max_disk_bytes as u64,
            "files": (entries.len() as u64).saturating_add(published.files),
            "memoryBytes": memo.bytes() as u64,
            "memoryEntries": memo.len() as u64,
            "memoryLimitBytes": self.limits.max_memory_bytes as u64,
        }))
    }

    fn get_locked(&self, guide_id: &str, force_refresh: bool) -> Result<Value, GuideError> {
        if force_refresh && heybox_id(guide_id).is_some() {
            return Err(GuideError::validation(
                "小黑盒指南需重新导入以更新，已保留本地版本",
            ));
        }
        let cache_generation = *lock(&self.generation);
        let cached = match self.read_cache(guide_id) {
            Ok(cached) => cached,
            Err(error) if force_refresh && error.kind() == GuideErrorKind::Cache => None,
            Err(error) => return Err(error),
        };
        let now = (self.now_ms)();
        if force_refresh
            && cached
                .as_ref()
                .is_some_and(|document| document["offline"] == true)
        {
            return Err(GuideError::cache(
                "已下载指南需通过完整离线更新，未替换原指南",
            ));
        }
        if !force_refresh {
            if let Some(document) = &cached {
                return Ok(with_cache_status(
                    document,
                    true,
                    is_stale(now, fetched_at(document)),
                ));
            }
        }

        let refreshed = self.fetch_and_validate(guide_id, now);
        let validated = match refreshed {
            Ok(document) => document,
            Err(error)
                if matches!(
                    error.kind(),
                    GuideErrorKind::Download | GuideErrorKind::Parse
                ) && cached.is_some() =>
            {
                return Ok(with_cache_status(cached.as_ref().unwrap(), true, true));
            }
            Err(error) => return Err(error),
        };
        self.write_cache(&validated, cache_generation)?;
        Ok(with_cache_status(&validated, false, false))
    }

    fn fetch_and_validate(&self, guide_id: &str, fetched_at_ms: u64) -> Result<Value, GuideError> {
        if heybox_id(guide_id).is_some() {
            return Err(GuideError::validation(
                "小黑盒指南本地内容缺失或需要更新，请重新导入",
            ));
        }
        let body = (self.fetcher)(
            &guide_source_url(guide_id),
            REQUEST_TIMEOUT,
            MAX_DOWNLOAD_BYTES,
        )?;
        if body.len() > MAX_DOWNLOAD_BYTES {
            return Err(GuideError::download(
                "Steam returned an invalid response body",
            ));
        }
        let source = std::str::from_utf8(&body)
            .map_err(|_| GuideError::download("Steam returned guide HTML that was not UTF-8"))?;
        let mut document = parse_guide_html(guide_id, source).map_err(GuideError::parse)?;
        let object = document
            .as_object_mut()
            .expect("parse_guide_html always returns an object");
        object.insert("fetchedAt".into(), json!(fetched_at_ms));
        object.insert("schemaVersion".into(), json!(CACHE_SCHEMA_VERSION));
        object.insert("offline".into(), json!(false));
        self.validate_cached_document(guide_id, &document)
    }

    fn read_cache(&self, guide_id: &str) -> Result<Option<Value>, GuideError> {
        self.read_cache_with_memo(guide_id, CacheRead::Body)
    }

    fn read_cache_without_memoizing(&self, guide_id: &str) -> Result<Option<Value>, GuideError> {
        self.read_cache_with_memo(guide_id, CacheRead::UnretainedBody)
    }

    fn read_cache_with_memo(
        &self,
        guide_id: &str,
        mode: CacheRead,
    ) -> Result<Option<Value>, GuideError> {
        let edition = crate::guide_sources::edition_record(&self.cache_directory, guide_id)
            .map_err(publication_error)?;
        self.read_selected_body(guide_id, mode, edition.as_ref())
    }

    fn read_selected_body(
        &self,
        guide_id: &str,
        mode: CacheRead,
        edition: Option<&Value>,
    ) -> Result<Option<Value>, GuideError> {
        let (memo, limit) = if mode == CacheRead::Summary {
            (&self.summaries, MAX_SUMMARY_CACHE_BYTES)
        } else {
            (&self.memo, self.limits.max_memory_bytes)
        };
        let memoize = mode != CacheRead::UnretainedBody;
        if edition.is_some_and(|r| r["state"] != "ready") {
            return Ok(None);
        }
        let promote_body = mode == CacheRead::Body && edition.is_none();
        // Check clear's generation without holding the disk lock during HTML validation.
        let summary_generation = (mode == CacheRead::Summary).then(|| {
            let _disk = lock(&self.disk_lock);
            *lock(&self.generation)
        });
        let immutable = edition.filter(|r| r["version"] == 2);
        let path = match immutable {
            Some(record) => crate::edition_files::body_path(
                &self.cache_directory,
                guide_id,
                record["publicationId"].as_str().unwrap(),
            )
            .map_err(publication_error)?,
            None => self.cache_path(guide_id),
        };
        let edition_key = edition
            .as_ref()
            .map(|r| format!("{guide_id}:{}:{}", r["publicationId"], r["bodySha256"]));
        let key = edition_key.as_deref().unwrap_or(guide_id);
        for attempt in 0..2 {
            let known = lock(memo).signature(key).or_else(|| {
                (mode == CacheRead::Summary)
                    .then(|| lock(&self.memo).signature(key))
                    .flatten()
            });
            let (payload, signature) =
                match read_bounded_regular_file(&path, MAX_CACHE_BYTES, known) {
                    Ok(value) => value,
                    Err(ReadError::Missing) => {
                        lock(memo).remove(key);
                        return Ok(None);
                    }
                    Err(ReadError::TooLarge) => {
                        lock(memo).remove(key);
                        return Err(GuideError::cache("cached guide exceeds the size limit"));
                    }
                    Err(ReadError::Changed) => {
                        lock(memo).remove(key);
                        if attempt == 0 {
                            continue;
                        }
                        return Err(GuideError::cache("cached guide changed while being read"));
                    }
                    Err(ReadError::Unsafe) => {
                        lock(memo).remove(key);
                        return Err(GuideError::cache("cached guide could not be read safely"));
                    }
                };
            let mut document = match &payload {
                None => {
                    let expected = known.expect("matching signature requires a memo entry");
                    let touched = if promote_body {
                        self.touch_cache_file(guide_id, &path, signature)
                            .unwrap_or(signature)
                    } else {
                        signature
                    };
                    if let Some(document) =
                        lock(memo).clone_if_signature(key, expected, touched, memoize)
                    {
                        return Ok(Some(document));
                    }
                    // A body already validated for this signature can seed the small summary.
                    let body = (mode == CacheRead::Summary)
                        .then(|| {
                            lock(&self.memo).clone_if_signature(key, expected, expected, false)
                        })
                        .flatten();
                    match body {
                        Some(document) => document,
                        None if attempt == 0 => continue,
                        None => {
                            return Err(GuideError::cache("cached guide changed while being read"));
                        }
                    }
                }
                Some(payload) => {
                    if let Some(record) = &edition {
                        if record["bodySha256"].as_str()
                            != Some(&format!("{:x}", Sha256::digest(payload)))
                        {
                            return Err(GuideError::cache("已发布正文校验失败"));
                        }
                    }
                    let parsed: Value = serde_json::from_slice(payload).map_err(|_| {
                        lock(memo).remove(key);
                        GuideError::cache("cached guide could not be read")
                    })?;
                    match self.validate_cached_document(guide_id, &parsed) {
                        Ok(document) => document,
                        Err(error) => {
                            lock(memo).remove(key);
                            return Err(error);
                        }
                    }
                }
            };
            if let Some(record) = immutable {
                document["publicationId"] = record["publicationId"].clone();
            }
            let (document, bytes) = if mode == CacheRead::Summary {
                let document = summary_document(&document);
                let bytes = serde_json::to_vec(&document)
                    .expect("validated summary")
                    .len();
                (document, bytes)
            } else {
                (document, payload.as_ref().unwrap().len())
            };
            if memoize {
                let touched = if promote_body {
                    self.touch_cache_file(guide_id, &path, signature)
                        .unwrap_or(signature)
                } else {
                    signature
                };
                let _disk = summary_generation.map(|_| lock(&self.disk_lock));
                if summary_generation
                    .is_some_and(|generation| generation != *lock(&self.generation))
                {
                    return Ok(Some(document));
                }
                lock(memo).insert(
                    key,
                    MemoEntry {
                        signature: touched,
                        document: document.clone(),
                    },
                    bytes,
                    limit,
                );
            }
            return Ok(Some(document));
        }
        unreachable!("cache reads retry at most once")
    }

    fn validate_cached_document(&self, guide_id: &str, value: &Value) -> Result<Value, GuideError> {
        #[cfg(test)]
        self.validation_count.fetch_add(1, Ordering::Relaxed);
        let legacy = value["schemaVersion"].as_u64() == Some(1);
        let mut fields = vec![
            "schemaVersion",
            "guideId",
            "title",
            "author",
            "sourceUrl",
            "fetchedAt",
            "sections",
        ];
        if !legacy {
            fields.push("offline");
        }
        let object = exact_object(value, &fields, "cached guide has unknown or missing fields")?;
        if !legacy
            && object.get("schemaVersion").and_then(Value::as_u64) != Some(CACHE_SCHEMA_VERSION)
        {
            return Err(GuideError::cache("cached guide uses an unsupported schema"));
        }
        // Old versions did not distinguish downloads from body-only cache. Protect them on upgrade.
        let offline = if legacy {
            true
        } else {
            object
                .get("offline")
                .and_then(Value::as_bool)
                .ok_or_else(|| GuideError::cache("cached guide has an invalid offline flag"))?
        };
        if object.get("guideId").and_then(Value::as_str) != Some(guide_id) {
            return Err(GuideError::cache(
                "cached guide id does not match its file name",
            ));
        }
        if object.get("sourceUrl").and_then(Value::as_str)
            != Some(guide_source_url(guide_id).as_str())
        {
            return Err(GuideError::cache(
                "cached guide contains an invalid source URL",
            ));
        }
        for field in ["title", "author"] {
            let valid = object
                .get(field)
                .and_then(Value::as_str)
                .is_some_and(|value| {
                    !value.is_empty()
                        && value.chars().count() <= MAX_LABEL_CHARS
                        && !contains_control_character(value)
                });
            if !valid {
                return Err(GuideError::cache(format!(
                    "cached guide contains an invalid {field}"
                )));
            }
        }
        let now = (self.now_ms)();
        let fetched_at_ms = object
            .get("fetchedAt")
            .and_then(Value::as_u64)
            .filter(|value| *value <= now.saturating_add(MAX_FUTURE_TIMESTAMP_MS))
            .ok_or_else(|| GuideError::cache("cached guide contains an invalid timestamp"))?;
        let sections = object
            .get("sections")
            .and_then(Value::as_array)
            .filter(|sections| !sections.is_empty() && sections.len() <= MAX_SECTIONS)
            .ok_or_else(|| GuideError::cache("cached guide contains invalid sections"))?;
        let mut normalized_sections = Vec::with_capacity(sections.len());
        let mut identifiers = HashSet::with_capacity(sections.len());
        let mut total_nodes = 0_usize;
        let mut total_text_chars = 0_usize;
        let mut total_html_bytes = 0_usize;
        for section in sections {
            let section = exact_object(
                section,
                &["id", "title", "html"],
                "cached guide contains an invalid section",
            )?;
            let section_id = section
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| GuideError::cache("cached guide contains an invalid section id"))?;
            if !valid_guide_id(section_id) || !identifiers.insert(section_id.to_owned()) {
                return Err(GuideError::cache(
                    "cached guide contains an invalid section id",
                ));
            }
            let title = section
                .get("title")
                .and_then(Value::as_str)
                .filter(|title| !title.is_empty() && title.chars().count() <= MAX_LABEL_CHARS)
                .ok_or_else(|| {
                    GuideError::cache("cached guide contains an invalid section title")
                })?;
            let fragment = section
                .get("html")
                .and_then(Value::as_str)
                .filter(|fragment| fragment.len() <= MAX_DOWNLOAD_BYTES)
                .ok_or_else(|| GuideError::cache("cached guide contains invalid section HTML"))?;
            let (sanitized, stats) = if heybox_id(guide_id).is_some() {
                sanitize_import_fragment(fragment)
            } else {
                sanitize_fragment_with_stats(fragment)
            }
            .map_err(|_| {
                GuideError::cache(
                    "cached guide contains unsupported media or exceeds the HTML parsing budget",
                )
            })?;
            total_nodes = total_nodes.saturating_add(stats.nodes);
            total_text_chars = total_text_chars.saturating_add(stats.text_chars);
            total_html_bytes = total_html_bytes.saturating_add(stats.output_bytes);
            if total_nodes > MAX_PAGE_NODES
                || total_text_chars > MAX_PAGE_TEXT_CHARS
                || total_html_bytes > MAX_SANITIZED_HTML_BYTES
            {
                return Err(GuideError::cache(
                    "cached guide exceeds the HTML parsing budget",
                ));
            }
            if sanitized != fragment {
                return Err(GuideError::cache(
                    "cached guide contains unsafe section HTML",
                ));
            }
            normalized_sections.push(json!({
                "html": fragment,
                "id": section_id,
                "title": title,
            }));
        }
        Ok(json!({
            "author": object["author"],
            "fetchedAt": fetched_at_ms,
            "guideId": guide_id,
            "schemaVersion": CACHE_SCHEMA_VERSION,
            "offline": offline,
            "sections": normalized_sections,
            "sourceUrl": guide_source_url(guide_id),
            "title": object["title"],
        }))
    }

    fn has_legacy_body(&self, guide: &str) -> Result<bool, GuideError> {
        match fs::symlink_metadata(self.cache_path(guide)) {
            Ok(m) if m.is_file() => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            _ => Err(GuideError::cache("原指南缓存异常，无法确认离线版本")),
        }
    }

    fn cache_path(&self, guide_id: &str) -> PathBuf {
        self.cache_directory.join(format!("{guide_id}.json"))
    }

    fn touch_cache_file(
        &self,
        guide_id: &str,
        path: &Path,
        expected: FileSignature,
    ) -> Option<FileSignature> {
        let _disk = lock(&self.disk_lock);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || signature(&metadata) != expected {
            return None;
        }
        let now = SystemTime::now();
        file.set_times(FileTimes::new().set_accessed(now).set_modified(now))
            .ok()?;
        let touched = file.metadata().ok()?;
        if !touched.is_file() || touched.dev() != metadata.dev() || touched.ino() != metadata.ino()
        {
            return None;
        }
        let updated = signature(&touched);
        if let Some(summary) = lock(&self.summaries).peek_mut(guide_id) {
            if summary.signature == expected {
                summary.signature = updated;
            }
        }
        Some(updated)
    }

    fn write_cache(&self, document: &Value, expected_generation: u64) -> Result<(), GuideError> {
        let _disk = lock(&self.disk_lock);
        if *lock(&self.generation) != expected_generation {
            return Ok(());
        }
        self.write_cache_unlocked(document, false).map(|_| ())
    }

    fn write_cache_unlocked(
        &self,
        document: &Value,
        publish: bool,
    ) -> Result<Option<String>, GuideError> {
        let mut payload = serde_json::to_vec(document)
            .map_err(|_| GuideError::cache("cached guide could not be encoded"))?;
        payload.push(b'\n');
        if payload.len() as u64 > MAX_CACHE_BYTES {
            return Err(GuideError::cache(
                "cached guide would exceed the size limit",
            ));
        }
        let cache_path = self.cache_path(
            document["guideId"]
                .as_str()
                .expect("validated document has a guide id"),
        );
        // A rollback link costs no second copy of a large body and survives a failed directory sync.
        let backup = if document["offline"] == true {
            match fs::symlink_metadata(&cache_path) {
                Ok(metadata) if metadata.is_file() => {
                    let backup = self.cache_directory.join(format!(
                        ".guide-{}-{}-{}.previous",
                        document["guideId"].as_str().unwrap(),
                        std::process::id(),
                        PREPARE_COUNTER.fetch_add(1, Ordering::Relaxed)
                    ));
                    fs::hard_link(&cache_path, &backup)
                        .map_err(|_| GuideError::cache("无法保护原指南，未替换，请检查磁盘空间"))?;
                    if sync_directory(&self.cache_directory).is_err() {
                        let _ = fs::remove_file(&backup);
                        return Err(GuideError::cache("无法同步原指南备份，未替换"));
                    }
                    Some(backup)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                _ => return Err(GuideError::cache("原指南文件异常，未替换")),
            }
        } else {
            None
        };
        let replaced = atomic_replace(&cache_path, ".guide-", ".tmp", &payload);
        #[cfg(test)]
        let replaced = if self.fail_publish_sync.swap(false, Ordering::Relaxed) && replaced.is_ok()
        {
            Err(AtomicReplaceError::Durability)
        } else {
            replaced
        };
        if matches!(replaced, Err(AtomicReplaceError::Durability)) && document["offline"] == true {
            lock(&self.memo).remove(document["guideId"].as_str().unwrap());
            lock(&self.summaries).remove(document["guideId"].as_str().unwrap());
            let restored = if let Some(backup) = &backup {
                fs::rename(backup, &cache_path)
            } else {
                fs::remove_file(&cache_path)
            };
            if restored.is_err() {
                return Err(GuideError::cache(
                    "磁盘同步及回滚失败，原指南备份保留在 .previous 文件中，请检查磁盘",
                ));
            }
            let _ = sync_directory(&self.cache_directory);
        }
        if let Some(backup) = &backup {
            let _ = fs::remove_file(backup);
        }
        match replaced {
            Ok(()) => {}
            Err(AtomicReplaceError::Prepare) => {
                return Err(GuideError::cache("could not create a guide cache file"));
            }
            Err(AtomicReplaceError::Replace) => {
                return Err(GuideError::cache(
                    "could not atomically replace guide cache",
                ));
            }
            Err(AtomicReplaceError::Durability) => {
                return Err(GuideError::cache(if document["offline"] == true {
                    "新版正文同步失败，已撤销替换，请检查磁盘"
                } else {
                    "guide cache was replaced but its directory could not be synced"
                }));
            }
        }
        match fs::symlink_metadata(&cache_path) {
            Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_CACHE_BYTES => {
                lock(&self.memo).insert(
                    document["guideId"].as_str().unwrap(),
                    MemoEntry {
                        signature: signature(&metadata),
                        document: document.clone(),
                    },
                    payload.len(),
                    self.limits.max_memory_bytes,
                );
            }
            _ => {
                lock(&self.memo).remove(document["guideId"].as_str().unwrap());
            }
        }
        lock(&self.summaries).remove(document["guideId"].as_str().unwrap());
        self.prune_to_quota_locked(document["guideId"].as_str());
        Ok(publish.then(|| format!("{:x}", Sha256::digest(&payload))))
    }

    fn managed_entries_locked(&self) -> Result<Vec<GuideDiskEntry>, GuideError> {
        let mut managed = Vec::new();
        let Some(entries) = read_cache_directory(&self.cache_directory)? else {
            return Ok(managed);
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(guide_id) = name
                .strip_suffix(".json")
                .filter(|id| valid_resource_id(id))
            else {
                continue;
            };
            let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if metadata.is_file() {
                managed.push(GuideDiskEntry {
                    guide_id: guide_id.to_owned(),
                    path: entry.path(),
                    size: metadata.len(),
                    modified_seconds: metadata.mtime(),
                    modified_nanoseconds: metadata.mtime_nsec(),
                });
            }
        }
        Ok(managed)
    }

    fn prune_to_quota_locked(&self, protected: Option<&str>) {
        let Ok(mut entries) = self.managed_entries_locked() else {
            return;
        };
        entries.sort_by(|left, right| {
            (left.modified_seconds, left.modified_nanoseconds, &left.path).cmp(&(
                right.modified_seconds,
                right.modified_nanoseconds,
                &right.path,
            ))
        });
        let mut total = entries.iter().map(|entry| entry.size).sum::<u64>();
        if total > self.limits.max_disk_bytes as u64 {
            entries.retain(|entry| {
                self.read_cache_without_memoizing(&entry.guide_id)
                    .is_ok_and(|document| {
                        document.is_some_and(|document| document["offline"] == false)
                    })
            });
        }
        while total > self.limits.max_disk_bytes as u64 && !entries.is_empty() {
            let index = entries
                .iter()
                .position(|entry| Some(entry.guide_id.as_str()) != protected)
                .unwrap_or(0);
            let entry = entries.remove(index);
            if fs::remove_file(&entry.path).is_ok() {
                total = total.saturating_sub(entry.size);
                lock(&self.memo).remove(&entry.guide_id);
                lock(&self.summaries).remove(&entry.guide_id);
            }
        }
        let _ = sync_directory(&self.cache_directory);
    }
}

#[derive(Debug)]
struct GuideDiskEntry {
    guide_id: String,
    path: PathBuf,
    size: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
}

fn publication_error(error: io::Error) -> GuideError {
    GuideError::cache(format!("指南来源版本记录失败：{error}"))
}

fn document_image_urls(document: &Value) -> Result<HashSet<String>, GuideError> {
    let mut urls = HashSet::new();
    for section in document["sections"].as_array().expect("validated sections") {
        urls.extend(
            localized_image_urls(&localize_guide_images(section["html"].as_str().unwrap()))
                .map_err(|_| GuideError::cache("无法确认图片引用，未清理图片"))?,
        );
    }
    Ok(urls)
}

fn validate_guide_id(guide_id: &str) -> Result<(), GuideError> {
    if valid_resource_id(guide_id) {
        Ok(())
    } else {
        Err(GuideError::validation(
            "guide_id must be a positive decimal string or heybox-<12 lowercase hex digits>",
        ))
    }
}

fn exact_object<'a>(
    value: &'a Value,
    fields: &[&str],
    message: &'static str,
) -> Result<&'a Map<String, Value>, GuideError> {
    value
        .as_object()
        .filter(|object| {
            object.len() == fields.len() && fields.iter().all(|field| object.contains_key(*field))
        })
        .ok_or_else(|| GuideError::cache(message))
}

fn contains_control_character(value: &str) -> bool {
    value.chars().any(|character| {
        matches!(
            character as u32,
            0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f
        )
    })
}

fn fetched_at(document: &Value) -> u64 {
    document["fetchedAt"]
        .as_u64()
        .expect("cached documents have a valid timestamp")
}

fn summary_document(document: &Value) -> Value {
    let titles: Map<String, Value> = document["sections"]
        .as_array()
        .expect("validated guide sections")
        .iter()
        .map(|section| {
            (
                section["id"].as_str().unwrap().to_owned(),
                section["title"].clone(),
            )
        })
        .collect();
    json!({
        "author": document["author"],
        "fetchedAt": document["fetchedAt"],
        "sectionTitles": titles,
        "title": document["title"],
    })
}

fn is_stale(now: u64, fetched_at_ms: u64) -> bool {
    now.saturating_sub(fetched_at_ms) > CACHE_MAX_AGE_MS
}

fn with_cache_status(document: &Value, from_cache: bool, stale: bool) -> Value {
    let mut result = document
        .as_object()
        .expect("validated guide document is an object")
        .clone();
    result.remove("schemaVersion");
    let localized = document["sections"]
        .as_array()
        .expect("validated guide sections are an array")
        .iter()
        .map(|section| {
            json!({
                "html": localize_guide_images(section["html"].as_str().unwrap()),
                "id": section["id"],
                "title": section["title"],
            })
        })
        .collect();
    result.insert("sections".into(), Value::Array(localized));
    result.insert("fromCache".into(), json!(from_cache));
    result.insert("stale".into(), json!(stale));
    Value::Object(result)
}

fn managed_cache_name(name: &str) -> bool {
    name.strip_suffix(".json").is_some_and(valid_resource_id)
}

fn read_cache_directory(path: &Path) -> Result<Option<fs::ReadDir>, GuideError> {
    match fs::read_dir(path) {
        Ok(entries) => Ok(Some(entries)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err(GuideError::cache("guide cache could not be inspected")),
    }
}

fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn safe_steam_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let password = url.password().unwrap_or_default();
    if url.scheme() != "https"
        || !url.username().is_empty()
        || !password.is_empty()
        || !matches!(url.port(), None | Some(443))
        || !(host == "steamcommunity.com" || host.ends_with(".steamcommunity.com"))
    {
        return None;
    }
    Some(url)
}

fn redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn download(
    agent: &ureq::Agent,
    url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, GuideError> {
    let started = Instant::now();
    let mut current = safe_steam_url(url)
        .ok_or_else(|| GuideError::download("Steam returned an unsafe final URL"))?;
    for redirects in 0..=MAX_REDIRECTS {
        let mut response = agent
            .get(current.as_str())
            // Manual redirects are separate calls; share one end-to-end budget.
            .config()
            .timeout_global(Some(timeout.saturating_sub(started.elapsed())))
            .build()
            .header("Accept", "text/html,application/xhtml+xml")
            .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.5")
            .header("User-Agent", "GRIP/1.0 Steam-Deck local guide reader")
            .call()
            .map_err(|_| GuideError::download("Could not download the Steam guide"))?;
        if redirect_status(response.status().as_u16()) {
            if redirects == MAX_REDIRECTS {
                return Err(GuideError::download("Could not download the Steam guide"));
            }
            let location = response
                .headers()
                .get("Location")
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| GuideError::download("Could not download the Steam guide"))?;
            let redirected = current
                .join(location)
                .ok()
                .and_then(|url| safe_steam_url(url.as_str()))
                .ok_or_else(|| {
                    GuideError::download("Steam redirected the guide to an unsafe URL")
                })?;
            current = redirected;
            continue;
        }
        if safe_steam_url(current.as_str()).is_none() {
            return Err(GuideError::download("Steam returned an unsafe final URL"));
        }
        let mime_type = response
            .body()
            .mime_type()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !matches!(mime_type.as_str(), "text/html" | "application/xhtml+xml") {
            return Err(GuideError::download("Steam returned a non-HTML response"));
        }
        if let Some(length) = response.headers().get("Content-Length") {
            let length = length
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| GuideError::download("Steam returned an invalid Content-Length"))?;
            if length > max_bytes as u64 {
                return Err(GuideError::download(
                    "Steam guide exceeds the download size limit",
                ));
            }
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(max_bytes as u64 + 1)
            .read_to_vec()
            .map_err(|error| {
                let message = if matches!(error, ureq::Error::BodyExceedsLimit(_)) {
                    "Steam guide exceeds the download size limit"
                } else {
                    "Could not download the Steam guide"
                };
                GuideError::download(message)
            })?;
        if body.len() > max_bytes {
            return Err(GuideError::download(
                "Steam guide exceeds the download size limit",
            ));
        }
        return Ok(body);
    }
    unreachable!("redirect loop always returns or continues")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestDirectory, local_http_agent};

    #[test]
    fn downloads_reuse_connections_and_redirects_share_the_body_deadline() {
        let guide_url = "https://steamcommunity.com/sharedfiles/filedetails/?id=123";
        let html_response =
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4\r\n\r\nhtml";
        let (agent, server) = local_http_agent(vec![("", Duration::ZERO, html_response); 2]);
        assert!(download(&agent, guide_url, Duration::ZERO, 4).is_err());
        for url in [
            guide_url,
            "https://steamcommunity.com/sharedfiles/filedetails/?id=456",
        ] {
            assert_eq!(
                download(&agent, url, Duration::from_secs(2), 4).unwrap(),
                b"html"
            );
        }
        assert_eq!(
            server.join().unwrap(),
            1,
            "downloads must share one connection"
        );

        let (agent, server) = local_http_agent(vec![
            (
                "",
                Duration::from_millis(200),
                "HTTP/1.1 302 Found\r\nLocation: /sharedfiles/filedetails/?id=789\r\nContent-Length: 0\r\n\r\n",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4\r\n\r\n",
                Duration::from_millis(200),
                "html",
            ),
        ]);
        assert!(download(&agent, guide_url, Duration::from_millis(300), 4).is_err());
        server.join().unwrap();

        let (agent, server) = local_http_agent(vec![(
            "",
            Duration::ZERO,
            "HTTP/1.1 302 Found\r\nLocation: https://example.com/\r\nContent-Length: 0\r\n\r\n",
        )]);
        assert_eq!(
            download(&agent, guide_url, Duration::from_secs(2), 4)
                .unwrap_err()
                .message(),
            "Steam redirected the guide to an unsafe URL"
        );
        server.join().unwrap();
    }

    fn summary_fixture(id: &str) -> Value {
        json!({
            "author": "author", "fetchedAt": 1, "guideId": id, "schemaVersion": 1,
            "sections": [{"html": "<p>body</p>", "id": "2", "title": "section"}],
            "sourceUrl": guide_source_url(id), "title": "title",
        })
    }

    #[test]
    fn steam_url_policy_matches_the_python_redirect_handler() {
        for safe in [
            "https://steamcommunity.com/a",
            "https://store.steamcommunity.com./a",
            "https://steamcommunity.com:443/a",
        ] {
            assert!(safe_steam_url(safe).is_some(), "{safe}");
        }
        for unsafe_url in [
            "http://steamcommunity.com/a",
            "https://evil.example/a",
            "https://steamcommunity.com.evil.example/a",
            "https://user@steamcommunity.com/a",
            "https://steamcommunity.com:444/a",
        ] {
            assert!(safe_steam_url(unsafe_url).is_none(), "{unsafe_url}");
        }
    }

    #[test]
    fn stale_boundary_is_strict() {
        assert!(!is_stale(CACHE_MAX_AGE_MS, 0));
        assert!(is_stale(CACHE_MAX_AGE_MS + 1, 0));
        assert!(!is_stale(1, 2));
    }

    #[test]
    fn memo_is_a_byte_bounded_lru_and_does_not_restore_cleared_entries() {
        let directory = TestDirectory::new("signature.json");
        fs::write(directory.path(), b"test").unwrap();
        let file_signature = signature(&fs::metadata(directory.path()).unwrap());
        let entry = |bytes| MemoEntry {
            signature: file_signature,
            document: json!({"bytes": bytes}),
        };
        let mut memo = MemoState::default();
        memo.insert("1", entry(4), 4, 8);
        memo.insert("2", entry(4), 4, 8);
        let first_signature = memo.signature("1").unwrap();
        assert!(
            memo.clone_if_signature("1", first_signature, first_signature, true)
                .is_some()
        );

        memo.insert("3", entry(4), 4, 8);

        assert!(memo.peek("1").is_some());
        assert!(memo.peek("2").is_none());
        assert!(memo.peek("3").is_some());
        assert_eq!(memo.bytes(), 8);

        memo.clear();
        assert!(
            memo.clone_if_signature("1", first_signature, first_signature, true)
                .is_none()
        );
        assert!(memo.is_empty());
    }

    #[test]
    fn cached_summary_validates_without_retaining_the_document() {
        let directory = TestDirectory::new("guides");
        let cache_directory = directory.path();
        fs::create_dir(&cache_directory).unwrap();
        let path = cache_directory.join("1.json");
        let mut document = summary_fixture("1");
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let now = Arc::new(AtomicU64::new(1));
        let clock = Arc::clone(&now);
        let reader = GuideReader::with_fetcher(
            cache_directory,
            |_, _, _| unreachable!(),
            move || clock.load(Ordering::Relaxed),
        );

        for _ in 0..20 {
            assert_eq!(
                reader.cached_summary("1", Some("2")).unwrap().unwrap()["sectionTitle"],
                "section"
            );
        }
        assert_eq!(reader.validation_count.load(Ordering::Relaxed), 1);
        assert_eq!(
            reader.cached_summary("1", Some("3")).unwrap().unwrap()["sectionTitle"],
            Value::Null
        );
        assert_eq!(
            reader.cached_summary("1", None).unwrap().unwrap()["stale"],
            false
        );
        now.store(1 + CACHE_MAX_AGE_MS, Ordering::Relaxed);
        assert_eq!(
            reader.cached_summary("1", None).unwrap().unwrap()["stale"],
            false
        );
        now.store(2 + CACHE_MAX_AGE_MS, Ordering::Relaxed);
        assert_eq!(
            reader.cached_summary("1", None).unwrap().unwrap()["stale"],
            true
        );
        assert_eq!(reader.validation_count.load(Ordering::Relaxed), 1);
        assert!(lock(&reader.memo).is_empty());
        assert!(
            !lock(&reader.summaries)
                .peek("1")
                .unwrap()
                .document
                .to_string()
                .contains("html")
        );

        document["title"] = json!("other"); // Same-length rewrite must invalidate the signature.
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert_eq!(
            reader.cached_summary("1", None).unwrap().unwrap()["title"],
            "other"
        );
        assert_eq!(reader.validation_count.load(Ordering::Relaxed), 2);

        let replacement = path.with_extension("replacement");
        document["title"] = json!("fresh");
        fs::write(&replacement, serde_json::to_vec(&document).unwrap()).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        OpenOptions::new()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(FileTimes::new().set_modified(modified))
            .unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            reader.cached_summary("1", None).unwrap().unwrap()["title"],
            "fresh"
        );
        assert_eq!(reader.validation_count.load(Ordering::Relaxed), 3);

        document["sections"][0]["html"] = json!("<script>unsafe</script>");
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(reader.cached_summary("1", None).is_err());
        assert!(lock(&reader.memo).is_empty());
        assert!(lock(&reader.summaries).is_empty());
        fs::write(&path, serde_json::to_vec(&summary_fixture("1")).unwrap()).unwrap();
        assert!(reader.cached_summary("1", None).unwrap().is_some());
        fs::write(&path, b"broken json").unwrap();
        assert!(reader.cached_summary("1", None).is_err());
        assert!(lock(&reader.summaries).is_empty());
        fs::write(&path, serde_json::to_vec(&summary_fixture("1")).unwrap()).unwrap();
        assert!(reader.cached_summary("1", None).unwrap().is_some());
        fs::remove_file(&path).unwrap();
        assert!(reader.cached_summary("1", None).unwrap().is_none());
        assert!(lock(&reader.summaries).is_empty());

        let outside = directory.0.join("outside.json");
        let bytes = serde_json::to_vec(&summary_fixture("1")).unwrap();
        fs::write(&outside, &bytes).unwrap();
        fs::write(&path, &bytes).unwrap();
        reader.cached_summary("1", None).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert!(reader.cached_summary("1", None).is_err());
        assert!(lock(&reader.summaries).is_empty());
        assert_eq!(fs::read(outside).unwrap(), bytes);
    }

    #[test]
    fn summary_lru_is_byte_bounded_and_never_retains_html() {
        let directory = TestDirectory::new("guides");
        fs::create_dir(directory.path()).unwrap();
        let reader = GuideReader::with_fetcher(directory.path(), |_, _, _| unreachable!(), || 1);
        let load = |id: usize, sections: usize| {
            let id = id.to_string();
            let mut document = summary_fixture(&id);
            document["sections"] = json!((1..=sections).map(|section| json!({
                "id": section.to_string(), "title": "x".repeat(MAX_LABEL_CHARS), "html": "<p>body</p>",
            })).collect::<Vec<_>>());
            fs::write(
                reader.cache_path(&id),
                serde_json::to_vec(&document).unwrap(),
            )
            .unwrap();
            reader.cached_summary(&id, None).unwrap().unwrap();
        };
        load(1, 32);
        let entry_bytes = lock(&reader.summaries).bytes();
        let capacity = MAX_SUMMARY_CACHE_BYTES / entry_bytes;
        assert!(capacity > 1);
        for id in 2..=capacity {
            load(id, 32);
        }
        reader.cached_summary("1", None).unwrap();
        load(capacity + 1, 32);
        {
            let memo = lock(&reader.summaries);
            assert!(memo.bytes() <= MAX_SUMMARY_CACHE_BYTES);
            assert!(memo.peek("1").is_some());
            assert!(memo.peek("2").is_none());
        }
        load(99, MAX_SECTIONS); // An individually oversized summary is served but not retained.
        assert!(lock(&reader.summaries).peek("99").is_none());
        assert!(lock(&reader.summaries).bytes() <= MAX_SUMMARY_CACHE_BYTES);
        assert!(lock(&reader.memo).is_empty());
    }

    #[test]
    fn summary_reuses_a_validated_body_and_invalidates_after_publication_removal_and_clear() {
        let directory = TestDirectory::new("guides");
        let reader = GuideReader::with_fetcher(directory.path(), |_, _, _| unreachable!(), || 1);
        let images = GuideImageCache::new(directory.0.join("images"));
        let mut document = summary_fixture("1");
        reader.write_cache_unlocked(&document, false).unwrap();
        reader.cached_summary("1", None).unwrap();
        assert_eq!(reader.validation_count.load(Ordering::Relaxed), 0);
        reader.get_cached("1").unwrap(); // Touching the body LRU does not invalidate its summary.
        reader.cached_summary("1", None).unwrap();
        assert_eq!(reader.validation_count.load(Ordering::Relaxed), 0);
        document["title"] = json!("new");
        reader.write_cache_unlocked(&document, false).unwrap();
        assert!(lock(&reader.summaries).is_empty());
        assert_eq!(
            reader.cached_summary("1", None).unwrap().unwrap()["title"],
            "new"
        );
        reader.remove_offline_guide("1", &images).unwrap();
        assert!(lock(&reader.summaries).is_empty());
        assert!(reader.cached_summary("1", None).unwrap().is_none());
        reader.write_cache_unlocked(&document, false).unwrap();
        reader.cached_summary("1", None).unwrap();
        reader.clear_guide_cache().unwrap();
        assert!(lock(&reader.summaries).is_empty());
        assert!(lock(&reader.memo).is_empty());
        assert!(reader.cached_summary("1", None).unwrap().is_none());
    }

    #[test]
    fn clear_during_summary_validation_does_not_repopulate_the_summary_memo() {
        use std::sync::mpsc;
        use std::thread;
        let directory = TestDirectory::new("guides");
        fs::create_dir(directory.path()).unwrap();
        fs::write(
            directory.path().join("1.json"),
            serde_json::to_vec(&summary_fixture("1")).unwrap(),
        )
        .unwrap();
        let (started, ready) = mpsc::channel();
        let (resume, proceed) = mpsc::channel();
        let proceed = Mutex::new(proceed);
        let block = std::sync::atomic::AtomicBool::new(true);
        let reader = Arc::new(GuideReader::with_fetcher(
            directory.path(),
            |_, _, _| unreachable!(),
            move || {
                if block.swap(false, Ordering::Relaxed) {
                    started.send(()).unwrap();
                    proceed
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                1
            },
        ));
        let reading = Arc::clone(&reader);
        let worker = thread::spawn(move || reading.cached_summary("1", None));
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        reader.clear_guide_cache().unwrap();
        resume.send(()).unwrap();
        assert!(worker.join().unwrap().unwrap().is_some()); // A validated in-flight snapshot may finish.
        assert!(lock(&reader.summaries).is_empty());
        assert!(lock(&reader.memo).is_empty());
        assert!(reader.cached_summary("1", None).unwrap().is_none());
    }

    #[test]
    fn failed_publication_sync_restores_old_bytes_and_memo_or_removes_a_new_body() {
        let directory = TestDirectory::new("guide-rollback");
        let reader = GuideReader::with_fetcher(directory.path(), |_, _, _| unreachable!(), || 1);
        let mut document = json!({"schemaVersion": 2, "offline": true, "guideId": "1", "title": "Old", "author": "A", "fetchedAt": 1,
            "sourceUrl": "https://steamcommunity.com/sharedfiles/filedetails/?id=1&l=schinese",
            "sections": [{"id": "1", "title": "Chapter", "html": "<p>old body</p>"}]});
        reader.write_cache_unlocked(&document, false).unwrap();
        let path = reader.cache_path("1");
        let original = fs::read(&path).unwrap();
        assert_eq!(reader.get_cached("1").unwrap().unwrap()["title"], "Old");
        document["title"] = json!("New");
        reader.fail_publish_sync.store(true, Ordering::Relaxed);
        assert!(reader.write_cache_unlocked(&document, false).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(reader.get_cached("1").unwrap().unwrap()["title"], "Old");
        document["guideId"] = json!("2");
        document["sourceUrl"] =
            json!("https://steamcommunity.com/sharedfiles/filedetails/?id=2&l=schinese");
        reader.fail_publish_sync.store(true, Ordering::Relaxed);
        assert!(reader.write_cache_unlocked(&document, false).is_err());
        assert!(!reader.cache_path("2").exists());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}

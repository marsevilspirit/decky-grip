use crate::guide_html::localized_image_urls;
use crate::guide_images::{GuideImageCache, ImageError, ImageErrorKind};
use crate::guides::{GuideError, GuideErrorKind, GuideReader};
use crate::hotkey::{HotkeyEvent, L4HotkeyMonitor};
use crate::import_sessions::{CaptureJob, ImportSessions};
use crate::positions::{MAX_POSITIONS, PositionStore, valid_id};
use crate::protocol::{
    MAX_REQUEST_BYTES, dispatch, empty_params, params_with_fields, protocol_info, request_fields,
};
use crate::reader_positions::ReaderPositionStore;
use crate::storage::{StoreError, lock};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const QUEUE_CAPACITY: usize = 64;
// Images and CEF captures share three slots; keep one for foreground/cancel work.
const GENERAL_WORKERS: usize = 4;
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(50);
const GUIDE_LIBRARY_LIMIT: usize = 20;
const MAX_IMPORT_REQUEST_BYTES: usize = crate::guides::MAX_IMPORT_BYTES + MAX_REQUEST_BYTES;

enum Work {
    Request(Value),
    Capture(Value, CaptureJob),
    Ready(Value),
}

#[derive(Default)]
struct GeneralState {
    requests: VecDeque<Work>,
    active_guides: HashSet<String>,
    active_background: usize,
    closed: bool,
}

#[derive(Default)]
struct GeneralQueue {
    state: Mutex<GeneralState>,
    ready: Condvar,
    space: Condvar,
}

impl GeneralQueue {
    fn send(&self, work: Work) -> Result<(), ()> {
        let mut state = lock(&self.state);
        while state.requests.len() >= QUEUE_CAPACITY && !state.closed {
            state = self
                .space
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if state.closed {
            return Err(());
        }
        state.requests.push_back(work);
        self.ready.notify_one();
        Ok(())
    }

    fn recv(&self) -> Option<(Work, Option<String>, bool)> {
        let mut state = lock(&self.state);
        loop {
            // ponytail: scan at most 64 jobs; index queues only if this fixed bound grows.
            let runnable = state.requests.iter().position(|work| {
                (!is_background_request(work) || state.active_background < GENERAL_WORKERS - 1)
                    && guide_request_id(work)
                        .is_none_or(|guide_id| !state.active_guides.contains(guide_id))
            });
            if let Some(index) = runnable {
                let work = state.requests.remove(index).expect("request index exists");
                let guide_id = guide_request_id(&work).map(str::to_owned);
                let background_request = is_background_request(&work);
                state.active_background += usize::from(background_request);
                if let Some(guide_id) = &guide_id {
                    state.active_guides.insert(guide_id.clone());
                }
                self.space.notify_one();
                return Some((work, guide_id, background_request));
            }
            if state.closed && state.requests.is_empty() {
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn complete(&self, guide_id: Option<&str>, background_request: bool) {
        let mut state = lock(&self.state);
        if let Some(guide_id) = guide_id {
            state.active_guides.remove(guide_id);
        }
        state.active_background -= usize::from(background_request);
        self.ready.notify_all();
    }

    fn close(&self) {
        lock(&self.state).closed = true;
        self.ready.notify_all();
        self.space.notify_all();
    }
}

struct GeneralLease<'a> {
    queue: &'a GeneralQueue,
    guide_id: Option<String>,
    background_request: bool,
}

struct GeneralServices {
    monitor: Arc<Mutex<L4HotkeyMonitor>>,
    guides: Arc<GuideReader>,
    images: Arc<GuideImageCache>,
    reader_store: ReaderPositionStore,
    imports: Arc<ImportSessions>,
}

impl Drop for GeneralLease<'_> {
    fn drop(&mut self) {
        self.queue
            .complete(self.guide_id.as_deref(), self.background_request);
    }
}

fn is_background_request(work: &Work) -> bool {
    matches!(work, Work::Capture(..))
        || matches!(work, Work::Request(request) if request_fields(request)
        .is_ok_and(|(method, _)| matches!(method, "images.get" | "images.download" | "guides.refresh_image" | "guides.get_published_image" | "guides.download_status")))
}

fn guide_request_id(work: &Work) -> Option<&str> {
    let Work::Request(request) = work else {
        return None;
    };
    let (method, params) = request_fields(request).ok()?;
    if method == "guides.prepare_import" {
        return params?.get("guide")?.get("guideId")?.as_str();
    }
    if !matches!(
        method,
        "guides.get"
            | "guides.get_cached"
            | "guides.get_publication"
            | "guides.link_offline"
            | "guides.remove_offline"
            | "guides.prepare"
            | "guides.commit"
            | "guides.commit_import"
            | "guides.discard"
    ) {
        return None;
    }
    params?.as_object()?.get("guide_id")?.as_str()
}

enum RequestError {
    Store(StoreError),
    Guide(GuideError),
    Image(ImageError),
}

impl From<StoreError> for RequestError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

fn response_for_request(
    request: &Value,
    dispatcher: impl FnOnce(&str, Option<&Value>) -> Result<Value, RequestError>,
) -> Value {
    let id = request
        .as_object()
        .and_then(|object| object.get("id"))
        .cloned()
        .unwrap_or(Value::Null);
    match request_fields(request)
        .map_err(RequestError::Store)
        .and_then(|(method, params)| dispatcher(method, params))
    {
        Ok(result) => json!({"id": id, "ok": true, "result": result}),
        Err(error) => error_response(id, error),
    }
}

fn error_response(id: Value, error: RequestError) -> Value {
    let (kind, message) = match &error {
        RequestError::Store(StoreError::Validation(message)) => ("validation", *message),
        RequestError::Store(StoreError::Storage(message)) => ("storage", *message),
        RequestError::Store(StoreError::Durability(message)) => ("durability", *message),
        RequestError::Store(StoreError::Protocol(message)) => ("protocol", *message),
        RequestError::Guide(error) => (guide_error_kind(error.kind()), error.message()),
        RequestError::Image(error) => (image_error_kind(error.kind()), error.message()),
    };
    json!({"error": {"kind": kind, "message": message}, "id": id, "ok": false})
}

fn image_error_kind(kind: ImageErrorKind) -> &'static str {
    match kind {
        ImageErrorKind::Validation => "validation",
        ImageErrorKind::Download => "download",
        ImageErrorKind::Capacity => "capacity",
    }
}

fn guide_error_kind(kind: GuideErrorKind) -> &'static str {
    match kind {
        GuideErrorKind::Validation => "validation",
        GuideErrorKind::Download => "download",
        GuideErrorKind::Parse => "parse",
        GuideErrorKind::Cache => "cache",
        GuideErrorKind::Capacity => "capacity",
    }
}

fn invalid_json_response() -> Value {
    json!({
        "error": {"kind": "protocol", "message": "request is not valid JSON"},
        "id": null,
        "ok": false,
    })
}

fn is_store_request(request: &Value) -> bool {
    request_fields(request).is_ok_and(|(method, _)| {
        method.starts_with("positions.") || method.starts_with("reader_positions.")
    })
}

fn dispatch_general(
    monitor: &Arc<Mutex<L4HotkeyMonitor>>,
    guides: &Arc<GuideReader>,
    images: &Arc<GuideImageCache>,
    reader_store: &ReaderPositionStore,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, RequestError> {
    match method {
        "ping" => {
            empty_params(params)?;
            Ok(protocol_info())
        }
        "hotkey.status" => {
            empty_params(params)?;
            let status = lock(monitor).status();
            Ok(json!({
                "available": status.available,
                "button": status.button,
                "device": status.device,
                "running": status.running,
            }))
        }
        "guides.prepare_import" => {
            if params.is_some_and(|value| value.get("force_refresh").is_some()) {
                let object = params_with_fields(params, &["guide", "force_refresh"])?;
                let refresh = object["force_refresh"]
                    .as_bool()
                    .ok_or(StoreError::Validation("force_refresh must be a boolean"))?;
                return guides
                    .prepare_import_with_refresh(&object["guide"], images, refresh)
                    .map_err(RequestError::Guide);
            }
            let object = params_with_fields(params, &["guide"])?;
            guides
                .prepare_import(&object["guide"], images)
                .map_err(RequestError::Guide)
        }
        "guides.get" | "guides.prepare" => {
            let object = params_with_fields(params, &["guide_id", "force_refresh"])?;
            let guide_id =
                object
                    .get("guide_id")
                    .and_then(Value::as_str)
                    .ok_or(StoreError::Validation(
                        "guide_id must be a positive decimal string",
                    ))?;
            let force_refresh = object
                .get("force_refresh")
                .and_then(Value::as_bool)
                .ok_or(StoreError::Validation("force_refresh must be a boolean"))?;
            if method == "guides.prepare" {
                guides
                    .prepare(guide_id, force_refresh, images)
                    .map_err(RequestError::Guide)
            } else {
                guides
                    .get(guide_id, force_refresh)
                    .map_err(RequestError::Guide)
            }
        }
        "guides.commit" | "guides.commit_import" | "guides.discard" => {
            let fields: &[&str] = if method == "guides.commit_import" {
                &["guide_id", "token", "app_id"]
            } else {
                &["guide_id", "token"]
            };
            let object = params_with_fields(params, fields)?;
            let guide_id = object["guide_id"].as_str().ok_or(StoreError::Validation(
                "guide_id must be a positive decimal string",
            ))?;
            let token = object["token"]
                .as_str()
                .filter(|token| !token.is_empty() && token.len() <= 128)
                .ok_or(StoreError::Validation(
                    "token must be a nonempty string of at most 128 bytes",
                ))?;
            if method == "guides.commit_import" {
                let app_id = object["app_id"].as_str().filter(|id| valid_id(id)).ok_or(
                    StoreError::Validation("app_id must be a positive decimal string"),
                )?;
                let guide_key = format!("{app_id}:{guide_id}");
                crate::reader_positions::validate_guide_key(&guide_key)?;
                // Reject invalid/corrupt association storage before publishing. The
                // final touch reads again under flock, preserving concurrent scrolls.
                let apps = if crate::guide_sources::enabled()
                    && crate::guide_html::heybox_id(guide_id).is_some()
                {
                    reader_store.import_apps(&guide_key)?
                } else {
                    reader_store.get(&guide_key)?;
                    Vec::new()
                };
                let association = crate::guides::ImportAssociation {
                    app: app_id,
                    store: reader_store,
                    apps,
                };
                guides
                    .commit_staged(guide_id, token, images, Some(association), true)
                    .map_err(RequestError::Guide)
            } else if method == "guides.commit" {
                guides
                    .commit_staged(guide_id, token, images, None, true)
                    .map_err(RequestError::Guide)
            } else {
                guides
                    .discard(guide_id, token, images)
                    .map(Value::Bool)
                    .map_err(RequestError::Guide)
            }
        }
        "guides.get_cached" | "guides.download_status" => {
            let object = params_with_fields(params, &["guide_id"])?;
            let guide_id =
                object
                    .get("guide_id")
                    .and_then(Value::as_str)
                    .ok_or(StoreError::Validation(
                        "guide_id must be a positive decimal string",
                    ))?;
            let guide = guides.get_cached(guide_id).map_err(RequestError::Guide)?;
            if method == "guides.get_cached" {
                return Ok(guide.unwrap_or(Value::Null));
            }
            let Some(guide) = guide else {
                let mut status = json!({"state": "missing", "completed": 0, "total": 0});
                if let Some(id) = guides
                    .reimport_publication_id(guide_id)
                    .map_err(RequestError::Guide)?
                {
                    status["reimportPublicationId"] = json!(id);
                }
                return Ok(status);
            };
            let mut urls = HashSet::new();
            for section in guide["sections"]
                .as_array()
                .expect("validated guide sections")
            {
                urls.extend(
                    localized_image_urls(section["html"].as_str().expect("validated HTML"))
                        .map_err(|_| {
                            StoreError::Storage("cached guide images could not be inspected")
                        })?,
                );
            }
            let completed = if let Some(publication_id) = guide["publicationId"].as_str() {
                guides
                    .published_image_count(guide_id, publication_id, &urls)
                    .map_err(RequestError::Guide)?
            } else {
                let mut completed = 0;
                for url in &urls {
                    completed +=
                        usize::from(images.is_downloaded(url).map_err(RequestError::Image)?);
                }
                completed
            };
            Ok(json!({
                "state": if completed == urls.len() && guide["offline"] == true { "complete" } else { "partial" },
                "completed": completed,
                "total": urls.len(),
            }))
        }
        "guides.link_offline" | "guides.get_publication" => {
            let fields: &[&str] = if method == "guides.link_offline"
                && params.is_some_and(|p| p.get("reimport_publication_id").is_some())
            {
                &["guide_id", "app_id", "reimport_publication_id"]
            } else {
                &["guide_id", "app_id"]
            };
            let object = params_with_fields(params, fields)?;
            let reimport_id = object
                .get("reimport_publication_id")
                .map(|v| {
                    v.as_str()
                        .filter(|id| {
                            id.len() == 32
                                && id
                                    .bytes()
                                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                        })
                        .ok_or(StoreError::Validation("invalid reimport_publication_id"))
                })
                .transpose()?;
            let guide_id = object["guide_id"]
                .as_str()
                .ok_or(StoreError::Validation("invalid guide_id"))?;
            let app_id = object["app_id"]
                .as_str()
                .ok_or(StoreError::Validation("invalid app_id"))?;
            crate::reader_positions::validate_guide_key(&format!("{app_id}:{guide_id}"))?;
            if method == "guides.get_publication" {
                return guides
                    .reader_publication(guide_id, app_id)
                    .map(|id| json!(id))
                    .map_err(RequestError::Guide);
            }
            guides
                .link_offline(guide_id, app_id, reader_store, images, reimport_id)
                .map(Value::Bool)
                .map_err(RequestError::Guide)
        }
        "guides.list" => {
            let object = params_with_fields(params, &["app_id"])?;
            let app_id = match object.get("app_id").expect("app_id was checked") {
                Value::Null => None,
                Value::String(app_id) if valid_id(app_id) => Some(app_id.as_str()),
                _ => {
                    return Err(StoreError::Validation(
                        "app_id must be null or a positive decimal string",
                    )
                    .into());
                }
            };
            let mut entries = Vec::new();
            for entry in reader_store.recent(app_id, MAX_POSITIONS)? {
                let Some(cache) = guides
                    .cached_summary(&entry.guide_id, entry.section_id.as_deref())
                    .map_err(RequestError::Guide)?
                else {
                    continue;
                };
                entries.push(json!({
                    "appId": entry.app_id,
                    "cache": cache,
                    "guideId": entry.guide_id,
                    "updatedAt": entry.updated_at_ms,
                }));
                if entries.len() == GUIDE_LIBRARY_LIMIT {
                    break;
                }
            }
            Ok(Value::Array(entries))
        }
        "guides.clear" => {
            empty_params(params)?;
            guides.clear_guide_cache().map_err(RequestError::Guide)
        }
        "guides.remove_offline" => {
            let object = params_with_fields(params, &["guide_id"])?;
            let guide_id =
                object
                    .get("guide_id")
                    .and_then(Value::as_str)
                    .ok_or(StoreError::Validation(
                        "guide_id must be a positive decimal string",
                    ))?;
            guides
                .remove_offline_guide(guide_id, images)
                .map_err(RequestError::Guide)
        }
        "guides.stats" => {
            empty_params(params)?;
            guides.cache_stats().map_err(RequestError::Guide)
        }
        "guides.refresh_image" => {
            let object = params_with_fields(params, &["guide_id", "token", "url"])?;
            let guide_id = object["guide_id"]
                .as_str()
                .ok_or(StoreError::Validation("invalid guide_id"))?;
            let token = object["token"]
                .as_str()
                .ok_or(StoreError::Validation("invalid token"))?;
            let url = object["url"]
                .as_str()
                .ok_or(StoreError::Validation("invalid image URL"))?;
            Ok(json!(
                guides
                    .refresh_image(guide_id, token, url, images)
                    .map_err(RequestError::Guide)?
            ))
        }
        "guides.get_published_image" => {
            let object = params_with_fields(params, &["guide_id", "publication_id", "url"])?;
            let guide_id = object["guide_id"]
                .as_str()
                .ok_or(StoreError::Validation("invalid guide_id"))?;
            let publication_id = object["publication_id"]
                .as_str()
                .ok_or(StoreError::Validation("invalid publication_id"))?;
            let url = object["url"]
                .as_str()
                .ok_or(StoreError::Validation("invalid image URL"))?;
            Ok(guides
                .get_published_image(guide_id, publication_id, url, images)
                .map_err(RequestError::Guide)?
                .unwrap_or(Value::Null))
        }
        "images.get" => {
            let object = params_with_fields(params, &["url", "allow_download"])?;
            let url = object
                .get("url")
                .and_then(Value::as_str)
                .ok_or(StoreError::Validation("image URL is invalid"))?;
            let allow_download = object
                .get("allow_download")
                .and_then(Value::as_bool)
                .ok_or(StoreError::Validation("allow_download must be a boolean"))?;
            Ok(images
                .get(url, allow_download)
                .map_err(RequestError::Image)?
                .unwrap_or(Value::Null))
        }
        "images.download" => {
            let object = params_with_fields(params, &["url"])?;
            let url = object
                .get("url")
                .and_then(Value::as_str)
                .ok_or(StoreError::Validation("image URL is invalid"))?;
            Ok(json!(images.download(url).map_err(RequestError::Image)?))
        }
        "images.clear" => {
            empty_params(params)?;
            let _scope = guides.revoke_publications().map_err(RequestError::Guide)?;
            Ok(images.clear())
        }
        "images.set_limit" => {
            let object = params_with_fields(params, &["bytes"])?;
            let bytes = object
                .get("bytes")
                .and_then(Value::as_u64)
                .ok_or(StoreError::Validation("图片额度必须是正整数"))?;
            images.set_disk_limit(bytes).map_err(RequestError::Image)
        }
        "reader_cache.stats" => {
            empty_params(params)?;
            Ok(json!({
                "guides": guides.cache_stats().map_err(RequestError::Guide)?,
                "images": images.stats(),
            }))
        }
        _ => Err(StoreError::Protocol("unknown method").into()),
    }
}

fn write_message<W: Write>(writer: &Arc<Mutex<&mut W>>, message: &Value) -> io::Result<()> {
    let mut writer = lock(writer);
    serde_json::to_writer(&mut **writer, message)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn record_writer_failure(errors: &SyncSender<io::Error>, failed: &AtomicBool, error: io::Error) {
    if !failed.swap(true, Ordering::AcqRel) {
        let _ = errors.try_send(error);
    }
}

fn write_or_stop<W: Write>(
    writer: &Arc<Mutex<&mut W>>,
    message: &Value,
    errors: &SyncSender<io::Error>,
    failed: &AtomicBool,
) -> bool {
    match write_message(writer, message) {
        Ok(()) => true,
        Err(error) => {
            record_writer_failure(errors, failed, error);
            false
        }
    }
}

fn store_worker<W: Write>(
    requests: Receiver<Work>,
    store: PositionStore,
    reader_store: ReaderPositionStore,
    writer: Arc<Mutex<&mut W>>,
    errors: SyncSender<io::Error>,
    failed: Arc<AtomicBool>,
) {
    while let Ok(work) = requests.recv() {
        if failed.load(Ordering::Acquire) {
            break;
        }
        let response = match work {
            Work::Request(request) => response_for_request(&request, |method, params| {
                dispatch(&store, &reader_store, method, params).map_err(RequestError::Store)
            }),
            Work::Ready(response) => response,
            Work::Capture(..) => unreachable!("captures use the general queue"),
        };
        if !write_or_stop(&writer, &response, &errors, &failed) {
            break;
        }
    }
}

fn general_worker<W: Write>(
    requests: Arc<GeneralQueue>,
    services: Arc<GeneralServices>,
    writer: Arc<Mutex<&mut W>>,
    errors: SyncSender<io::Error>,
    failed: Arc<AtomicBool>,
) {
    loop {
        if failed.load(Ordering::Acquire) {
            break;
        }
        let Some((work, guide_id, background_request)) = requests.recv() else {
            break;
        };
        let lease = GeneralLease {
            queue: &requests,
            guide_id,
            background_request,
        };
        if failed.load(Ordering::Acquire) {
            break;
        }
        let response = match work {
            Work::Request(request) => response_for_request(&request, |method, params| {
                if method.starts_with("imports.") {
                    return dispatch_imports(&services.imports, method, params);
                }
                dispatch_general(
                    &services.monitor,
                    &services.guides,
                    &services.images,
                    &services.reader_store,
                    method,
                    params,
                )
            }),
            Work::Capture(request, capture) => {
                response_for_request(&request, |_, _| capture.run().map_err(RequestError::Guide))
            }
            Work::Ready(response) => response,
        };
        let written = write_or_stop(&writer, &response, &errors, &failed);
        drop(lease);
        if !written {
            break;
        }
    }
}

fn event_message(event: HotkeyEvent, sequence: u64) -> Value {
    json!({
        "event": "grip_hotkey",
        "payload": {
            "version": 1,
            "button": "L4",
            "sequence": sequence,
            "detectedAtUnixMs": event.detected_at_unix_ms,
        },
    })
}

fn forward_events<W: Write>(
    events: Receiver<HotkeyEvent>,
    writer: Arc<Mutex<&mut W>>,
    stop: Arc<AtomicBool>,
    errors: SyncSender<io::Error>,
    failed: Arc<AtomicBool>,
) {
    let mut sequence = 0_u64;
    loop {
        let event = if stop.load(Ordering::Acquire) {
            match events.try_recv() {
                Ok(event) => event,
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        } else {
            match events.recv_timeout(EVENT_POLL_INTERVAL) {
                Ok(event) => event,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        sequence += 1;
        if !write_or_stop(&writer, &event_message(event, sequence), &errors, &failed) {
            break;
        }
    }
}

fn dispatch_imports(
    imports: &ImportSessions,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, RequestError> {
    match method {
        "imports.phone_start" | "imports.shutdown" => {
            empty_params(params)?;
            if method == "imports.phone_start" {
                imports.start_phone().map_err(RequestError::Guide)
            } else {
                imports.shutdown();
                Ok(Value::Null)
            }
        }
        "imports.phone_get" | "imports.phone_stop" | "imports.cancel_capture" => {
            let field = if method == "imports.cancel_capture" {
                "marker"
            } else {
                "session_id"
            };
            let object = params_with_fields(params, &[field])?;
            let id = object[field]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .ok_or(StoreError::Validation("invalid import session identifier"))?;
            match method {
                "imports.phone_get" => Ok(imports.get_phone(id)),
                "imports.phone_stop" => {
                    imports.stop_phone(id);
                    Ok(Value::Null)
                }
                _ => {
                    imports.cancel_capture(id);
                    Ok(Value::Null)
                }
            }
        }
        _ => Err(StoreError::Protocol("unknown import method").into()),
    }
}

fn reserve_capture(
    imports: &Arc<ImportSessions>,
    params: Option<&Value>,
) -> Result<CaptureJob, RequestError> {
    let object = params_with_fields(params, &["source_url", "marker"])?;
    let source_url = object["source_url"]
        .as_str()
        .ok_or(StoreError::Validation("source_url must be a string"))?;
    let marker = object["marker"]
        .as_str()
        .ok_or(StoreError::Validation("marker must be a string"))?;
    imports
        .reserve_capture(source_url, marker)
        .map_err(RequestError::Guide)
}

fn queue_request(
    line: &[u8],
    stores: &SyncSender<Work>,
    general: &GeneralQueue,
    imports: &Arc<ImportSessions>,
) -> io::Result<()> {
    let request = match serde_json::from_slice::<Value>(line) {
        Ok(request) => request,
        Err(_) => {
            return general
                .send(Work::Ready(invalid_json_response()))
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "general worker stopped"));
        }
    };
    if is_store_request(&request) {
        stores
            .send(Work::Request(request))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "storage worker stopped"))
    } else {
        let work = if let Ok(("imports.capture", params)) = request_fields(&request) {
            match reserve_capture(imports, params) {
                Ok(capture) => Work::Capture(request, capture),
                Err(error) => Work::Ready(error_response(request["id"].clone(), error)),
            }
        } else {
            Work::Request(request)
        };
        general
            .send(work)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "general worker stopped"))
    }
}

pub fn serve(path: PathBuf, input: impl BufRead, output: impl Write + Send) -> io::Result<()> {
    serve_with_hotkey_roots(
        path,
        input,
        output,
        PathBuf::from("/dev"),
        PathBuf::from("/sys/class/hidraw"),
        PathBuf::from("/proc"),
    )
}

pub fn serve_with_hotkey_roots(
    path: PathBuf,
    mut input: impl BufRead,
    mut output: impl Write + Send,
    device_root: PathBuf,
    sysfs_root: PathBuf,
    proc_root: PathBuf,
) -> io::Result<()> {
    let (hotkey_events, hotkey_event_receiver) = mpsc::channel();
    let monitor = Arc::new(Mutex::new(L4HotkeyMonitor::new(
        hotkey_events,
        device_root,
        sysfs_root,
        proc_root,
    )));
    let guides = Arc::new(GuideReader::new(path.with_file_name("guides")));
    #[cfg(not(test))]
    let images = Arc::new(GuideImageCache::new(path.with_file_name("images")));
    #[cfg(test)]
    let images = Arc::new(tests::refresh_fixture_images(path.with_file_name("images")));
    guides.resume_retirement(&images);
    lock(&monitor).start()?;

    thread::scope(|scope| {
        let writer = Arc::new(Mutex::new(&mut output));
        let failed = Arc::new(AtomicBool::new(false));
        let event_stop = Arc::new(AtomicBool::new(false));
        let (writer_errors, writer_error_receiver) = mpsc::sync_channel(1);
        let (store_requests, store_receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let general_requests = Arc::new(GeneralQueue::default());
        let general_services = Arc::new(GeneralServices {
            imports: Arc::new(ImportSessions::default()),
            monitor: Arc::clone(&monitor),
            guides: Arc::clone(&guides),
            images: Arc::clone(&images),
            reader_store: ReaderPositionStore::new(path.with_file_name("reader_positions.json")),
        });

        let store_writer = Arc::clone(&writer);
        let store_errors = writer_errors.clone();
        let store_failed = Arc::clone(&failed);
        let store = PositionStore::new(path.clone());
        let reader_store = ReaderPositionStore::new(path.with_file_name("reader_positions.json"));
        let store_thread = scope.spawn(move || {
            store_worker(
                store_receiver,
                store,
                reader_store,
                store_writer,
                store_errors,
                store_failed,
            )
        });

        let mut general_threads = Vec::with_capacity(GENERAL_WORKERS);
        for _ in 0..GENERAL_WORKERS {
            let requests = Arc::clone(&general_requests);
            let services = Arc::clone(&general_services);
            let worker_writer = Arc::clone(&writer);
            let worker_errors = writer_errors.clone();
            let worker_failed = Arc::clone(&failed);
            general_threads.push(scope.spawn(move || {
                general_worker(
                    requests,
                    services,
                    worker_writer,
                    worker_errors,
                    worker_failed,
                )
            }));
        }

        let event_writer = Arc::clone(&writer);
        let event_errors = writer_errors.clone();
        let event_failed = Arc::clone(&failed);
        let event_stop_worker = Arc::clone(&event_stop);
        let event_thread = scope.spawn(move || {
            forward_events(
                hotkey_event_receiver,
                event_writer,
                event_stop_worker,
                event_errors,
                event_failed,
            )
        });

        let mut result = Ok(());
        let mut line = Vec::with_capacity(MAX_REQUEST_BYTES + 1);
        loop {
            line.clear();
            let read = match input
                .by_ref()
                .take((MAX_IMPORT_REQUEST_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)
            {
                Ok(read) => read,
                Err(error) => {
                    result = Err(error);
                    break;
                }
            };
            if read == 0 {
                break;
            }
            if line.len() > MAX_IMPORT_REQUEST_BYTES {
                result = Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "JSON-lines import request exceeds 4 MiB plus 64 KiB envelope",
                ));
                break;
            }
            if line.len() > MAX_REQUEST_BYTES
                && !serde_json::from_slice::<Value>(&line).is_ok_and(|request| {
                    request_fields(&request)
                        .is_ok_and(|(method, _)| method == "guides.prepare_import")
                })
            {
                result = Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "JSON-lines request exceeds 64 KiB",
                ));
                break;
            }
            if failed.load(Ordering::Acquire) {
                result = Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "sidecar output stopped",
                ));
                break;
            }
            if let Err(error) = queue_request(
                &line,
                &store_requests,
                &general_requests,
                &general_services.imports,
            ) {
                result = Err(error);
                break;
            }
        }

        drop(store_requests);
        general_services.imports.shutdown();
        general_requests.close();
        let mut worker_panicked = store_thread.join().is_err();
        for worker in general_threads {
            worker_panicked |= worker.join().is_err();
        }

        lock(&monitor).stop();
        event_stop.store(true, Ordering::Release);
        worker_panicked |= event_thread.join().is_err();

        if result.is_ok() && worker_panicked {
            result = Err(io::Error::other("sidecar worker panicked"));
        }
        if result.is_ok() {
            if let Ok(error) = writer_error_receiver.try_recv() {
                result = Err(error);
            }
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    include!("../tests/fixtures/refresh_rpc.rs");

    #[derive(Clone, Default)]
    struct SharedOutput(Arc<Mutex<Vec<u8>>>);

    impl SharedOutput {
        fn messages(&self) -> Vec<Value> {
            let bytes = self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            bytes
                .split_inclusive(|byte| *byte == b'\n')
                .filter(|line| line.ends_with(b"\n"))
                .map(|line| serde_json::from_slice(line).unwrap())
                .collect()
        }
    }

    impl Write for SharedOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // Close before thread::scope joins on either normal exit or a test panic.
    struct CloseQueueOnDrop<'a>(&'a GeneralQueue);

    impl Drop for CloseQueueOnDrop<'_> {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    #[test]
    fn shared_output_waits_for_complete_records_even_inside_utf8() {
        let mut output = SharedOutput::default();
        let first = json!({"id": 1});
        write_message(&Arc::new(Mutex::new(&mut output)), &first).unwrap();
        let second = json!({"id": 2, "text": "图片指南"});
        for byte in serde_json::to_vec(&second).unwrap() {
            output.write_all(&[byte]).unwrap();
            assert_eq!(output.messages(), vec![first.clone()]);
        }
        output.write_all(b"\n").unwrap();
        assert_eq!(output.messages(), vec![first, second]);
    }

    #[test]
    fn shared_output_does_not_hide_invalid_complete_records() {
        for invalid in [b"{broken}".as_slice(), b"\xff".as_slice()] {
            let mut output = SharedOutput::default();
            output.write_all(invalid).unwrap();
            assert!(output.messages().is_empty());
            output.write_all(b"\n").unwrap();
            assert!(catch_unwind(|| output.messages()).is_err());
        }
    }

    #[test]
    fn test_panic_closes_queue_and_disconnects_mock_release() {
        let queue = GeneralQueue::default();
        let (release, receiver) = mpsc::channel::<()>();
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _close_requests = CloseQueueOnDrop(&queue);
            let _release = release;
            panic!("simulated assertion failure before worker cleanup");
        }));
        assert!(result.is_err());
        assert!(lock(&queue.state).closed);
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert!(queue.recv().is_none());
    }

    fn missing_roots() -> (PathBuf, PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("grip-runtime-missing-{}", std::process::id()));
        (
            root.join("dev"),
            root.join("sys/class/hidraw"),
            root.join("proc"),
        )
    }

    fn empty_images() -> Arc<GuideImageCache> {
        Arc::new(GuideImageCache::new(std::env::temp_dir().join(format!(
            "grip-runtime-images-{}-{}",
            std::process::id(),
            crate::test_support::TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ))))
    }

    fn test_services(
        root: &std::path::Path,
        monitor: Arc<Mutex<L4HotkeyMonitor>>,
        guides: Arc<GuideReader>,
        images: Arc<GuideImageCache>,
    ) -> Arc<GeneralServices> {
        Arc::new(GeneralServices {
            imports: Arc::new(ImportSessions::default()),
            monitor,
            guides,
            images,
            reader_store: ReaderPositionStore::new(root.join("reader_positions.json")),
        })
    }

    #[test]
    fn capture_queue_reserves_before_cancel_and_leaves_foreground_capacity() {
        let imports = Arc::new(ImportSessions::default());
        let queue = GeneralQueue::default();
        let (stores, _receiver) = mpsc::sync_channel(1);
        for id in 1..=4 {
            let request = json!({"id": id, "method": "imports.capture", "params": {
                "source_url": "https://www.xiaoheihe.cn/app/bbs/link/249c72219fed", "marker": format!("{id:032x}")
            }});
            queue_request(
                &serde_json::to_vec(&request).unwrap(),
                &stores,
                &queue,
                &imports,
            )
            .unwrap();
        }
        queue
            .send(Work::Request(json!({"id": 5, "method": "ping"})))
            .unwrap();
        let mut active = Vec::new();
        for _ in 0..3 {
            let (work, guide, background) = queue.recv().unwrap();
            assert!(matches!(work, Work::Capture(..)) && background && guide.is_none());
            active.push(work);
        }
        let (work, _, background) = queue.recv().unwrap();
        assert!(matches!(work, Work::Request(request) if request["id"] == 5));
        assert!(!background);
        imports.cancel_capture(&format!("{:032x}", 4));
        queue.complete(None, true);
        let (work, _, background) = queue.recv().unwrap();
        assert!(background);
        let Work::Capture(_, capture) = work else {
            panic!("queued capture")
        };
        assert!(capture.run().unwrap_err().message().contains("取消"));
        imports.shutdown();
        for work in active {
            let Work::Capture(_, capture) = work else {
                unreachable!()
            };
            assert!(capture.run().is_err());
        }
    }

    #[test]
    fn imported_commit_reports_association_failure_after_complete_publication() {
        let directory = crate::test_support::TestDirectory::new("reader_positions.json");
        let guides = Arc::new(GuideReader::with_fetcher(
            directory.0.join("guides"),
            |_, _, _| panic!("import never fetches Steam"),
            || 1,
        ));
        let images = empty_images();
        let (events, _receiver) = mpsc::channel();
        let (device, sysfs, proc_root) = missing_roots();
        let monitor = Arc::new(Mutex::new(L4HotkeyMonitor::new(
            events, device, sysfs, proc_root,
        )));
        let reader_store = ReaderPositionStore::new(directory.path());
        let call = |method: &str, params: Value| {
            response_for_request(
                &json!({"id": 1, "method": method, "params": params}),
                |method, params| {
                    dispatch_general(&monitor, &guides, &images, &reader_store, method, params)
                },
            )
        };
        let id = "heybox-249c72219fed";
        let guide = json!({"guideId": id, "title": "Imported", "author": "Author", "sourceUrl": "https://www.xiaoheihe.cn/app/bbs/link/249c72219fed",
            "sections": [{"id": "1", "title": "正文", "html": "<p>Complete text-only article</p>"}], "imageUrls": []});
        let prepared = call("guides.prepare_import", json!({"guide": guide}));
        assert_eq!(prepared["ok"], true);
        let params =
            json!({"guide_id": id, "token": prepared["result"]["token"], "app_id": "1113000"});
        std::fs::write(directory.path(), b"corrupt").unwrap();
        assert_eq!(
            call("guides.commit_import", params.clone())["error"]["kind"],
            "storage"
        );
        assert!(guides.get_cached(id).unwrap().is_none());
        // A valid, full store passes preflight but cannot add another game entry.
        let positions: serde_json::Map<_, _> = (1..=crate::positions::MAX_POSITIONS).map(|id| (format!("1:{id}"), json!({"scroll_top": 0, "section_id": null, "anchor_text": null, "anchor_offset": 0, "updated_at_ms": 1}))).collect();
        let bytes =
            serde_json::to_vec(&json!({"schema_version": 1, "positions": positions})).unwrap();
        std::fs::write(directory.path(), &bytes).unwrap();
        let response = call("guides.commit_import", params);
        assert_eq!(response["ok"], false, "{response}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("图文已保存，但游戏关联记录保存失败"),
            "{response}"
        );
        assert_eq!(guides.get_cached(id).unwrap().unwrap()["offline"], true);
        assert_eq!(std::fs::read(directory.path()).unwrap(), bytes);
    }

    #[test]
    fn download_status_checks_pinned_disk_images_without_fetching_or_trusting_memory() {
        let directory = crate::test_support::TestDirectory::new("reader_positions.json");
        let guide_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&guide_calls);
        let guides = Arc::new(GuideReader::with_fetcher(
            directory.0.join("guides"),
            move |url, _, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                let body = if url.contains("?id=2&") {
                    "<p>Text only</p>"
                } else {
                    r#"<img src="https://images.steamusercontent.com/a.png?x=1&amp;y=2"><img src="https://images.steamusercontent.com/a.png?x=1&amp;y=2"><img src="https://images.steamusercontent.com/b.png">"#
                };
                Ok(format!(r#"<div class="workshopItemTitle">Guide</div><div class="guideAuthors">Author</div><div class="subSection" id="1"><div class="subSectionTitle">Chapter</div><div class="subSectionDesc">{body}</div></div>"#).into_bytes())
            },
            || 1,
        ));
        let image_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&image_calls);
        let images = Arc::new(
            GuideImageCache::with_fetcher(
                directory.0.join("images"),
                move |_, _, _| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok((
                        "image/png".to_owned(),
                        include!("../tests/fixtures/static_png.rs").to_vec(),
                    ))
                },
                crate::guide_images::ImageLimits::default(),
            )
            .unwrap(),
        );
        let (events, _receiver) = mpsc::channel();
        let (device, sysfs, proc_root) = missing_roots();
        let monitor = Arc::new(Mutex::new(L4HotkeyMonitor::new(
            events, device, sysfs, proc_root,
        )));
        let reader_store = ReaderPositionStore::new(directory.path());
        let query = |guide_id: &str| {
            let response = response_for_request(
                &json!({"id": 1, "method": "guides.download_status", "params": {"guide_id": guide_id}}),
                |method, params| {
                    dispatch_general(&monitor, &guides, &images, &reader_store, method, params)
                },
            );
            assert_eq!(response["ok"], true, "{response}");
            response["result"].clone()
        };
        assert_eq!(
            query("1"),
            json!({"state": "missing", "completed": 0, "total": 0})
        );
        assert_eq!(guide_calls.load(Ordering::SeqCst), 0);
        guides.get("1", false).unwrap();
        assert_eq!(
            query("1"),
            json!({"state": "partial", "completed": 0, "total": 2})
        );
        assert_eq!(image_calls.load(Ordering::SeqCst), 0);
        let first = "https://images.steamusercontent.com/a.png?x=1&y=2";
        images.get(first, true).unwrap();
        assert_eq!(query("1")["completed"], 0);
        assert!(images.download(first).unwrap());
        assert_eq!(query("1")["completed"], 1);
        assert!(
            images
                .download("https://images.steamusercontent.com/b.png")
                .unwrap()
        );
        assert_eq!(query("1")["state"], "partial"); // Body-only cache is not an explicit download.
        let candidate = guides.prepare("1", false, &images).unwrap();
        guides
            .commit("1", candidate["token"].as_str().unwrap(), &images)
            .unwrap();
        assert_eq!(
            query("1"),
            json!({"state": "complete", "completed": 2, "total": 2})
        );
        let pinned = std::fs::read_dir(directory.0.join("images"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(pinned, b"corrupt").unwrap();
        assert_eq!(
            query("1"),
            json!({"state": "partial", "completed": 1, "total": 2})
        );
        images.clear();
        assert_eq!(query("1")["completed"], 0);
        assert_eq!(guide_calls.load(Ordering::SeqCst), 1);
        assert_eq!(image_calls.load(Ordering::SeqCst), 2);
        guides.get("2", false).unwrap();
        assert_eq!(query("2")["state"], "partial");
        let candidate = guides.prepare("2", false, &images).unwrap();
        guides
            .commit("2", candidate["token"].as_str().unwrap(), &images)
            .unwrap();
        assert_eq!(
            query("2"),
            json!({"state": "complete", "completed": 0, "total": 0})
        );
        guides.clear_guide_cache().unwrap();
        assert_eq!(query("1")["state"], "missing");
    }

    #[test]
    fn ping_status_and_monitor_lifecycle_use_protocol_v2() {
        let output = SharedOutput::default();
        let output_copy = output.clone();
        let (device_root, sysfs_root, proc_root) = missing_roots();
        let input = Cursor::new(
            b"{\"id\":1,\"method\":\"ping\"}\n{\"id\":2,\"method\":\"hotkey.status\"}\n",
        );

        serve_with_hotkey_roots(
            std::env::temp_dir().join("grip-runtime-positions.json"),
            input,
            output,
            device_root,
            sysfs_root,
            proc_root,
        )
        .unwrap();

        let responses: BTreeMap<_, _> = output_copy
            .messages()
            .into_iter()
            .map(|response| (response["id"].as_u64().unwrap(), response))
            .collect();
        assert_eq!(
            responses[&1]["result"],
            json!({
                "version": 2,
                "capabilities": ["positions", "reader_positions", "guides", "images", "hotkey", "multiplex"],
            })
        );
        assert_eq!(
            responses[&2]["result"],
            json!({"available": false, "button": "L4", "device": null, "running": true})
        );
    }

    #[test]
    fn events_have_the_exact_envelope_and_monotonic_sequence() {
        let output = SharedOutput::default();
        let output_copy = output.clone();
        let (sender, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let (errors, _error_receiver) = mpsc::sync_channel(1);
        let mut output = output;
        thread::scope(|scope| {
            let writer = Arc::new(Mutex::new(&mut output));
            let worker =
                scope.spawn(|| forward_events(receiver, writer, stop, errors, Arc::clone(&failed)));
            sender
                .send(HotkeyEvent {
                    detected_at_unix_ms: 123,
                })
                .unwrap();
            sender
                .send(HotkeyEvent {
                    detected_at_unix_ms: 456,
                })
                .unwrap();
            drop(sender);
            worker.join().unwrap();
        });

        assert!(!failed.load(Ordering::Acquire));
        assert_eq!(
            output_copy.messages(),
            vec![
                json!({"event": "grip_hotkey", "payload": {
                    "version": 1, "button": "L4", "sequence": 1, "detectedAtUnixMs": 123,
                }}),
                json!({"event": "grip_hotkey", "payload": {
                    "version": 1, "button": "L4", "sequence": 2, "detectedAtUnixMs": 456,
                }}),
            ]
        );
    }

    #[test]
    fn guide_error_kinds_keep_the_python_contract() {
        assert_eq!(guide_error_kind(GuideErrorKind::Validation), "validation");
        assert_eq!(guide_error_kind(GuideErrorKind::Download), "download");
        assert_eq!(guide_error_kind(GuideErrorKind::Parse), "parse");
        assert_eq!(guide_error_kind(GuideErrorKind::Cache), "cache");
        assert_eq!(guide_error_kind(GuideErrorKind::Capacity), "capacity");
    }

    #[test]
    fn image_error_kinds_keep_the_python_contract() {
        assert_eq!(image_error_kind(ImageErrorKind::Validation), "validation");
        assert_eq!(image_error_kind(ImageErrorKind::Download), "download");
        assert_eq!(image_error_kind(ImageErrorKind::Capacity), "capacity");
    }

    #[test]
    fn slow_guide_request_does_not_block_positions_worker() {
        let output = SharedOutput::default();
        let output_copy = output.clone();
        let test_root = std::env::temp_dir().join(format!(
            "grip-runtime-concurrency-{}-{}",
            std::process::id(),
            crate::test_support::TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let (started, started_receiver) = mpsc::channel();
        let (release, release_receiver) = mpsc::channel();
        let release_receiver = Mutex::new(release_receiver);
        let guides = Arc::new(GuideReader::with_fetcher(
            test_root.join("guides"),
            move |_, _, _| {
                started.send(()).unwrap();
                let _ = release_receiver.lock().unwrap().recv();
                Err(GuideError::download("download failed"))
            },
            || 0,
        ));
        let (events, _event_receiver) = mpsc::channel();
        let (device_root, sysfs_root, proc_root) = missing_roots();
        let monitor = Arc::new(Mutex::new(L4HotkeyMonitor::new(
            events,
            device_root,
            sysfs_root,
            proc_root,
        )));
        let images = empty_images();
        let services = test_services(
            &test_root,
            Arc::clone(&monitor),
            Arc::clone(&guides),
            Arc::clone(&images),
        );
        let (store_requests, store_receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let general_requests = Arc::new(GeneralQueue::default());
        let failed = Arc::new(AtomicBool::new(false));
        let (errors, _error_receiver) = mpsc::sync_channel(1);
        let mut output = output;

        thread::scope(|scope| {
            let close_requests = CloseQueueOnDrop(&general_requests);
            // Dropping the sender on an assertion failure also releases the mock fetcher.
            let release = release;
            let store_requests = store_requests;
            let writer = Arc::new(Mutex::new(&mut output));
            let store = PositionStore::new(test_root.join("positions.json"));
            let reader_store = ReaderPositionStore::new(test_root.join("reader_positions.json"));
            let store_worker = scope.spawn({
                let writer = Arc::clone(&writer);
                let errors = errors.clone();
                let failed = Arc::clone(&failed);
                move || store_worker(store_receiver, store, reader_store, writer, errors, failed)
            });
            let guide_worker = scope.spawn({
                let writer = Arc::clone(&writer);
                let errors = errors.clone();
                let failed = Arc::clone(&failed);
                let requests = Arc::clone(&general_requests);
                let services = Arc::clone(&services);
                move || general_worker(requests, services, writer, errors, failed)
            });

            general_requests
                .send(Work::Request(json!({
                    "id": 1,
                    "method": "guides.get",
                    "params": {"guide_id": "3414883877", "force_refresh": false},
                })))
                .unwrap();
            started_receiver
                .recv_timeout(Duration::from_secs(1))
                .unwrap();
            store_requests
                .send(Work::Request(
                    json!({"id": 2, "method": "positions.snapshot"}),
                ))
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(1);
            while output_copy.messages().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(output_copy.messages()[0]["id"], 2);
            assert_eq!(output_copy.messages()[0]["result"], json!({}));

            release.send(()).unwrap();
            drop(store_requests);
            drop(close_requests);
            store_worker.join().unwrap();
            guide_worker.join().unwrap();
        });

        let responses = output_copy.messages();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[1]["id"], 1);
        assert_eq!(responses[1]["error"]["kind"], "download");
        assert!(!failed.load(Ordering::Acquire));
    }

    #[test]
    fn same_guide_operations_wait_in_fifo_without_starving_other_work() {
        const GUIDE_ID: &str = "3414883877";
        const OTHER_GUIDE_ID: &str = "3414883878";

        let output = SharedOutput::default();
        let output_copy = output.clone();
        let test_root = std::env::temp_dir().join(format!(
            "grip-runtime-guide-scheduling-{}-{}",
            std::process::id(),
            crate::test_support::TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let (started, started_receiver) = mpsc::channel();
        let (release, release_receiver) = mpsc::channel();
        let release_receiver = Mutex::new(release_receiver);
        let guide_calls = Arc::new(AtomicUsize::new(0));
        let fetch_calls = Arc::clone(&guide_calls);
        let guides = Arc::new(GuideReader::with_fetcher(
            test_root.join("guides"),
            move |url, _, _| {
                if url.contains(&format!("id={GUIDE_ID}"))
                    && fetch_calls.fetch_add(1, Ordering::SeqCst) == 0
                {
                    started.send(()).unwrap();
                    let _ = release_receiver.lock().unwrap().recv();
                }
                Err(GuideError::download("download failed"))
            },
            || 0,
        ));
        let images = empty_images();
        let (events, _event_receiver) = mpsc::channel();
        let (device_root, sysfs_root, proc_root) = missing_roots();
        let monitor = Arc::new(Mutex::new(L4HotkeyMonitor::new(
            events,
            device_root,
            sysfs_root,
            proc_root,
        )));
        let services = test_services(
            &test_root,
            Arc::clone(&monitor),
            Arc::clone(&guides),
            Arc::clone(&images),
        );
        let requests = Arc::new(GeneralQueue::default());
        let failed = Arc::new(AtomicBool::new(false));
        let (errors, _error_receiver) = mpsc::sync_channel(1);
        let mut output = output;
        let mut before_release = Vec::new();

        thread::scope(|scope| {
            let close_requests = CloseQueueOnDrop(&requests);
            let release = release;
            let writer = Arc::new(Mutex::new(&mut output));
            let mut workers = Vec::new();
            for _ in 0..GENERAL_WORKERS {
                let requests = Arc::clone(&requests);
                let services = Arc::clone(&services);
                let writer = Arc::clone(&writer);
                let errors = errors.clone();
                let failed = Arc::clone(&failed);
                workers.push(
                    scope.spawn(move || general_worker(requests, services, writer, errors, failed)),
                );
            }

            requests
                .send(Work::Request(json!({
                    "id": 1,
                    "method": "guides.get",
                    "params": {"guide_id": GUIDE_ID, "force_refresh": false},
                })))
                .unwrap();
            started_receiver
                .recv_timeout(Duration::from_secs(1))
                .unwrap();
            for request in [
                json!({"id": 2, "method": "guides.get", "params": {
                    "guide_id": GUIDE_ID, "force_refresh": false,
                }}),
                json!({"id": 3, "method": "guides.get_cached", "params": {
                    "guide_id": GUIDE_ID,
                }}),
                json!({"id": 4, "method": "guides.remove_offline", "params": {
                    "guide_id": GUIDE_ID,
                }}),
                json!({"id": 5, "method": "ping"}),
                json!({"id": 6, "method": "guides.get", "params": {
                    "guide_id": OTHER_GUIDE_ID, "force_refresh": false,
                }}),
            ] {
                requests.send(Work::Request(request)).unwrap();
            }

            let deadline = Instant::now() + Duration::from_secs(1);
            while output_copy.messages().len() < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            before_release = output_copy.messages();
            release.send(()).unwrap();
            drop(close_requests);
            for worker in workers {
                worker.join().unwrap();
            }
        });

        let before_release: BTreeMap<_, _> = before_release
            .into_iter()
            .map(|response| (response["id"].as_u64().unwrap(), response))
            .collect();
        assert_eq!(before_release.len(), 2);
        assert!(before_release.contains_key(&5));
        assert!(before_release.contains_key(&6));
        let messages = output_copy.messages();
        let same_guide_order: Vec<_> = messages
            .iter()
            .filter_map(|response| response["id"].as_u64().filter(|id| *id <= 4))
            .collect();
        assert_eq!(same_guide_order, vec![1, 2, 3, 4]);
        let responses: BTreeMap<_, _> = messages
            .into_iter()
            .map(|response| (response["id"].as_u64().unwrap(), response))
            .collect();
        assert_eq!(responses.len(), 6);
        assert_eq!(responses[&1]["error"]["kind"], "download");
        assert_eq!(responses[&2]["error"]["kind"], "download");
        assert_eq!(responses[&3]["result"], Value::Null);
        assert_eq!(responses[&4]["result"]["filesRemoved"], 0);
        assert_eq!(responses[&5]["result"], protocol_info());
        assert_eq!(responses[&6]["error"]["kind"], "download");
        assert_eq!(guide_calls.load(Ordering::SeqCst), 2);
        assert!(!failed.load(Ordering::Acquire));
    }

    #[test]
    fn image_downloads_leave_a_worker_for_foreground_requests() {
        let output = SharedOutput::default();
        let output_copy = output.clone();
        let test_root = std::env::temp_dir().join(format!(
            "grip-runtime-image-scheduling-{}-{}",
            std::process::id(),
            crate::test_support::TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let (started, started_receiver) = mpsc::channel();
        let (release, release_receiver) = mpsc::channel();
        let release_receiver = Mutex::new(release_receiver);
        let images = Arc::new(
            GuideImageCache::with_fetcher(
                test_root.join("images"),
                move |_, _, _| {
                    started.send(()).unwrap();
                    let _ = release_receiver.lock().unwrap().recv();
                    Err(ImageError::download("download failed"))
                },
                crate::guide_images::ImageLimits::default(),
            )
            .unwrap(),
        );
        let guides = Arc::new(GuideReader::new(test_root.join("guides")));
        let (events, _event_receiver) = mpsc::channel();
        let (device_root, sysfs_root, proc_root) = missing_roots();
        let monitor = Arc::new(Mutex::new(L4HotkeyMonitor::new(
            events,
            device_root,
            sysfs_root,
            proc_root,
        )));
        let services = test_services(
            &test_root,
            Arc::clone(&monitor),
            Arc::clone(&guides),
            Arc::clone(&images),
        );
        let requests = Arc::new(GeneralQueue::default());
        let failed = Arc::new(AtomicBool::new(false));
        let (errors, _error_receiver) = mpsc::sync_channel(1);
        let mut output = output;
        let mut all_images_started = true;
        let mut before_release = Vec::new();

        thread::scope(|scope| {
            let close_requests = CloseQueueOnDrop(&requests);
            let release = release;
            let writer = Arc::new(Mutex::new(&mut output));
            let mut workers = Vec::new();
            for _ in 0..GENERAL_WORKERS {
                let requests = Arc::clone(&requests);
                let services = Arc::clone(&services);
                let writer = Arc::clone(&writer);
                let errors = errors.clone();
                let failed = Arc::clone(&failed);
                workers.push(
                    scope.spawn(move || general_worker(requests, services, writer, errors, failed)),
                );
            }

            for id in 1..=3 {
                requests
                    .send(Work::Request(json!({
                        "id": id,
                        "method": "images.get",
                        "params": {
                            "url": format!("https://images.steamusercontent.com/ugc/{id}/image.png"),
                            "allow_download": true,
                        },
                    })))
                    .unwrap();
            }
            for _ in 0..3 {
                all_images_started &= started_receiver
                    .recv_timeout(Duration::from_secs(5))
                    .is_ok();
            }
            for id in 5..=7 {
                requests.send(Work::Request(json!({
                    "id": id,
                    "method": "images.download",
                    "params": {
                        "url": format!("https://images.steamusercontent.com/ugc/{id}/image.png"),
                    },
                }))).unwrap();
            }
            requests
                .send(Work::Request(json!({"id": 4, "method": "ping"})))
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(5);
            while output_copy.messages().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            before_release = output_copy.messages();
            for _ in 0..6 {
                let _ = release.send(());
            }
            drop(close_requests);
            for worker in workers {
                worker.join().unwrap();
            }
        });

        assert!(all_images_started);
        assert_eq!(before_release.len(), 1);
        assert_eq!(before_release[0]["id"], 4);
        assert_eq!(before_release[0]["result"], protocol_info());
        assert_eq!(output_copy.messages().len(), 7);
        assert!(!failed.load(Ordering::Acquire));
    }

    #[test]
    fn general_workers_can_respond_out_of_order() {
        let output = SharedOutput::default();
        let output_copy = output.clone();
        let test_root = std::env::temp_dir().join(format!(
            "grip-runtime-out-of-order-{}-{}",
            std::process::id(),
            crate::test_support::TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let (events, _event_receiver) = mpsc::channel();
        let (device_root, sysfs_root, proc_root) = missing_roots();
        let monitor = Arc::new(Mutex::new(L4HotkeyMonitor::new(
            events,
            device_root,
            sysfs_root,
            proc_root,
        )));
        let guides = Arc::new(GuideReader::new(test_root.join("guides")));
        let images = empty_images();
        let services = test_services(
            &test_root,
            Arc::clone(&monitor),
            Arc::clone(&guides),
            Arc::clone(&images),
        );
        let requests = Arc::new(GeneralQueue::default());
        requests
            .send(Work::Request(json!({"id": 1, "method": "hotkey.status"})))
            .unwrap();
        requests
            .send(Work::Request(json!({"id": 2, "method": "ping"})))
            .unwrap();
        let failed = Arc::new(AtomicBool::new(false));
        let (errors, _error_receiver) = mpsc::sync_channel(1);
        let monitor_guard = monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut output = output;

        thread::scope(|scope| {
            let close_requests = CloseQueueOnDrop(&requests);
            let writer = Arc::new(Mutex::new(&mut output));
            let mut workers = Vec::new();
            for _ in 0..GENERAL_WORKERS {
                let requests = Arc::clone(&requests);
                let services = Arc::clone(&services);
                let writer = Arc::clone(&writer);
                let errors = errors.clone();
                let failed = Arc::clone(&failed);
                workers.push(
                    scope.spawn(move || general_worker(requests, services, writer, errors, failed)),
                );
            }

            let deadline = Instant::now() + Duration::from_secs(5);
            while output_copy.messages().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let ping_responded_first = output_copy
                .messages()
                .first()
                .is_some_and(|response| response["id"] == 2);

            drop(monitor_guard);
            drop(close_requests);
            for worker in workers {
                worker.join().unwrap();
            }
            assert!(ping_responded_first);
        });

        let responses = output_copy.messages();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["id"], 2);
        assert_eq!(responses[1]["id"], 1);
        assert!(!failed.load(Ordering::Acquire));
    }
}

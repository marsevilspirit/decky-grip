//! Opt-in receipts for the offline Heybox import. The settings directory lock
//! orders first enrollment with whole-cache operations in other sidecars.
use crate::guide_html::heybox_id;
use crate::storage::{
    AtomicReplaceError, ReadError, StoreLock, acquire_store_lock, atomic_replace,
    read_bounded_regular_file,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

mod readers;
use readers::Readers;

const MAX_RECORD: u64 = 64 * 1024;
const DIRECTORY: &str = "guide-sources-v1";

pub(crate) fn enabled() -> bool {
    std::env::var_os("GRIP_GUIDE_SOURCES_V1").is_some_and(|v| v == "1")
}

pub(crate) struct Scope {
    _lock: File,
    directory: PathBuf,
}

impl Scope {
    pub(crate) fn lock(sibling: &Path) -> io::Result<Self> {
        let root = sibling
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(root)?;
        let lock = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(root)?;
        loop {
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(Self {
            _lock: lock,
            directory: root.join(DIRECTORY),
        })
    }

    fn exists(&self) -> io::Result<bool> {
        match fs::symlink_metadata(&self.directory) {
            Ok(metadata) if metadata.is_dir() => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            _ => Err(io::Error::other("unsafe guide publication directory")),
        }
    }

    pub(crate) fn revoke_all(&self) -> io::Result<()> {
        if self.exists()? {
            for entry in fs::read_dir(&self.directory)? {
                let entry = entry?;
                let name = entry.file_name();
                if let Some((id, ext)) = name
                    .to_str()
                    .and_then(|name| name.rsplit_once('.'))
                    .filter(|(id, _)| heybox_id(id).is_some())
                {
                    match ext {
                        "epoch" => {
                            renew_epoch(&entry.path())?;
                        }
                        "json" => {
                            if let Some((record, _)) = read_record(&entry.path(), id)? {
                                let v = record["version"].as_u64().unwrap();
                                pending(&entry.path(), id, v)?;
                                if v == 2 {
                                    crate::edition_files::reclaim(
                                        &self.directory.with_file_name("guides"),
                                        id,
                                        None,
                                    )?;
                                }
                            }
                        }
                        _ => (),
                    }
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct Publication {
    _scope: Scope,
    _guide: Option<StoreLock>,
    marker: PathBuf,
    enroll: bool,
}

impl Publication {
    pub(crate) fn lock(cache: &Path, id: &str, import: bool) -> io::Result<Option<Self>> {
        if heybox_id(id).is_none() {
            return Ok(None);
        }
        let enroll = import && enabled();
        let scope = Scope::lock(cache)?;
        let exists = scope.exists()?;
        if enroll {
            if !exists {
                match fs::create_dir(&scope.directory) {
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    other => other?,
                }
                scope.exists()?;
            }
            // Sync the parent even when another simultaneous first enrollment created the directory.
            scope._lock.sync_all()?;
        }
        let path = scope.directory.join(format!("{id}.json"));
        let guide = if enroll {
            Some(acquire_store_lock(&path)?)
        } else {
            None
        };
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            _ => return Err(io::Error::other("unsafe guide publication marker")),
        }
        Ok(Some(Self {
            _scope: scope,
            _guide: guide,
            marker: path,
            enroll,
        }))
    }

    /// A first, unpublished import reserves a private epoch. Readers continue to
    /// use their normal offline files until the new publication actually commits.
    pub(crate) fn current(&self, id: &str, stage: bool) -> io::Result<Option<[u8; 32]>> {
        if let Some((record, fingerprint)) = read_record(&self.marker, id)? {
            return Ok(Some(
                Readers::load(&self.marker, &record)?.fingerprint(fingerprint),
            ));
        }
        let epoch = self.marker.with_extension("epoch");
        match read_bounded_regular_file(&epoch, 32, None) {
            Ok((Some(bytes), _)) if valid_id_bytes(&bytes) => {
                Ok(Some(Sha256::digest(bytes).into()))
            }
            Err(ReadError::Missing) if stage && self.enroll => renew_epoch(&epoch).map(Some),
            Err(ReadError::Missing) => Ok(None),
            _ => Err(io::Error::other("invalid unpublished guide epoch")),
        }
    }

    pub(super) fn has_floor(&self) -> io::Result<bool> {
        floor(&self.marker)
    }

    pub(super) fn record(&self, id: &str) -> io::Result<Option<Value>> {
        read_record(&self.marker, id).map(|r| r.map(|(record, _)| record))
    }

    pub(crate) fn pending(&self, id: &str) -> io::Result<()> {
        if let Some((record, _)) = read_record(&self.marker, id)? {
            let v = record["version"].as_u64().unwrap();
            pending(&self.marker, id, v)?;
            if v == 2 {
                crate::edition_files::reclaim(
                    &self._scope.directory.with_file_name("guides"),
                    id,
                    None,
                )?;
            }
        } else {
            self.revoke_unpublished()?;
        }
        Ok(())
    }

    fn revoke_unpublished(&self) -> io::Result<()> {
        let epoch = self.marker.with_extension("epoch");
        match fs::symlink_metadata(&epoch) {
            Ok(m) if m.is_file() => {
                renew_epoch(&epoch)?;
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(io::Error::other("invalid unpublished guide epoch")),
        }
    }

    pub(super) fn before_legacy_write(&self, id: &str) -> io::Result<()> {
        if self.enroll && self.record(id)?.is_none() {
            pending(&self.marker, id, 1)?;
            Ok(())
        } else {
            self.pending(id)
        }
    }
    pub(super) fn check_size(receipt: &Value) -> io::Result<()> {
        encode(receipt).map(|_| ())
    }

    pub(crate) fn publishes(&self) -> bool {
        self.enroll
    }

    pub(crate) fn ready(
        id: &str,
        app: &str,
        apps: &[String],
        images: BTreeMap<String, String>,
    ) -> io::Result<Value> {
        let receipt = json!({"version":1,"guideId":id,"state":"ready","appId":app,"appIds":apps,"publicationId":random_id()?,"bodySha256":"0".repeat(64),"images":images});
        encode(&receipt)?; // Check its exact final length before replacing the old body.
        Ok(receipt)
    }

    pub(crate) fn switch_edition(
        &self,
        receipt: &Value,
        installed: crate::edition_files::Installed,
    ) -> io::Result<()> {
        match atomic_replace(&self.marker, ".source-", ".tmp", &encode(receipt)?) {
            Ok(()) => {
                installed.keep();
                persist_floor(&self.marker)
            }
            Err(AtomicReplaceError::Durability) => {
                installed.keep(); // renamed pointer may survive reboot; never remove its data
                Err(io::Error::other(
                    "guide edition installed but pointer durability is uncertain",
                ))
            }
            Err(_) => Err(io::Error::other("cannot switch guide edition")),
        }
    }
    pub(crate) fn publish(&self, mut receipt: Value, digest: String) -> io::Result<()> {
        let path = &self.marker;
        receipt["bodySha256"] = Value::String(digest);
        match atomic_replace(path, ".source-", ".tmp", &encode(&receipt)?) {
            Ok(()) => Ok(()),
            Err(AtomicReplaceError::Durability) => {
                // rename was visible. Revoke a ready result of uncertain durability.
                let id = receipt["guideId"]
                    .as_str()
                    .expect("ready has a validated guide id");
                pending(path, id, 1).map_err(|_| {
                    io::Error::other("guide publication durability unknown; revocation also failed")
                })?;
                Err(io::Error::other(
                    "guide publication sync failed; publication revoked",
                ))
            }
            Err(_) => Err(io::Error::other("could not publish guide source state")),
        }
    }
}

fn random_id() -> io::Result<String> {
    let mut random = [0; 16];
    getrandom::getrandom(&mut random).map_err(|_| io::Error::other("no random publication id"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(random)))
}

fn pending(path: &Path, id: &str, version: u64) -> io::Result<[u8; 32]> {
    let publication_id = random_id()?;
    let record =
        json!({"version":version,"guideId":id,"state":"pending","publicationId":publication_id});
    replace(path, &record)?;
    Ok(Sha256::digest(encode(&record)?).into())
}

fn read_record(path: &Path, id: &str) -> io::Result<Option<(Value, [u8; 32])>> {
    match read_bounded_regular_file(path, MAX_RECORD, None) {
        Ok((Some(bytes), _)) => {
            let record: Value = serde_json::from_slice(&bytes)?;
            if !valid_record(&record, id) {
                return Err(io::Error::other("unknown or malformed guide publication"));
            }
            Ok(Some((record, Sha256::digest(&bytes).into())))
        }
        Err(ReadError::Missing) => Ok(None),
        _ => Err(io::Error::other("cannot read guide publication")),
    }
}

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_record(record: &Value, id: &str) -> bool {
    let Some(fields) = record.as_object() else {
        return false;
    };
    if !matches!(record["version"].as_u64(), Some(1 | 2))
        || record["guideId"] != id
        || !record["publicationId"]
            .as_str()
            .is_some_and(|s| lower_hex(s, 32))
    {
        return false;
    }
    if record["state"] == "pending" {
        return fields.len() == 4;
    }
    if fields.len() != 8
        || record["state"] != "ready"
        || !record["appId"]
            .as_str()
            .is_some_and(crate::positions::valid_id)
        || !record["bodySha256"]
            .as_str()
            .is_some_and(|s| lower_hex(s, 64))
    {
        return false;
    }
    let Some(apps) = record["appIds"].as_array() else {
        return false;
    };
    if !apps
        .iter()
        .all(|a| a.as_str().is_some_and(crate::positions::valid_id))
        || !apps
            .windows(2)
            .all(|pair| pair[0].as_str() < pair[1].as_str())
    {
        return false;
    }
    let Some(images) = record["images"].as_object() else {
        return false;
    };
    let mut unique = HashSet::new();
    images.iter().all(|(file, hash)| {
        let Some((url, ext)) = file
            .strip_prefix("offline-")
            .and_then(|name| name.split_once('.'))
        else {
            return false;
        };
        lower_hex(url, 64)
            && matches!(ext, "gif" | "jpg" | "png" | "webp")
            && hash.as_str().is_some_and(|s| lower_hex(s, 64))
            && unique.insert(url)
    })
}

fn valid_id_bytes(bytes: &[u8]) -> bool {
    bytes.len() == 32
        && bytes
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

fn renew_epoch(path: &Path) -> io::Result<[u8; 32]> {
    let value = random_id()?;
    atomic_replace(path, ".source-", ".tmp", value.as_bytes())
        .map_err(|_| io::Error::other("cannot update unpublished guide epoch"))?;
    Ok(Sha256::digest(value.as_bytes()).into())
}

/// A withdrawn source of either version cannot select a surviving legacy body.
pub(crate) fn supersedes_legacy_body(record: &Value) -> bool {
    record["version"] == 2 || record["state"] == "pending"
}

pub(crate) fn edition_record(cache: &Path, id: &str) -> io::Result<Option<Value>> {
    Ok(current_record(cache, id)?.filter(supersedes_legacy_body))
}

fn selected_record(cache: &Path, id: &str) -> io::Result<Option<(PathBuf, Value)>> {
    if heybox_id(id).is_none() {
        return Ok(None);
    }
    let directory = cache.with_file_name(DIRECTORY);
    match fs::symlink_metadata(&directory) {
        Ok(m) if m.is_dir() => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        _ => return Err(io::Error::other("unsafe guide publication directory")),
    }
    let path = directory.join(format!("{id}.json"));
    let record = read_record(&path, id)?.map(|(record, _)| record);
    if floor(&path)? && record.as_ref().is_none_or(|r| r["version"] != 2) {
        return Err(io::Error::other(
            "guide requires its published v2 edition; explicitly refresh to recover",
        ));
    }
    Ok(record.map(|r| (path, r)))
}

pub(crate) fn current_record(cache: &Path, id: &str) -> io::Result<Option<Value>> {
    let Some((path, record)) = selected_record(cache, id)? else {
        return Ok(None);
    };
    if record["appIds"].as_array().is_some_and(Vec::is_empty)
        && Readers::load(&path, &record)?.apps.is_empty()
    {
        return Err(io::Error::other("guide edition has no local readers"));
    }
    Ok(Some(record))
}

/// An app-scoped, read-only check for a foreground reader. A legacy body has
/// no immutable edition ID; a withdrawn guide or unlinked game must not use it.
pub(crate) fn reader_publication(
    cache: &Path,
    guide: &str,
    app: &str,
) -> io::Result<Option<String>> {
    let Some((path, record)) = selected_record(cache, guide)? else {
        return Ok(None);
    };
    let signed = record["appIds"]
        .as_array()
        .ok_or_else(|| io::Error::other("此离线攻略已撤回"))?;
    if !signed.iter().any(|id| id == app)
        && !Readers::load(&path, &record)?
            .apps
            .iter()
            .any(|id| id == app)
    {
        return Err(io::Error::other("此游戏未关联当前离线攻略"));
    }
    Ok((record["version"] == 2).then(|| record["publicationId"].as_str().unwrap().to_owned()))
}

pub(crate) fn reimport_publication_id(cache: &Path, id: &str) -> io::Result<Option<String>> {
    let Some(record) = current_record(cache, id)?.filter(|r| r["state"] == "pending") else {
        return Ok(None);
    };
    // current_record rejects every v1 receipt below a persisted v2 floor.
    let eligible = if record["version"] == 1 {
        enabled()
    } else {
        floor(&cache.with_file_name(DIRECTORY).join(format!("{id}.json")))?
    };
    Ok(eligible.then(|| record["publicationId"].as_str().unwrap().to_owned()))
}

/// Called under the settings lock with a verified current v2 edition.
pub(crate) fn ensure_edition_floor(cache: &Path, id: &str) -> io::Result<()> {
    if heybox_id(id).is_none() {
        return Err(io::Error::other("invalid edition guide id"));
    }
    persist_floor(&cache.with_file_name(DIRECTORY).join(format!("{id}.json")))
}

fn persist_floor(marker: &Path) -> io::Result<()> {
    if floor(marker)? {
        return Ok(());
    }
    atomic_replace(&marker.with_extension("v2"), ".source-", ".tmp", b"")
        .map_err(|_| io::Error::other("edition is selected but the minimum protocol could not be made durable; retry explicit refresh"))
}

pub(crate) fn has_edition_floor(records: &Path, guide: &str) -> io::Result<bool> {
    floor(&records.join(format!("{guide}.json")))
}

fn floor(marker: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(marker.with_extension("v2")) {
        Ok(m) if m.is_file() && m.len() == 0 => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => Err(io::Error::other(
            "invalid minimum guide publication protocol",
        )),
    }
}

fn encode(receipt: &Value) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(receipt)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_RECORD {
        return Err(io::Error::other("guide publication exceeds 64 KiB"));
    }
    Ok(bytes)
}

fn replace(path: &Path, receipt: &Value) -> io::Result<()> {
    atomic_replace(path, ".source-", ".tmp", &encode(receipt)?)
        .map_err(|_| io::Error::other("could not durably publish guide source state"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_cannot_exceed_the_consumer_record_limit() {
        let images = (0..512)
            .map(|n| (format!("offline-{n:064x}.png"), "a".repeat(64)))
            .collect();
        let error =
            Publication::ready("heybox-123456789012", "1", &["1".to_owned()], images).unwrap_err();
        assert!(error.to_string().contains("64 KiB"));
    }
}

//! Opt-in receipts for the offline Heybox import. The settings directory lock
//! orders first enrollment with whole-cache operations in other sidecars.
use crate::guide_html::heybox_id;
use crate::storage::{
    AtomicReplaceError, ReadError, StoreLock, acquire_store_lock, atomic_replace,
    read_bounded_regular_file,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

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
                if let Some(id) = name
                    .to_str()
                    .and_then(|name| name.strip_suffix(".json"))
                    .filter(|id| heybox_id(id).is_some())
                {
                    pending(&entry.path(), id)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct Publication {
    _scope: Scope,
    _guide: Option<StoreLock>,
    marker: Option<PathBuf>,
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
        let marker = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => Some(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => enroll.then_some(path),
            _ => return Err(io::Error::other("unsafe guide publication marker")),
        };
        Ok(Some(Self {
            _scope: scope,
            _guide: guide,
            marker,
            enroll,
        }))
    }

    /// The first valid staged import creates a sticky, revocable generation
    /// even when a clear or removal happens before any body is installed.
    pub(crate) fn current(&self, id: &str, stage: bool) -> io::Result<Option<[u8; 32]>> {
        let Some(path) = &self.marker else {
            return Ok(None);
        };
        if let Some((_, fingerprint)) = read_record(path, id)? {
            return Ok(Some(fingerprint));
        }
        if stage && self.enroll {
            return pending(path, id).map(Some);
        }
        Ok(None)
    }

    pub(crate) fn forget(&self, app: &str, id: &str, row_exists: bool) -> io::Result<()> {
        let Some(path) = &self.marker else {
            return Ok(());
        };
        let Some((mut record, _)) = read_record(path, id)? else {
            return Ok(());
        };
        if record["state"] == "pending" {
            if row_exists {
                pending(path, id)?;
            }
            return Ok(());
        }
        let apps = record["appIds"]
            .as_array_mut()
            .ok_or_else(|| io::Error::other("invalid publication apps"))?;
        let before = apps.len();
        apps.retain(|value| value.as_str() != Some(app));
        if apps.len() == before {
            return Ok(());
        }
        if apps.is_empty() {
            pending(path, id)?;
        } else {
            replace(path, &record)?;
        }
        Ok(())
    }

    pub(crate) fn pending(&self, id: &str) -> io::Result<()> {
        if let Some(path) = &self.marker {
            pending(path, id)?;
        }
        Ok(())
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

    pub(crate) fn publish(&self, mut receipt: Value, digest: String) -> io::Result<()> {
        let path = self
            .marker
            .as_ref()
            .ok_or_else(|| io::Error::other("missing publication marker"))?;
        receipt["bodySha256"] = Value::String(digest);
        match atomic_replace(path, ".source-", ".tmp", &encode(&receipt)?) {
            Ok(()) => Ok(()),
            Err(AtomicReplaceError::Durability) => {
                // rename was visible. Revoke a ready result of uncertain durability.
                let id = receipt["guideId"]
                    .as_str()
                    .expect("ready has a validated guide id");
                pending(path, id).map_err(|_| {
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

fn pending(path: &Path, id: &str) -> io::Result<[u8; 32]> {
    let publication_id = random_id()?;
    let record = json!({"version":1,"guideId":id,"state":"pending","publicationId":publication_id});
    replace(path, &record)?;
    Ok(Sha256::digest(encode(&record)?).into())
}

fn read_record(path: &Path, id: &str) -> io::Result<Option<(Value, [u8; 32])>> {
    match read_bounded_regular_file(path, MAX_RECORD, None) {
        Ok((Some(bytes), _)) => {
            let record: Value = serde_json::from_slice(&bytes)?;
            if record["version"] != 1
                || record["guideId"] != id
                || !matches!(record["state"].as_str(), Some("ready" | "pending"))
                || !record["publicationId"].as_str().is_some_and(|s| {
                    s.len() == 32
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
            {
                return Err(io::Error::other("unknown guide publication"));
            }
            Ok(Some((record, Sha256::digest(&bytes).into())))
        }
        Err(ReadError::Missing) => Ok(None),
        _ => Err(io::Error::other("cannot read guide publication")),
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

//! Immutable inputs for a published Heybox edition. Writers and reclamation share
//! the settings-directory lock. A reader holds its own file and checks the edition.
use crate::guide_html::heybox_id;
use crate::guide_images::StagedImages;
use crate::guide_sources::{Scope, edition_record};
use crate::storage::{read_bounded_regular_file, sync_directory};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const EDITIONS: &str = "guide-editions-v2";

fn settings(sibling: &Path) -> &Path {
    sibling
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn directory(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("invalid guide edition directory"));
    }
    Ok(())
}

fn mkdir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => sync_directory(path.parent().expect("child directory")),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => directory(path),
        Err(e) => Err(e),
    }
}

fn paths(sibling: &Path, guide: &str, id: &str) -> io::Result<(PathBuf, PathBuf, PathBuf)> {
    if heybox_id(guide).is_none() || !valid_id(id) {
        return Err(io::Error::other("invalid guide or edition"));
    }
    let root = settings(sibling).join(EDITIONS);
    let guides = root.join(guide);
    let edition = guides.join(id);
    Ok((root, guides, edition))
}

fn open_directory(sibling: &Path, guide: &str, id: &str) -> io::Result<PathBuf> {
    let (root, guides, edition) = paths(sibling, guide, id)?;
    for dir in [&root, &guides, &edition] {
        directory(dir)?;
    }
    Ok(edition)
}

pub(crate) fn body_path(sibling: &Path, guide: &str, id: &str) -> io::Result<PathBuf> {
    Ok(open_directory(sibling, guide, id)?.join("body.json"))
}

pub(crate) fn images_dir(sibling: &Path, guide: &str, id: &str) -> io::Result<PathBuf> {
    let images = open_directory(sibling, guide, id)?.join("images");
    directory(&images)?;
    Ok(images)
}

#[derive(Default)]
pub(crate) struct Usage {
    pub(crate) bytes: u64,
    pub(crate) files: u64,
}

fn directories(path: &Path, valid_name: fn(&str) -> bool) -> io::Result<Vec<(String, PathBuf)>> {
    match directory(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if valid_name(&name) {
            if !entry.file_type()?.is_dir() {
                return Err(io::Error::other("invalid guide edition directory entry"));
            }
            out.push((name, entry.path()));
        }
    }
    Ok(out)
}

/// Called on cache accounting and writes. Voice never enumerates the editions.
pub(crate) fn image_usage(sibling: &Path) -> io::Result<Usage> {
    usage(sibling, true)
}

pub(crate) fn body_usage(sibling: &Path) -> io::Result<Usage> {
    usage(sibling, false)
}

fn usage(sibling: &Path, images_only: bool) -> io::Result<Usage> {
    let root = settings(sibling).join(EDITIONS);
    let mut usage = Usage::default();
    for (_, guide) in directories(&root, |name| heybox_id(name).is_some())? {
        for (_, edition) in directories(&guide, valid_id)? {
            if !images_only {
                match fs::symlink_metadata(edition.join("body.json")) {
                    Ok(m) if m.is_file() => {
                        usage.bytes = usage.bytes.saturating_add(m.len());
                        usage.files += 1;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    _ => return Err(io::Error::other("invalid guide edition body")),
                }
                continue;
            }
            let images = edition.join("images");
            match directory(&images) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            }
            for item in fs::read_dir(images)? {
                let entry = item?;
                if !entry.file_type()?.is_file() {
                    return Err(io::Error::other("invalid guide edition image"));
                }
                usage.bytes = usage.bytes.saturating_add(entry.metadata()?.len());
                usage.files += 1;
            }
        }
    }
    Ok(usage)
}

pub(crate) struct Installed(Option<PathBuf>);

impl Installed {
    /// Caller holds Scope until it installs the ready record. Retain the
    /// old generation while checking that old and new both fit the budget.
    pub(crate) fn new(
        cache: &Path,
        guide: &str,
        id: &str,
        body: &[u8],
        images: &StagedImages,
        available_for_editions: u64,
    ) -> io::Result<(Self, BTreeMap<String, String>)> {
        let (root, guides, edition) = paths(cache, guide, id)?;
        let wanted = images.total_bytes().map_err(io::Error::other)?;
        if body.len() as u64 > crate::guides::MAX_CACHE_BYTES
            || image_usage(cache)?.bytes.saturating_add(wanted) > available_for_editions
        {
            return Err(io::Error::other(
                "insufficient quota for the complete new edition",
            ));
        }
        mkdir(&root)?;
        mkdir(&guides)?;
        // A collision must never reuse or delete a pre-existing directory.
        DirBuilder::new().mode(0o700).create(&edition)?;
        let installed = Self(Some(edition.clone()));
        let image_dir = edition.join("images");
        DirBuilder::new().mode(0o700).create(&image_dir)?;
        let manifest = images.install(&image_dir).map_err(io::Error::other)?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(edition.join("body.json"))?;
        file.write_all(body)?;
        file.sync_all()?;
        sync_directory(&image_dir)?;
        sync_directory(&edition)?;
        sync_directory(&guides)?;
        Ok((installed, manifest))
    }

    /// Transfer ownership to the published record, including an uncertain
    /// post-rename directory sync. Recovery can safely reclaim it later.
    pub(crate) fn keep(mut self) {
        self.0.take();
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Called under the settings directory lock after publishing or revoking.
pub(crate) fn reclaim(cache: &Path, guide: &str, keep: Option<&str>) -> io::Result<()> {
    if heybox_id(guide).is_none() || keep.is_some_and(|id| !valid_id(id)) {
        return Err(io::Error::other("invalid guide edition for cleanup"));
    }
    let root = settings(cache).join(EDITIONS);
    match directory(&root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    let guides = root.join(guide);
    for (id, path) in directories(&guides, valid_id)? {
        if Some(id.as_str()) != keep {
            fs::remove_dir_all(path)?;
        }
    }
    match directory(&guides) {
        Ok(()) => {
            if fs::read_dir(&guides)?.next().is_none() {
                fs::remove_dir(&guides)?;
                sync_directory(&root)
            } else {
                sync_directory(&guides)
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Validate the selected edition before deleting a potentially recoverable copy.
fn matches_digest(path: &Path, limit: u64, digest: &serde_json::Value) -> bool {
    matches!(read_bounded_regular_file(path, limit, None), Ok((Some(bytes), _))
        if digest.as_str() == Some(format!("{:x}", Sha256::digest(&bytes)).as_str()))
}

fn recover_guide(cache: &Path, guide: &str, dir: &Path) -> io::Result<()> {
    let record = edition_record(cache, guide)?;
    let Some(record) = record.filter(|r| r["state"] == "ready") else {
        return reclaim(cache, guide, None);
    };
    let id = record["publicationId"].as_str().expect("validated record");
    let editions = directories(dir, valid_id)?;
    if !editions.iter().any(|(name, _)| name == id) {
        return Ok(());
    }
    crate::guide_sources::ensure_edition_floor(cache, guide)?;
    if editions.iter().all(|(name, _)| name == id) {
        return Ok(());
    }
    if intact(cache, guide, &record)? {
        reclaim(cache, guide, Some(id))?;
    }
    Ok(())
}

pub(crate) fn intact(cache: &Path, guide: &str, record: &serde_json::Value) -> io::Result<bool> {
    let id = record["publicationId"].as_str().expect("validated edition");
    let body = body_path(cache, guide, id)?;
    if !matches_digest(&body, crate::guides::MAX_CACHE_BYTES, &record["bodySha256"]) {
        return Ok(false);
    }
    let images = images_dir(cache, guide, id)?;
    Ok(record["images"]
        .as_object()
        .expect("validated manifest")
        .iter()
        .all(|(name, hash)| {
            matches_digest(
                &images.join(name),
                crate::guide_images::MAX_IMAGE_BYTES as u64,
                hash,
            )
        }))
}

pub(crate) fn recover(cache: &Path) -> io::Result<()> {
    let root = settings(cache).join(EDITIONS);
    match directory(&root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    let _scope = Scope::lock(cache)?;
    // A previous process may have exited immediately after rename. Persist the
    // presently visible pointer before removing anything the old one selected.
    let records = settings(cache).join("guide-sources-v1");
    match directory(&records) {
        Ok(()) => sync_directory(&records)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    for (guide, dir) in directories(&root, |name| heybox_id(name).is_some())? {
        if let Err(error) = recover_guide(cache, &guide, &dir) {
            eprintln!("grip-sidecar: skipped guide edition recovery for {guide}: {error}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDirectory;
    use serde_json::json;

    #[test]
    fn recovery_keeps_the_published_directory_and_cleans_an_unreferenced_install() {
        let temp = TestDirectory::new("guides");
        let cache = temp.path();
        let guide = "heybox-123456789abc";
        let current = "a".repeat(32);
        let other = "b".repeat(32);
        let marker_dir = settings(&cache).join("guide-sources-v1");
        fs::create_dir(&marker_dir).unwrap();
        let marker = marker_dir.join(format!("{guide}.json"));
        let image = format!("offline-{}.png", "a".repeat(64));
        for id in [&current, &other] {
            let (_, _, edition) = paths(&cache, guide, id).unwrap();
            fs::create_dir_all(edition.join("images")).unwrap();
            fs::write(edition.join("body.json"), b"{}").unwrap();
            fs::write(edition.join("images").join(&image), b"png").unwrap();
        }
        fs::write(&marker, b"incomplete").unwrap();
        recover(&cache).unwrap();
        assert_eq!(image_usage(&cache).unwrap().bytes, 6);
        let header = json!({"version":2,"guideId":guide,"state":"ready","publicationId":current});
        fs::write(&marker, header.to_string()).unwrap();
        recover(&cache).unwrap();
        assert_eq!(body_usage(&cache).unwrap().bytes, 4);
        let value = json!({"version":2,"guideId":guide,"state":"ready","publicationId":current,
            "appId":"7","appIds":["7"],"bodySha256":format!("{:x}", Sha256::digest(b"{}")),
            "images":{(image.clone()):format!("{:x}",Sha256::digest(b"png"))}});
        let body = body_path(&cache, guide, &current).unwrap();
        let picture = images_dir(&cache, guide, &current).unwrap().join(&image);
        fs::write(&marker, value.to_string()).unwrap();
        fs::write(&body, b"[]").unwrap();
        recover(&cache).unwrap();
        assert_eq!(body_usage(&cache).unwrap().files, 2);
        fs::write(&body, b"{}").unwrap();
        fs::write(&picture, b"bad").unwrap();
        recover(&cache).unwrap();
        assert_eq!(image_usage(&cache).unwrap().files, 2);
        fs::write(&picture, b"png").unwrap();
        fs::write(&marker, value.to_string()).unwrap();
        recover(&cache).unwrap();
        assert_eq!(image_usage(&cache).unwrap().files, 1);
        assert!(marker.with_extension("v2").is_file());
        assert!(body_path(&cache, guide, &current).unwrap().is_file());
        assert!(body_path(&cache, guide, &other).is_err());
        let revoked = json!({"version":2,"guideId":guide,"state":"pending","publicationId":other});
        fs::write(marker, revoked.to_string()).unwrap();
        recover(&cache).unwrap();
        assert_eq!(image_usage(&cache).unwrap().bytes, 0);
    }
}

//! Once the v2 pointer is durable, its legacy body is the recoverable list of
//! old pins. Remove unshared pins first and the body last so a crash can retry.
use super::*;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;

fn pin_lock(cache: &Path, mode: libc::c_int) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(cache)?;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), mode) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(super) fn protect_pins(cache: &Path) -> Result<File, GuideError> {
    // The settings directory already exists under Scope. The normal guide clear
    // removes entries but retains this inode, so overlapping tokens share it.
    match fs::DirBuilder::new().mode(0o700).create(cache) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        other => other.map_err(publication_error)?,
    }
    pin_lock(cache, libc::LOCK_SH).map_err(publication_error)
}

impl GuideReader {
    pub(crate) fn resume_retirement(&self, images: &GuideImageCache) {
        if self
            .cache_directory
            .with_file_name("guide-editions-v2")
            .is_dir()
        {
            match Scope::lock(&self.cache_directory) {
                Ok(_scope) => self.retire_migrated(images, None),
                Err(error) => eprintln!("grip-sidecar: skipped legacy pin recovery: {error}"),
            }
        }
    }

    /// The caller holds the settings lock. Registration of an image-using
    /// legacy token also holds it while taking the shared guide-directory lock.
    pub(super) fn retire_migrated(
        &self,
        images: &GuideImageCache,
        installed: Option<(&str, &str)>,
    ) {
        if let Err(error) = self.retire_locked(images, installed) {
            eprintln!("grip-sidecar: skipped retired guide cleanup: {error}");
        }
    }

    fn retire_locked(
        &self,
        images: &GuideImageCache,
        installed: Option<(&str, &str)>,
    ) -> Result<(), GuideError> {
        if !self
            .cache_directory
            .with_file_name("guide-editions-v2")
            .is_dir()
        {
            return Ok(());
        }
        let _idle = match pin_lock(&self.cache_directory, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(file) => file,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(());
            }
            Err(e) => return Err(publication_error(e)),
        };
        let mut raw_guides = Vec::new();
        let mut obsolete = HashSet::new();
        let records = self.cache_directory.with_file_name("guide-sources-v1");
        let Some(entries) = read_cache_directory(&self.cache_directory)? else {
            return Ok(());
        };
        for entry in entries {
            let entry = entry.map_err(publication_error)?;
            let filename = entry.file_name();
            let Some(id) = filename
                .to_str()
                .and_then(|s| s.strip_suffix(".json"))
                .filter(|s| valid_resource_id(s))
            else {
                continue;
            };
            raw_guides.push(id.to_owned());
            if heybox_id(id).is_none()
                || !crate::guide_sources::has_edition_floor(&records, id)
                    .map_err(publication_error)?
            {
                continue;
            }
            let Ok(Some(record)) = crate::guide_sources::edition_record(&self.cache_directory, id)
            else {
                continue;
            };
            if record["state"] != "ready" {
                continue;
            }
            let version = record["publicationId"].as_str().expect("validated edition");
            if installed == Some((id, version))
                || crate::edition_files::intact(&self.cache_directory, id, &record)
                    .map_err(publication_error)?
            {
                obsolete.insert(id.to_owned());
            }
        }
        if obsolete.is_empty() {
            return Ok(());
        }
        // A resumed writer can see a pointer or floor from a crashed rename.
        sync_directory(&records).map_err(publication_error)?;
        let mut retained = HashSet::new();
        let mut retired = HashSet::new();
        for id in raw_guides {
            let body = self
                .read_selected_body(&id, CacheRead::UnretainedBody, None)?
                .ok_or_else(|| GuideError::cache("旧正文已变化，未清理图片"))?;
            let urls = document_image_urls(&body)?;
            if obsolete.contains(&id) {
                retired.extend(urls);
            } else {
                retained.extend(urls);
            }
        }
        retired.retain(|url| !retained.contains(url));
        images
            .retire_pins(&retired)
            .map_err(editions::image_error)?;
        for id in obsolete {
            fs::remove_file(self.cache_path(&id)).map_err(publication_error)?;
            lock(&self.memo).remove(&id);
            lock(&self.summaries).remove(&id);
        }
        sync_directory(&self.cache_directory).map_err(publication_error)
    }
}

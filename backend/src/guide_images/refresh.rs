use super::*;
use std::io::Seek;

const STAGING: &str = ".refresh-v1";

/// The unlinked data descriptor is private to this import. A sparse, locked
/// reservation accounts for its bytes across sidecars without retaining data
/// after a crash. The next reservation reaps abandoned accounting files.
struct StagedImage {
    data: File,
    length: u64,
    name: String,
    digest: String,
}

struct Ticket {
    file: File,
    path: PathBuf,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) struct StagedImages {
    urls: HashSet<String>,
    keys: KeyLockPool,
    files: Mutex<HashMap<String, StagedImage>>,
    ticket: Mutex<Option<Ticket>>,
}

impl GuideImageCache {
    pub(crate) fn refresh_quota(&self) -> u64 {
        read_bounded_regular_file(&self.cache_directory.join("quota.json"), 128, None)
            .ok()
            .and_then(|(bytes, _)| serde_json::from_slice::<u64>(&bytes?).ok())
            .filter(|bytes| valid_disk_limit(*bytes))
            .unwrap_or_else(|| self.disk_limit.load(Ordering::Relaxed))
    }

    pub(crate) fn legacy_disk_bytes(&self) -> u64 {
        let _disk = lock(&self.disk_lock);
        self.managed_entries_locked().iter().map(|e| e.size).sum()
    }

    pub(crate) fn start_refresh(&self, urls: &HashSet<String>) -> Result<StagedImages, ImageError> {
        // A ready record has a 64 KiB limit; 512 distinct SHA pairs alone exceed it.
        if urls.len() > 512 {
            return Err(ImageError::validation("单篇攻略的换图清单过大"));
        }
        let urls = urls
            .iter()
            .map(|url| canonical_image_url(url))
            .collect::<Result<_, _>>()?;
        Ok(StagedImages {
            urls,
            keys: KeyLockPool::default(),
            files: Mutex::default(),
            ticket: Mutex::default(),
        })
    }

    pub(crate) fn refresh_one(&self, stage: &StagedImages, url: &str) -> Result<(), ImageError> {
        let url = canonical_image_url(url)?;
        if !stage.urls.contains(&url) {
            return Err(ImageError::validation("图片不在本次攻略清单中"));
        }
        stage.keys.with(&url, || {
            if lock(&stage.files).contains_key(&url) {
                return Ok(());
            }
            // Only this explicit operation bypasses the ordinary URL cache.
            let (mime, bytes) = (self.fetcher)(&url, REQUEST_TIMEOUT, self.limits.max_image_bytes)?;
            let image = self.validate(&mime, bytes)?;
            self.stage_image(stage, &url, &image)
        })
    }

    pub(crate) fn stage_pinned(&self, urls: &HashSet<String>) -> Result<StagedImages, ImageError> {
        let stage = self.start_refresh(urls)?;
        let _disk = lock(&self.disk_lock);
        if !stage.urls.is_empty() && !safe_directory(&self.cache_directory) {
            return Err(ImageError::download("图片缓存目录不可用"));
        }
        for url in &stage.urls {
            let image = self
                .candidate_paths(url)
                .into_iter()
                .filter(|(_, path)| offline_path(path))
                .find_map(|(mime, path)| {
                    let (bytes, _) =
                        read_bounded_regular_file(&path, self.limits.max_image_bytes as u64, None)
                            .ok()?;
                    self.validate(mime, bytes?).ok()
                })
                .ok_or_else(|| ImageError::download("缺少本次导入所需的有效离线图片"))?;
            self.stage_image(&stage, url, &image)?;
        }
        Ok(stage)
    }

    pub(crate) fn render_published(&self, name: &str, bytes: Vec<u8>) -> Result<Value, ImageError> {
        Ok(response(self.published_image(name, bytes)?.as_ref(), true))
    }

    pub(crate) fn stage_published_image(
        &self,
        stage: &StagedImages,
        url: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<(), ImageError> {
        let image = self.published_image(name, bytes)?;
        self.stage_image(stage, url, &image)
    }

    fn published_image(&self, name: &str, bytes: Vec<u8>) -> Result<Arc<ImageData>, ImageError> {
        let mime = name
            .rsplit_once('.')
            .and_then(|(_, ext)| mime_for_extension(ext))
            .filter(|_| name.starts_with("offline-") && managed_cache_name(name))
            .ok_or_else(|| ImageError::validation("已发布的图片名称无效"))?;
        self.validate(mime, bytes)
    }

    fn stage_image(
        &self,
        stage: &StagedImages,
        url: &str,
        image: &ImageData,
    ) -> Result<(), ImageError> {
        ensure_private_directory(&self.cache_directory).map_err(image_write_error)?;
        let directory = self.cache_directory.join(STAGING);
        ensure_private_directory(&directory).map_err(image_write_error)?;
        let length = image.body.len() as u64;
        let digest = format!("{:x}", Sha256::digest(&image.body));
        // Grow one reservation per candidate. A batch with many images scans
        // other active imports only, and concurrent network requests stay outside.
        let mut ticket = lock(&stage.ticket);
        let (mut writer, data) = reserve(&directory, length, self.refresh_quota(), &mut ticket)?;
        if let Err(error) = writer.write_all(&image.body) {
            let retained = lock(&stage.files).values().map(|image| image.length).sum();
            ticket
                .as_ref()
                .expect("reserved")
                .file
                .set_len(retained)
                .map_err(image_write_error)?;
            return Err(image_write_error(error));
        }
        let extension = extension_for_mime(&image.mime_type).expect("validated image type");
        let name = format!("offline-{}.{extension}", cache_digest(url));
        lock(&stage.files).insert(
            url.to_owned(),
            StagedImage {
                data,
                length,
                name,
                digest,
            },
        );
        Ok(())
    }
}

impl StagedImages {
    pub(crate) fn total_bytes(&self) -> Result<u64, ImageError> {
        let files = lock(&self.files);
        self.complete(&files)?;
        Ok(files.values().map(|image| image.length).sum())
    }

    /// The caller owns this new, unpublished directory and cleans it on error.
    pub(crate) fn install(&self, directory: &Path) -> Result<BTreeMap<String, String>, ImageError> {
        let files = lock(&self.files);
        self.complete(&files)?;
        ensure_private_directory(directory).map_err(image_write_error)?;
        let mut manifest = BTreeMap::new();
        for image in files.values() {
            let target = directory.join(&image.name);
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(target)
                .map_err(image_write_error)?;
            let mut data = &image.data;
            data.rewind().map_err(image_write_error)?;
            let written = io::copy(&mut data, &mut output).map_err(image_write_error)?;
            if written != image.length {
                return Err(ImageError::download("暂存图片长度发生变化"));
            }
            output.sync_all().map_err(image_write_error)?;
            manifest.insert(image.name.clone(), image.digest.clone());
        }
        sync_directory(directory).map_err(image_write_error)?;
        Ok(manifest)
    }

    fn complete(&self, files: &HashMap<String, StagedImage>) -> Result<(), ImageError> {
        if files.len() != self.urls.len() {
            return Err(ImageError::download("本篇图片尚未全部就绪"));
        }
        Ok(())
    }
}

fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn reserve(
    directory: &Path,
    length: u64,
    limit: u64,
    ticket: &mut Option<Ticket>,
) -> Result<(File, File), ImageError> {
    let gate = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(directory)
        .map_err(image_write_error)?;
    flock(&gate, libc::LOCK_EX).map_err(image_write_error)?;
    let mut used = 0u64;
    for entry in fs::read_dir(directory).map_err(image_write_error)? {
        let entry = entry.map_err(image_write_error)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(hex) = name
            .strip_prefix(".data.")
            .and_then(|s| s.strip_suffix(".tmp"))
        {
            if hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                fs::remove_file(entry.path()).map_err(image_write_error)?;
            }
            continue;
        }
        let Some(hex) = name
            .strip_prefix(".quota.")
            .and_then(|s| s.strip_suffix(".tmp"))
        else {
            continue;
        };
        if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(entry.path())
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(image_write_error(error)),
        };
        let meta = file.metadata().map_err(image_write_error)?;
        if !meta.is_file() {
            return Err(ImageError::download("图片暂存额度文件无效"));
        }
        match flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => match fs::remove_file(entry.path()) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                result => result.map_err(image_write_error)?,
            },
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                used = used.saturating_add(meta.len())
            }
            Err(error) => return Err(image_write_error(error)),
        }
    }
    if used.saturating_add(length) > limit {
        return Err(ImageError::new(
            ImageErrorKind::Capacity,
            "暂存图片已达到图片额度",
        ));
    }
    if ticket.is_none() {
        let (file, path) = create_temporary(directory, "quota").map_err(image_write_error)?;
        let fresh = Ticket { file, path };
        flock(&fresh.file, libc::LOCK_EX).map_err(image_write_error)?;
        *ticket = Some(fresh);
    }
    let file = &ticket.as_ref().expect("reservation exists").file;
    // Unlink before writing any image bytes. A killed process only leaves
    // a sparse reservation and, in this tiny interval, an empty data name.
    let (writer, path) = create_temporary(directory, "data").map_err(image_write_error)?;
    let reader = File::open(&path);
    fs::remove_file(path).map_err(image_write_error)?;
    let reader = reader.map_err(image_write_error)?;
    let held = file.metadata().map_err(image_write_error)?.len();
    file.set_len(
        held.checked_add(length)
            .ok_or_else(|| ImageError::download("暂存大小无效"))?,
    )
    .map_err(image_write_error)?;
    Ok((writer, reader))
}

#[cfg(test)]
mod tests;

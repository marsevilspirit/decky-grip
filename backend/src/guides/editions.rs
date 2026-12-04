use super::*;

impl GuideReader {
    pub(crate) fn reader_publication(
        &self,
        guide_id: &str,
        app_id: &str,
    ) -> Result<Option<String>, GuideError> {
        crate::guide_sources::reader_publication(&self.cache_directory, guide_id, app_id)
            .map_err(publication_error)
    }

    pub(crate) fn reimport_publication_id(
        &self,
        guide_id: &str,
    ) -> Result<Option<String>, GuideError> {
        validate_guide_id(guide_id)?;
        crate::guide_sources::reimport_publication_id(&self.cache_directory, guide_id)
            .map_err(publication_error)
    }

    pub(crate) fn link_offline(
        &self,
        guide_id: &str,
        app_id: &str,
        positions: &ReaderPositionStore,
        images: &GuideImageCache,
        reimport_id: Option<&str>,
    ) -> Result<bool, GuideError> {
        let key = format!("{app_id}:{guide_id}");
        crate::reader_positions::validate_guide_key(&key)
            .map_err(|e| GuideError::validation(e.message()))?;
        self.guide_locks.with(guide_id, || {
            let scope = Scope::lock(&self.cache_directory).map_err(publication_error)?;
            let record = if let Some(expected) = reimport_id {
                // This only authorizes a future download. The tombstone remains selected.
                if self.reimport_publication_id(guide_id)?.as_deref() != Some(expected) {
                    return Err(GuideError::cache("撤回的指南版本已变化，请重新检查"));
                }
                crate::guide_sources::current_record(&self.cache_directory, guide_id)
                    .map_err(publication_error)?
            } else {
                self.require_complete_offline(guide_id, images)?
            };
            positions
                .link_if_missing(&key)
                .map_err(|e| GuideError::cache(e.message()))?;
            if let Some(record) = record {
                scope
                    .link_reader(guide_id, app_id, &record)
                    .map_err(publication_error)?;
            }
            Ok(true)
        })
    }

    fn require_complete_offline(
        &self,
        guide_id: &str,
        images: &GuideImageCache,
    ) -> Result<Option<Value>, GuideError> {
        let record = crate::guide_sources::current_record(&self.cache_directory, guide_id)
            .map_err(publication_error)?;
        let guide = self
            .read_selected_body(guide_id, CacheRead::UnretainedBody, record.as_ref())?
            .filter(|g| g["offline"] == true)
            .ok_or_else(|| GuideError::cache("没有可关联的离线指南"))?;
        let urls = document_image_urls(&guide)?;
        if let Some(id) = guide["publicationId"].as_str() {
            if self.published_image_count(guide_id, id, &urls)? != urls.len() {
                return Err(GuideError::cache("离线指南图片不可用"));
            }
        } else {
            let (_disk, manifest) = images
                .downloaded_guard(&urls, record.is_some())
                .map_err(image_error)?;
            if record
                .as_ref()
                .is_some_and(|r| r["images"] != json!(manifest))
            {
                return Err(GuideError::cache("已发布图片校验失败"));
            }
        }
        Ok(record)
    }

    pub fn refresh_image(
        &self,
        guide_id: &str,
        token: &str,
        url: &str,
        images: &GuideImageCache,
    ) -> Result<bool, GuideError> {
        validate_guide_id(guide_id)?;
        let refresh = lock(&self.prepared)
            .get(guide_id)
            .filter(|c| c.token == token)
            .and_then(|c| c.refresh.clone())
            .ok_or_else(|| GuideError::cache("图片刷新任务已失效"))?;
        images.refresh_one(&refresh, url).map_err(image_error)?;
        if lock(&self.prepared)
            .get(guide_id)
            .is_none_or(|c| c.token != token)
        {
            return Err(GuideError::cache("图片刷新任务已失效"));
        }
        Ok(true)
    }

    pub(super) fn install_edition(
        &self,
        guide: &str,
        candidate: &Value,
        staged: &StagedImages,
        images: &GuideImageCache,
        publication: &Publication,
        binding: &ImportAssociation<'_>,
    ) -> Result<Value, GuideError> {
        let mut document = candidate.clone();
        document["offline"] = json!(true);
        let mut bytes =
            serde_json::to_vec(&document).map_err(|_| GuideError::cache("指南无法编码"))?;
        bytes.push(b'\n');
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Err(GuideError::cache("指南正文过大"));
        }
        let mut receipt = Publication::ready(guide, binding.app, &[], Default::default())
            .map_err(publication_error)?;
        let id = receipt["publicationId"].as_str().unwrap().to_owned();
        let installed = self.stage_edition(&mut receipt, &bytes, staged, images)?;
        binding
            .store
            .with_existing_apps(&format!("{}:{guide}", binding.app), |mut apps| {
                publication.publishable_apps(guide, binding.app, &mut apps)?;
                receipt["appIds"] = json!(apps);
                publication.switch_edition(&receipt, installed)
            })
            .map_err(|e| GuideError::cache(e.message()))?
            .map_err(publication_error)?;
        self.reclaim_editions(guide, &id);
        document["publicationId"] = json!(id);
        Ok(with_cache_status(&document, true, false))
    }

    pub(super) fn stage_edition(
        &self,
        receipt: &mut Value,
        bytes: &[u8],
        staged: &StagedImages,
        images: &GuideImageCache,
    ) -> Result<crate::edition_files::Installed, GuideError> {
        let guide = receipt["guideId"].as_str().expect("writer receipt");
        let id = receipt["publicationId"].as_str().expect("writer receipt");
        let wanted = staged.total_bytes().map_err(image_error)?;
        let needed = crate::edition_files::image_usage(&self.cache_directory)
            .map_err(publication_error)?
            .bytes
            .saturating_add(wanted);
        let fits = || {
            needed
                <= images
                    .refresh_quota()
                    .saturating_sub(images.legacy_disk_bytes())
        };
        if !fits() {
            // A different sidecar may have released its last pin lease since
            // a prior migration. Retry retirement before refusing this update.
            self.retire_migrated(images, None);
            if !fits() {
                return Err(publication_error(io::Error::other(
                    "insufficient quota for the complete new edition",
                )));
            }
        }
        let (installed, manifest) =
            crate::edition_files::Installed::new(&self.cache_directory, guide, id, bytes, staged)
                .map_err(publication_error)?;
        receipt["version"] = json!(2);
        receipt["images"] = json!(manifest);
        receipt["bodySha256"] = json!(format!("{:x}", Sha256::digest(bytes)));
        Publication::check_size(receipt).map_err(publication_error)?;
        Ok(installed)
    }

    pub(super) fn reclaim_editions(&self, guide: &str, id: &str) {
        if let Err(error) = crate::edition_files::reclaim(&self.cache_directory, guide, Some(id)) {
            eprintln!("grip-sidecar: skipped old guide edition cleanup: {error}");
        }
    }

    pub fn get_published_image(
        &self,
        guide: &str,
        publication_id: &str,
        url: &str,
        images: &GuideImageCache,
    ) -> Result<Option<Value>, GuideError> {
        validate_guide_id(guide)?;
        let current = || {
            crate::guide_sources::edition_record(&self.cache_directory, guide)
                .map_err(publication_error)
        };
        let Some(record) = current()?.filter(|r| {
            r["state"] == "ready" && r["publicationId"].as_str() == Some(publication_id)
        }) else {
            return Ok(None);
        };
        let Some((filename, expected)) = image_entry(&record, url)? else {
            return Ok(None);
        };
        let directory =
            crate::edition_files::images_dir(&self.cache_directory, guide, publication_id)
                .map_err(publication_error)?;
        let (Some(bytes), _) = read_bounded_regular_file(
            &directory.join(filename),
            crate::guide_images::MAX_IMAGE_BYTES as u64,
            None,
        )
        .map_err(|_| GuideError::cache("已发布图片无法读取"))?
        else {
            unreachable!()
        };
        if expected != format!("{:x}", Sha256::digest(&bytes)) {
            return Err(GuideError::cache("已发布图片校验失败"));
        }
        let value = images
            .render_published(filename, bytes)
            .map_err(|e| GuideError::cache(e.message()))?;
        Ok(current()?.filter(|r| r == &record).map(|_| value))
    }

    pub fn published_image_count(
        &self,
        guide: &str,
        publication_id: &str,
        urls: &HashSet<String>,
    ) -> Result<usize, GuideError> {
        validate_guide_id(guide)?;
        let current = || {
            crate::guide_sources::edition_record(&self.cache_directory, guide)
                .map_err(publication_error)
        };
        let Some(record) = current()?.filter(|r| {
            r["state"] == "ready" && r["publicationId"].as_str() == Some(publication_id)
        }) else {
            return Err(GuideError::cache("已发布指南版本已变化"));
        };
        let dir = crate::edition_files::images_dir(&self.cache_directory, guide, publication_id)
            .map_err(publication_error)?;
        let mut count = 0;
        for url in urls {
            let Some((name, digest)) = image_entry(&record, url)? else {
                continue;
            };
            let path = dir.join(name);
            let known = lock(&self.verified_edition_images)
                .get(&path)
                .filter(|(_, sha)| sha == digest)
                .map(|(sig, _)| *sig);
            if let Ok((bytes, signature)) =
                read_bounded_regular_file(&path, crate::guide_images::MAX_IMAGE_BYTES as u64, known)
            {
                if let Some(bytes) = bytes {
                    if format!("{:x}", Sha256::digest(bytes)) != digest {
                        continue;
                    }
                    let mut memo = lock(&self.verified_edition_images);
                    if memo.len() >= 4096 {
                        memo.clear();
                    }
                    memo.insert(path, (signature, digest.to_owned()));
                }
                count += 1;
            }
        }
        if current()?.as_ref() != Some(&record) {
            return Err(GuideError::cache("已发布指南版本已变化"));
        }
        Ok(count)
    }
}

pub(super) fn image_entry<'a>(
    record: &'a Value,
    url: &str,
) -> Result<Option<(&'a str, &'a str)>, GuideError> {
    let normalized = crate::guide_images::canonical_image_url(url)
        .map_err(|e| GuideError::validation(e.message()))?;
    let prefix = format!("offline-{:x}", Sha256::digest(normalized.as_bytes()));
    let files = record["images"]
        .as_object()
        .ok_or_else(|| GuideError::cache("无效图片清单"))?;
    let mut entry = None;
    for ext in ["gif", "jpg", "png", "webp"] {
        if let Some((k, v)) = files.get_key_value(&format!("{prefix}.{ext}")) {
            if entry.is_some() {
                return Err(GuideError::cache("重复的图片清单项"));
            }
            entry = Some((
                k.as_str(),
                v.as_str()
                    .ok_or_else(|| GuideError::cache("无效图片摘要"))?,
            ));
        }
    }
    Ok(entry)
}

pub(super) fn image_error(error: crate::guide_images::ImageError) -> GuideError {
    use crate::guide_images::ImageErrorKind;
    let kind = match error.kind() {
        ImageErrorKind::Capacity => GuideErrorKind::Capacity,
        ImageErrorKind::Validation => GuideErrorKind::Validation,
        ImageErrorKind::Download => GuideErrorKind::Download,
    };
    GuideError::new(kind, error.message())
}

//! A local edit replaces only an already-published edition. The input never
//! selects a filesystem path, network image, or additional authorized game.
use super::*;

impl GuideReader {
    pub(crate) fn reimport_local(
        &self,
        app: &str,
        guide: &str,
        expected: &str,
        body: &[u8],
        positions: &ReaderPositionStore,
        images: &GuideImageCache,
    ) -> Result<Value, GuideError> {
        let key = format!("{app}:{guide}");
        crate::reader_positions::validate_guide_key(&key)
            .map_err(|e| GuideError::validation(e.message()))?;
        let cache = &self.cache_directory;
        // This entry cannot enroll a source, even on a completely fresh installation.
        if crate::guide_sources::edition_record(cache, guide)
            .map_err(publication_error)?
            .is_none()
        {
            return Err(GuideError::cache("需要已登记的本地版本"));
        }
        self.guide_locks.with(guide, || {
            // All publishing, revocation and recovery writers hold this settings-directory lock.
            // Non-enrollment mode never creates a marker, floor, epoch or guide lock.
            let publication = Publication::lock(cache, guide, false)
                .map_err(publication_error)?
                .ok_or_else(|| GuideError::cache("当前来源未登记"))?;
            let record = publication
                .record(guide)
                .map_err(publication_error)?
                .filter(|r| {
                    r["version"] == 2 && r["state"] == "ready" && r["publicationId"] == expected
                })
                .ok_or_else(|| GuideError::cache("当前发布版本不匹配"))?;
            let authorized = record["appIds"].as_array().expect("validated ready record");
            if !publication.has_floor().map_err(publication_error)?
                || !authorized.iter().any(|id| id == app)
                || positions
                    .get(&key)
                    .map_err(|e| GuideError::cache(e.message()))?
                    .is_null()
            {
                return Err(GuideError::cache("当前游戏未获授权使用此发布版本"));
            }
            let body_path = crate::edition_files::body_path(cache, guide, expected)
                .map_err(publication_error)?;
            let old_bytes = verified_file(
                &body_path,
                MAX_CACHE_BYTES,
                record["bodySha256"]
                    .as_str()
                    .expect("validated ready record"),
            )?;
            let same_body = old_bytes == body;
            drop(old_bytes);
            let input = self.validate_local_body(guide, body, &record)?;
            let same = same_body && input.urls.len() == record["images"].as_object().unwrap().len();
            let staged = if same {
                None
            } else {
                Some(
                    images
                        .start_refresh(&input.urls)
                        .map_err(editions::image_error)?,
                )
            };
            let directory = crate::edition_files::images_dir(cache, guide, expected)
                .map_err(publication_error)?;
            for url in &input.urls {
                let (name, digest) = editions::image_entry(&record, url)?
                    .ok_or_else(|| GuideError::cache("无法定位已发布图片"))?;
                let bytes = verified_file(
                    &directory.join(name),
                    crate::guide_images::MAX_IMAGE_BYTES as u64,
                    digest,
                )?;
                if let Some(stage) = &staged {
                    images
                        .stage_published_image(stage, url, name, bytes)
                        .map_err(editions::image_error)?;
                }
            }

            let Some(staged) = staged else {
                return positions
                    .with_existing_apps(&key, |_| json!({"publicationId":expected,"changed":false}))
                    .map_err(|e| GuideError::cache(e.message()));
            };
            let mut next = Publication::ready(guide, app, &[], Default::default())
                .map_err(publication_error)?;
            let installed = self.stage_edition(&mut next, input.bytes, &staged, images)?;
            let id = next["publicationId"].as_str().unwrap().to_owned();
            positions
                .with_existing_apps(&key, |mut apps| {
                    apps.retain(|id| {
                        authorized
                            .binary_search_by(|value| value.as_str().unwrap().cmp(id))
                            .is_ok()
                    });
                    next["appIds"] = json!(apps);
                    publication.switch_edition(&next, installed)
                })
                .map_err(|e| GuideError::cache(e.message()))?
                .map_err(publication_error)?;
            self.reclaim_editions(guide, &id);
            Ok(json!({"publicationId":id,"changed":true}))
        })
    }
}

fn verified_file(path: &Path, limit: u64, digest: &str) -> Result<Vec<u8>, GuideError> {
    let (Some(bytes), _) = read_bounded_regular_file(path, limit, None)
        .map_err(|_| GuideError::cache("已发布文件无法读取"))?
    else {
        unreachable!("no cached signature")
    };
    if format!("{:x}", Sha256::digest(&bytes)) != digest {
        return Err(GuideError::cache("已发布文件校验失败"));
    }
    Ok(bytes)
}

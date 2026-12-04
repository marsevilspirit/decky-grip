use crate::guide_images::GuideImageCache;
use crate::guides::{GuideReader, MAX_CACHE_BYTES};
use crate::reader_positions::ReaderPositionStore;
use serde_json::Value;
use std::io::{self, Read};
use std::path::Path;

/// The standalone editor command accepts the document itself, never a path to read via RPC.
pub fn import_local_edition(
    positions: &Path,
    app: &str,
    guide: &str,
    expected: &str,
    input: impl Read,
) -> io::Result<Value> {
    if !positions.is_absolute() || positions.file_name().is_none() {
        return Err(io::Error::other("expected an absolute positions file path"));
    }
    if !crate::positions::valid_id(app)
        || crate::guide_html::heybox_id(guide).is_none()
        || !crate::edition_files::valid_id(expected)
    {
        return Err(io::Error::other(
            "invalid application, guide or publication ID",
        ));
    }
    if !crate::guide_sources::enabled() {
        return Err(io::Error::other("当前来源未启用发布功能"));
    }
    let mut body = Vec::new();
    input.take(MAX_CACHE_BYTES + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX_CACHE_BYTES {
        return Err(io::Error::other("local guide body exceeds 20 MiB"));
    }
    GuideReader::for_local_import(positions.with_file_name("guides"))
        .reimport_local(
            app,
            guide,
            expected,
            &body,
            &ReaderPositionStore::new(positions.with_file_name("reader_positions.json")),
            &GuideImageCache::for_local_import(positions.with_file_name("images")),
        )
        .map_err(io::Error::other)
}

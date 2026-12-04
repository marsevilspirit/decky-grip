//! Validate the exact offline file selected by the player. The parsed view is
//! disposable. The publisher receives the original bytes, including whitespace.
use super::{GuideError, GuideReader, MAX_CACHE_BYTES, editions};
use crate::guide_html::{MAX_SECTIONS, heybox_id, local_edition_image_urls};
use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fmt;

pub(super) struct LocalBody<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) urls: HashSet<String>,
}

impl GuideReader {
    pub(super) fn validate_local_body<'a>(
        &self,
        guide: &str,
        bytes: &'a [u8],
        record: &Value,
    ) -> Result<LocalBody<'a>, GuideError> {
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Err(GuideError::validation("离线指南文件超过 20 MiB"));
        }
        if heybox_id(guide).is_none()
            || record["guideId"] != guide
            || record["version"] != 2
            || record["state"] != "ready"
        {
            return Err(GuideError::validation("仅支持当前已发布的小黑盒离线指南"));
        }
        let mut input = serde_json::Deserializer::from_slice(bytes);
        let document = Input::Document
            .deserialize(&mut input)
            .and_then(|doc| input.end().map(|()| doc))
            .map_err(|_| GuideError::validation("离线指南 JSON 格式无效或含重复、未知字段"))?;
        if document["schemaVersion"] != 2 || document["offline"] != true {
            return Err(GuideError::validation(
                "需要 schemaVersion 2 的离线指南正文",
            ));
        }
        self.validate_cached_document(guide, &document)
            .map_err(|err| GuideError::validation(err.message()))?;
        let mut urls = HashSet::new();
        for section in document["sections"].as_array().expect("validated sections") {
            for url in local_edition_image_urls(section["html"].as_str().expect("validated HTML"))
                .map_err(|_| GuideError::validation("本地正文含无法离线显示的图片"))?
            {
                if !urls.contains(&url) && editions::image_entry(record, &url)?.is_none() {
                    return Err(GuideError::validation(
                        "本地正文引用了当前发布版本以外的图片",
                    ));
                }
                urls.insert(url);
            }
        }
        Ok(LocalBody { bytes, urls })
    }
}

// Value alone keeps the last occurrence of duplicate keys. Decode only the two
// allowed object shapes and one bounded section array before checking semantics.
#[derive(Clone, Copy)]
enum Input {
    Document,
    Sections,
    Section,
}

impl<'de> DeserializeSeed<'de> for Input {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<Value, D::Error> {
        match self {
            Self::Sections => de.deserialize_seq(self),
            Self::Document | Self::Section => de.deserialize_map(self),
        }
    }
}

impl<'de> Visitor<'de> for Input {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an offline guide document with a bounded list of sections")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if fields.contains_key(&key) {
                return Err(A::Error::custom("duplicate guide field"));
            }
            let value = match (self, key.as_str()) {
                (Self::Document, "sections") => map.next_value_seed(Self::Sections)?,
                (Self::Document, "schemaVersion" | "fetchedAt") => {
                    Value::from(map.next_value::<u64>()?)
                }
                (Self::Document, "offline") => Value::from(map.next_value::<bool>()?),
                (Self::Document, "guideId" | "sourceUrl" | "title" | "author")
                | (Self::Section, "id" | "title" | "html") => {
                    Value::from(map.next_value::<String>()?)
                }
                _ => return Err(A::Error::custom("unknown guide field")),
            };
            fields.insert(key, value);
        }
        Ok(Value::Object(fields))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut sections = Vec::new();
        while let Some(section) = seq.next_element_seed(Self::Section)? {
            if sections.len() == MAX_SECTIONS {
                return Err(A::Error::custom("too many guide sections"));
            }
            sections.push(section);
        }
        Ok(Value::Array(sections))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guide_html::{localize_guide_images, sanitize_import_fragment, source_url};
    use crate::test_support::TestDirectory;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    const GUIDE: &str = "heybox-012345abcdef";
    const PIC: &str = "https://imgheybox.max-c.com/folder/map.png?w=20&v=3";

    fn reader(dir: &TestDirectory) -> GuideReader {
        GuideReader::with_fetcher(
            dir.path(),
            |_, _, _| panic!("unexpected network read"),
            || 1000,
        )
    }

    fn receipt() -> Value {
        let image = format!("offline-{:x}.png", Sha256::digest(PIC));
        json!({"version":2,"state":"ready","guideId":GUIDE,"images":{image:"d".repeat(64)}})
    }

    fn document(html: &str) -> Value {
        json!({"schemaVersion":2, "offline":true, "guideId":GUIDE, "sourceUrl":source_url(GUIDE),
               "title":"我的指南", "author":"作者", "fetchedAt":1000,
               "sections":[{"id":"1", "title":"路线", "html":html}]})
    }

    #[test]
    fn local_input_preserves_the_chosen_bytes_and_uses_only_the_selected_images() {
        let dir = TestDirectory::new("guides");
        let reader = reader(&dir);
        let r = receipt();
        // Existing canonicalization encodes '&' inside the HTML attribute.
        let img = sanitize_import_fragment(&format!("<img src='{PIC}'>"))
            .unwrap()
            .0;
        let raw = format!(
            "   {}\r\n",
            serde_json::to_string_pretty(&document(&format!("<p>向西。</p>{img}{img}"))).unwrap()
        );
        let found = reader
            .validate_local_body(GUIDE, raw.as_bytes(), &r)
            .unwrap();
        assert_eq!(found.bytes.as_ptr(), raw.as_ptr());
        assert_eq!(found.bytes, raw.as_bytes());
        assert_eq!(found.urls, HashSet::from([PIC.to_owned()]));
        let no_image = document("<p>新路线。</p>").to_string();
        assert!(
            reader
                .validate_local_body(GUIDE, no_image.as_bytes(), &r)
                .unwrap()
                .urls
                .is_empty()
        );
        let mut at_limit = no_image.as_bytes().to_vec();
        at_limit.resize(MAX_CACHE_BYTES as usize, b' ');
        assert_eq!(
            reader
                .validate_local_body(GUIDE, &at_limit, &r)
                .unwrap()
                .bytes
                .len(),
            MAX_CACHE_BYTES as usize
        );
        at_limit.push(b' ');
        assert!(reader.validate_local_body(GUIDE, &at_limit, &r).is_err());
    }

    #[test]
    fn local_input_rejects_unknown_or_ambiguous_fields_and_wrong_identity() {
        let dir = TestDirectory::new("guides");
        let reader = reader(&dir);
        let r = receipt();
        let doc = document("<p>旧路线。</p>");
        let raw = doc.to_string();
        let invalid = |text: &str| {
            assert!(
                reader
                    .validate_local_body(GUIDE, text.as_bytes(), &r)
                    .is_err(),
                "{text}"
            )
        };
        for (field, value) in [
            ("guideId", json!("heybox-abcdef012345")),
            ("sourceUrl", json!("https://example.test/")),
            ("schemaVersion", json!(1)),
            ("offline", json!(false)),
            ("publicationId", json!("self-reported")),
            ("appIds", json!(["123"])),
            ("sections", json!([["1", "title", "<p>text</p>"]])),
            ("sections", json!([])),
            ("title", json!(false)),
            ("fetchedAt", json!(u64::MAX)),
        ] {
            let mut changed = doc.clone();
            changed[field] = value;
            invalid(&changed.to_string());
        }
        for bad in [
            raw.replacen("\"guideId\":", r#""guide\u0049d":"other","guideId":"#, 1),
            raw.replacen("\"html\":", r#""html":"<p>other</p>","html":"#, 1),
            raw.replacen("\"html\":", r#""src":"extra","html":"#, 1),
            format!("{raw} null"),
            raw.replacen(r#""offline":true,"#, "", 1),
        ] {
            invalid(&bad);
        }
        let mut too_many = doc.clone();
        too_many["sections"] = json!(vec![doc["sections"][0].clone(); MAX_SECTIONS + 1]);
        invalid(&too_many.to_string());
        for (key, value) in [
            ("state", json!("pending")),
            ("version", json!(1)),
            ("guideId", json!("77")),
        ] {
            let mut wrong = r.clone();
            wrong[key] = value;
            assert!(
                reader
                    .validate_local_body(GUIDE, raw.as_bytes(), &wrong)
                    .is_err()
            );
        }
    }

    #[test]
    fn local_input_rejects_unapproved_html_and_silently_dropped_images() {
        let dir = TestDirectory::new("guides");
        let reader = reader(&dir);
        let r = receipt();
        let other = "https://imgheybox.max-c.com/elsewhere.png";
        let hidden = format!(r#"<img colspan="2" loading="lazy" src="{other}">"#);
        // A normal downloaded guide drops this image on display. Keeping the
        // player's raw bytes at publication must not make its src available.
        assert_eq!(sanitize_import_fragment(&hidden).unwrap().0, hidden);
        assert!(localize_guide_images(&hidden).is_empty());
        for html in [
            hidden,
            format!(r#"<img loading="lazy" src="{other}">"#),
            r#"<img loading="lazy" src="https://example.test/pic.png">"#.into(),
            "<script>unused</script>".into(),
            "<iframe></iframe>".into(),
            r#"<p style="color:red">text</p>"#.into(),
            r#"<img src="https://imgheybox.max-c.com/folder/map.png" srcset="unapproved">"#.into(),
        ] {
            assert!(
                reader
                    .validate_local_body(GUIDE, document(&html).to_string().as_bytes(), &r)
                    .is_err(),
                "{html}"
            );
        }
    }
}

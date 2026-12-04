//! Private, edition-scoped claims from an explicit offline link. A scroll save
//! cannot create one. Callers serialize changes with the settings directory lock.
use super::*;

pub(super) struct Readers {
    publication_id: String,
    nonce: String,
    pub(super) apps: Vec<String>,
}

impl Readers {
    pub(super) fn load(marker: &Path, record: &Value) -> io::Result<Self> {
        let id = record["publicationId"].as_str().expect("validated record");
        match read_bounded_regular_file(&marker.with_extension("readers"), MAX_RECORD, None) {
            Ok((Some(bytes), _)) => {
                let (publication_id, nonce, apps): (String, String, Vec<String>) =
                    serde_json::from_slice(&bytes)?;
                let links = Self {
                    publication_id,
                    nonce,
                    apps,
                };
                if !lower_hex(&links.publication_id, 32)
                    || !lower_hex(&links.nonce, 32)
                    || !links.apps.iter().all(|a| crate::positions::valid_id(a))
                    || !links.apps.windows(2).all(|pair| pair[0] < pair[1])
                {
                    return Err(io::Error::other("invalid local guide reader claims"));
                }
                if links.publication_id == id {
                    return Ok(links);
                }
            }
            Err(ReadError::Missing) => (),
            _ => return Err(io::Error::other("cannot read local guide reader claims")),
        }
        Ok(Self {
            publication_id: id.to_owned(),
            nonce: String::new(),
            apps: Vec::new(),
        })
    }

    pub(super) fn fingerprint(&self, receipt: [u8; 32]) -> [u8; 32] {
        Sha256::new()
            .chain_update(receipt)
            .chain_update(&self.nonce)
            .finalize()
            .into()
    }

    pub(super) fn add(&mut self, marker: &Path, app: &str) -> io::Result<()> {
        if let Err(at) = self.apps.binary_search_by(|id| id.as_str().cmp(app)) {
            self.apps.insert(at, app.to_owned());
            self.save(marker)?;
        }
        Ok(())
    }

    pub(super) fn save(&mut self, marker: &Path) -> io::Result<()> {
        // Retain the nonce even for an empty set so an older stage cannot
        // become current again after unlink -> link or link -> unlink.
        self.nonce = random_id()?;
        replace(
            &marker.with_extension("readers"),
            &json!([self.publication_id, self.nonce, self.apps]),
        )
    }
}

impl Scope {
    pub(crate) fn link_reader(&self, guide: &str, app: &str, record: &Value) -> io::Result<()> {
        if record["appIds"]
            .as_array()
            .is_some_and(|apps| apps.iter().any(|id| id == app))
        {
            return Ok(());
        }
        let path = self.directory.join(format!("{guide}.json"));
        Readers::load(&path, record)?.add(&path, app)
    }
}

impl Publication {
    /// First enrollment collects the existing games. After enrollment, scroll
    /// records alone cannot authorize any additional game.
    pub(crate) fn publishable_apps(
        &self,
        guide: &str,
        app: &str,
        apps: &mut Vec<String>,
    ) -> io::Result<()> {
        let record = self.record(guide)?;
        if self.has_floor()? && record.as_ref().is_none_or(|r| r["version"] != 2) {
            // Explicit downgrade recovery has no trustworthy current membership.
            apps.retain(|item| item == app);
        } else if let Some(record) = record {
            let mut allowed: HashSet<String> = Readers::load(&self.marker, &record)?
                .apps
                .into_iter()
                .collect();
            if let Some(signed) = record["appIds"].as_array() {
                allowed.extend(
                    signed
                        .iter()
                        .map(|id| id.as_str().expect("validated app").to_owned()),
                );
            }
            apps.retain(|item| allowed.contains(item));
        }
        if !apps.iter().any(|item| item == app) {
            return Err(io::Error::other("请先明确关联当前版本，再重新下载"));
        }
        Ok(())
    }

    pub(crate) fn forget(
        &self,
        app: &str,
        id: &str,
        row_exists: bool,
        still_linked: impl Fn(&str) -> bool,
    ) -> io::Result<()> {
        let path = &self.marker;
        let Some((mut record, _)) = read_record(path, id)? else {
            if row_exists {
                self.revoke_unpublished()?;
            }
            return Ok(());
        };
        let version = record["version"].as_u64().unwrap();
        let mut readers = Readers::load(path, &record)?;
        let had_reader = readers
            .apps
            .binary_search_by(|owner| owner.as_str().cmp(app))
            .is_ok();
        readers
            .apps
            .retain(|owner| owner != app && still_linked(owner));
        if record["state"] == "pending" {
            if readers.apps.is_empty() {
                if row_exists || had_reader {
                    pending(path, id, version)?;
                }
            } else if had_reader {
                // Other games confirmed this ticket; revoke only this game's claim.
                readers.save(path)?;
            }
            return Ok(());
        }
        let apps = record["appIds"].as_array_mut().expect("validated ready");
        let before = apps.len();
        apps.retain(|owner| owner.as_str() != Some(app));
        if apps.is_empty() && readers.apps.is_empty() {
            pending(path, id, version)?;
            if version == 2 {
                crate::edition_files::reclaim(
                    &self._scope.directory.with_file_name("guides"),
                    id,
                    None,
                )?;
            }
        } else {
            if had_reader {
                readers.save(path)?;
            }
            if apps.len() != before {
                replace(path, &record)?;
            }
        }
        Ok(())
    }
}

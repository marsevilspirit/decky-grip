use super::common::TestDirectory;
use super::send_and_read_response;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::BufReader;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
#[path = "source_gc.rs"]
mod source_gc;

const ID: &str = "heybox-123456789012";
const URL: &str = "https://imgheybox.max-c.com/web/bbs/a.png";

struct Sidecar {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    child: Child,
}

impl Sidecar {
    fn start(root: &Path, opt_in: bool) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_grip-sidecar"))
            .arg(root.join("positions.json"))
            .env("GRIP_GUIDE_SOURCES_V1", if opt_in { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }
    fn call(&mut self, method: &str, params: Value) -> Value {
        send_and_read_response(
            &mut self.input,
            &mut self.output,
            &json!({"id":1,"method":method,"params":params}),
        )
    }
    fn try_stage(&mut self, title: &str, image: bool, refresh: bool) -> Value {
        let html = if image {
            format!("<p>Route</p><img src='{URL}'>")
        } else {
            "<p>Route</p>".into()
        };
        let guide = json!({"guideId":ID,"title":title,"author":"Author","sourceUrl":"https://www.xiaoheihe.cn/app/bbs/link/123456789012","sections":[{"id":"1","title":"Route","html":html}],"imageUrls":if image { vec![URL] } else { vec![] }});
        let mut params = json!({"guide":guide});
        if refresh {
            params["force_refresh"] = json!(true);
        }
        self.call("guides.prepare_import", params)
    }
    fn stage(&mut self, title: &str, image: bool) -> Value {
        let staged = self.try_stage(title, image, false);
        assert_eq!(staged["ok"], true, "{staged}");
        staged["result"]["token"].clone()
    }
    fn commit(&mut self, token: Value, app: &str) -> Value {
        self.call(
            "guides.commit_import",
            json!({"guide_id":ID,"token":token,"app_id":app}),
        )
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn marker(root: &Path) -> PathBuf {
    root.join("guide-sources-v1").join(format!("{ID}.json"))
}
fn document(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[test]
fn signed_import_waits_for_association_and_hashes_the_installed_body_and_pinned_image() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let receipt = marker(root);
    let body = root.join("guides").join(format!("{ID}.json"));
    let mut old = Sidecar::start(root, false);
    let previous = old.stage("Old", false);
    assert_eq!(old.commit(previous, "7")["ok"], true);
    assert!(!receipt.exists());

    assert_eq!(save(&mut old, "9", 321.5)["ok"], true);
    let position_file = root.join("reader_positions.json");
    let saved_positions = fs::read(&position_file).unwrap();
    let mut writer = Sidecar::start(root, true);
    let token = writer.stage("New", true);
    assert!(
        !receipt.exists(),
        "staging an update must leave the existing guide readable"
    );
    let filename = format!("offline-{}.png", sha(URL.as_bytes()));
    let image = include!("../fixtures/static_png.rs");
    let images = root.join("images");
    fs::create_dir_all(&images).unwrap();
    fs::write(images.join(&filename), image).unwrap();
    // The ordinary public download RPC accepts an already downloaded image without any network.
    assert_eq!(
        writer.call("images.download", json!({"url":URL}))["ok"],
        true
    );

    let association = OpenOptions::new()
        .read(true)
        .open(root.join("reader_positions.json.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(association.as_raw_fd(), libc::LOCK_EX) },
        0
    );
    let job = std::thread::spawn(move || writer.commit(token, "9"));
    let deadline = Instant::now() + Duration::from_secs(5);
    let prepared = root.join("guide-editions-v2").join(ID);
    while !fs::read_dir(&prepared).is_ok_and(|mut entries| {
        entries.any(|p| p.is_ok_and(|e| e.path().join("body.json").is_file()))
    }) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for private edition body"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!receipt.exists());
    assert_eq!(document(&body)["title"], "Old");
    assert_eq!(fs::read(&position_file).unwrap(), saved_positions);
    drop(association);
    assert_eq!(job.join().unwrap()["ok"], true);
    let published = document(&receipt);
    assert_eq!(published["guideId"], ID);
    assert_eq!(published["appId"], "9");
    assert_eq!(published["state"], "ready");
    assert_eq!(published["version"], 2);
    let edition = prepared.join(published["publicationId"].as_str().unwrap());
    let actual_body = edition.join("body.json");
    assert_eq!(document(&actual_body)["title"], "New");
    assert_eq!(
        published["bodySha256"],
        sha(&fs::read(actual_body).unwrap())
    );
    assert_eq!(
        fs::read(edition.join("images").join(&filename)).unwrap(),
        image
    );
    assert_eq!(published["images"], json!({(&filename):sha(&image)}));
    assert_eq!(published["appIds"], json!(["7", "9"]));
    assert_eq!(fs::read(&position_file).unwrap(), saved_positions);

    assert_eq!(old.call("images.clear", json!({}))["ok"], true);
    assert!(!images.join(filename).exists());
    assert_eq!(document(&receipt)["state"], "pending");
    assert_eq!(old.try_stage("ordinary", false, false)["ok"], false);
    assert_eq!(document(&receipt)["state"], "pending");
}

#[test]
fn stale_import_cannot_overwrite_a_new_commit_or_revive_after_removal_or_clear() {
    for operation in ["commit", "guides.remove_offline", "guides.clear"] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut a = Sidecar::start(root, true);
        let mut b = Sidecar::start(root, true);
        let stale = a.stage("Stale", false);
        assert!(!marker(root).exists());
        let body = root.join("guides").join(format!("{ID}.json"));
        match operation {
            "commit" => {
                let newer = b.stage("Winner", false);
                assert_eq!(b.commit(newer, "12")["ok"], true);
            }
            "guides.clear" => assert_eq!(b.call(operation, json!({}))["ok"], true),
            _ => assert_eq!(b.call(operation, json!({"guide_id":ID}))["ok"], true),
        }
        let expected = fs::read(marker(root)).ok();
        let expected_body = fs::read(&body).ok();
        let rejected = a.commit(stale, "11");
        assert_eq!(rejected["ok"], false, "{operation}: {rejected}");
        assert_eq!(fs::read(marker(root)).ok(), expected);
        assert_eq!(fs::read(body).ok(), expected_body);
        let retry = a.stage("New attempt", false);
        let app = if operation == "commit" { "12" } else { "11" };
        assert_eq!(a.commit(retry, app)["ok"], true);
        assert_eq!(document(&marker(root))["appId"], app);
    }
}

#[test]
fn failed_candidate_image_check_preserves_an_existing_ready_and_its_body() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut sidecar = Sidecar::start(root, true);
    let good = sidecar.stage("Good", false);
    assert_eq!(sidecar.commit(good, "17")["ok"], true);
    let old = document(&marker(root));
    let body = root.join("guides").join(format!("{ID}.json"));
    let old_bytes = fs::read(&body).unwrap();
    let missing = sidecar.stage("Missing image", true);
    assert_eq!(sidecar.commit(missing.clone(), "17")["ok"], false);
    assert_eq!(document(&marker(root)), old);
    assert_eq!(fs::read(body).unwrap(), old_bytes);
    assert_eq!(sidecar.commit(missing, "17")["ok"], false);
    assert_eq!(document(&marker(root)), old);
    let retry = sidecar.stage("Recovered", false);
    assert_eq!(sidecar.commit(retry, "17")["ok"], true);
    assert_eq!(document(&marker(root))["state"], "ready");
}

#[test]
fn updating_for_an_unlinked_game_preserves_the_previous_ready_and_offline_body() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut writer = Sidecar::start(root, true);
    let first = writer.stage("Existing", false);
    assert_eq!(writer.commit(first, "17")["ok"], true);
    let ready = document(&marker(root));
    let path = root.join("reader_positions.json");
    let positions = document(&path);
    let next = writer.stage("Installed", false);
    assert_eq!(writer.commit(next, "18")["ok"], false);
    assert_eq!(
        document(&root.join("guides").join(format!("{ID}.json")))["title"],
        "Existing"
    );
    assert_eq!(document(&marker(root)), ready);
    assert_eq!(document(&path), positions);
}

fn save(sidecar: &mut Sidecar, app: &str, scroll: f64) -> Value {
    sidecar.call("reader_positions.save", json!({"guide_key":format!("{app}:{ID}"), "scroll_top":scroll, "section_id":"1","anchor_text":null,"anchor_offset":0}))
}
fn forget(sidecar: &mut Sidecar, app: &str) -> Value {
    sidecar.call(
        "reader_positions.forget",
        json!({"guide_key":format!("{app}:{ID}")}),
    )
}

#[test]
fn shared_publication_collects_existing_games_and_forgetting_one_preserves_the_other() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut writer = Sidecar::start(root, true);
    let mut other = Sidecar::start(root, true);
    assert_eq!(save(&mut writer, "2", 74.0)["ok"], true);
    let b = save(&mut writer, "10", 12.5)["result"].clone();
    let token = writer.stage("First", false);
    assert_eq!(writer.commit(token, "2")["ok"], true);
    let first = document(&marker(root));
    assert_eq!(first["appIds"], json!(["10", "2"]));
    let token = writer.stage("Second", false);
    assert_eq!(writer.commit(token, "2")["ok"], true);
    let second = document(&marker(root));
    assert_eq!(second["appIds"], first["appIds"]);
    assert_ne!(second["publicationId"], first["publicationId"]);
    let staged = writer.try_stage("Withdrawn", false, true);
    assert_eq!(staged["ok"], true, "{staged}");
    let stale = staged["result"]["token"].clone();
    assert_eq!(forget(&mut other, "2")["result"], json!({"removed":true}));
    let remaining = document(&marker(root));
    let mut expected = second.clone();
    expected["appIds"] = json!(["10"]);
    assert_eq!(remaining, expected);
    assert_eq!(forget(&mut other, "2")["result"], json!({"removed":false}));
    assert_eq!(document(&marker(root)), remaining);
    assert_eq!(
        other.call(
            "reader_positions.get",
            json!({"guide_key":format!("10:{ID}")})
        )["result"],
        b
    );
    assert_eq!(save(&mut other, "2", 0.)["ok"], true);
    assert_eq!(writer.commit(stale, "2")["ok"], false);
    assert_eq!(document(&marker(root)), remaining);
    assert_eq!(forget(&mut other, "10")["result"], json!({"removed":true}));
    let last = document(&marker(root));
    assert_eq!(last["state"], "pending");
    assert_ne!(last["publicationId"], second["publicationId"]);
}

#[test]
fn rpc_commits_reject_mismatched_stage_origins_before_any_publication_or_association() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut plain = Sidecar::start(root, false);
    let token = plain.stage("Old", false);
    assert_eq!(plain.commit(token, "7")["ok"], true);
    let mut enrolled = Sidecar::start(root, true);
    let cached = enrolled.call(
        "guides.prepare",
        json!({"guide_id":ID,"force_refresh":false}),
    );
    assert_eq!(cached["ok"], true);
    assert_eq!(save(&mut plain, "9", 17.5)["ok"], true);
    let positions = root.join("reader_positions.json");
    let before = fs::read(&positions).unwrap();
    let body = root.join("guides").join(format!("{ID}.json"));
    let previous_body = fs::read(&body).unwrap();
    assert_eq!(
        enrolled.commit(cached["result"]["token"].clone(), "9")["ok"],
        false
    );
    assert!(!marker(root).exists());
    let staged = enrolled.stage("Fresh", false);
    assert!(!marker(root).exists());
    assert_eq!(
        enrolled.call("guides.commit", json!({"guide_id":ID,"token":staged}))["ok"],
        false
    );
    assert!(!marker(root).exists());
    assert_eq!(fs::read(&body).unwrap(), previous_body);
    assert_eq!(fs::read(&positions).unwrap(), before);
    assert_eq!(enrolled.commit(staged, "9")["ok"], true);
}

#[test]
fn abandoned_first_enrollment_leaves_legacy_offline_inputs_visible() {
    for action in ["discard", "missing-image", "exit"] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut original = Sidecar::start(root, false);
        let first = original.stage("Playable original", false);
        assert_eq!(original.commit(first, "7")["ok"], true);
        let body = root.join("guides").join(format!("{ID}.json"));
        let old = fs::read(&body).unwrap();
        let mut writer = Sidecar::start(root, true);
        let token = writer.stage("Unfinished", true);
        assert!(
            !marker(root).exists(),
            "{action}: staging took the old version offline"
        );
        match action {
            "discard" => assert_eq!(
                writer.call("guides.discard", json!({"guide_id":ID,"token":token}))["result"],
                true
            ),
            "missing-image" => assert_eq!(writer.commit(token, "7")["ok"], false),
            _ => {}
        }
        drop(writer);
        let mut restarted = Sidecar::start(root, true);
        assert!(!marker(root).exists());
        assert_eq!(fs::read(body).unwrap(), old);
        assert_eq!(
            restarted.call("guides.get_cached", json!({"guide_id":ID}))["result"]["title"],
            "Playable original"
        );
    }
}

#[test]
fn disabled_and_generic_writers_cannot_replace_an_enrolled_source() {
    for version in [1, 2] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut writer = Sidecar::start(root, true);
        let first = writer.stage("Registered", false);
        assert_eq!(writer.commit(first, "7")["ok"], true);
        if version == 2 {
            let staged = writer.try_stage("Registered", false, true);
            assert_eq!(staged["ok"], true, "{staged}");
            assert_eq!(
                writer.commit(staged["result"]["token"].clone(), "7")["ok"],
                true
            );
        }
        let before = fs::read(marker(root)).unwrap();
        assert_eq!(document(&marker(root))["version"], version);
        let mut disabled = Sidecar::start(root, false);
        for force in [false, true] {
            assert_eq!(disabled.try_stage("Disabled", false, force)["ok"], false);
        }
        for client in [&mut writer, &mut disabled] {
            let result = client.call(
                "guides.prepare",
                json!({"guide_id":ID,"force_refresh":false}),
            );
            assert_eq!(result["ok"], false, "{result}");
            assert_eq!(
                client.call("guides.get_cached", json!({"guide_id":ID}))["result"]["title"],
                "Registered"
            );
        }
        assert_eq!(fs::read(marker(root)).unwrap(), before);
    }
}

#[test]
fn numeric_steam_offline_commit_and_cache_lookup_remain_on_their_existing_protocol() {
    let temp = TestDirectory::new();
    let guides = temp.0.join("guides");
    fs::create_dir(&guides).unwrap();
    let doc = json!({"schemaVersion":2,"guideId":"77","offline":true,"title":"Steam cached",
        "author":"A","fetchedAt":1,"sourceUrl":"https://steamcommunity.com/sharedfiles/filedetails/?id=77&l=schinese",
        "sections":[{"id":"1","title":"Chapter","html":"<p>Steam route</p>"}]});
    fs::write(guides.join("77.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
    let mut sidecar = Sidecar::start(&temp.0, true);
    let token = sidecar.call(
        "guides.prepare",
        json!({"guide_id":"77","force_refresh":false}),
    );
    assert_eq!(token["ok"], true, "{token}");
    let update = sidecar.call(
        "guides.commit",
        json!({"guide_id":"77","token":token["result"]["token"]}),
    );
    assert_eq!(update["ok"], true, "{update}");
    let got = sidecar.call("guides.get_cached", json!({"guide_id":"77"}));
    assert_eq!(got["result"]["title"], "Steam cached");
    assert!(got["result"].get("publicationId").is_none());
    assert!(!temp.0.join("guide-sources-v1/77.json").exists());
    assert!(!temp.0.join("guide-editions-v2/77").exists());
}

#[path = "link_offline.rs"]
mod link_offline;

#[path = "v1_relink.rs"]
mod v1_relink;

#[path = "linked_membership.rs"]
mod linked_membership;

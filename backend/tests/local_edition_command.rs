mod common;

use common::TestDirectory;
use grip_sidecar::guides::GuideReader;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};

const GUIDE: &str = "heybox-0123456789ab";
const BASE: &str = "0123456789abcdef0123456789abcdef";
const URL: &str = "https://imgheybox.max-c.com/synthetic.png";
const PNG: &[u8] = &include!("fixtures/static_png.rs");

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn image_name() -> String {
    format!("offline-{}.png", sha(URL.as_bytes()))
}

fn body(route: &str) -> Vec<u8> {
    let document = json!({
        "author":"local fixture", "fetchedAt":1700000000000_i64, "guideId":GUIDE,
        "offline":true, "schemaVersion":2, "title":"Bridge",
        "sourceUrl":"https://www.xiaoheihe.cn/app/bbs/link/0123456789ab",
        "sections":[{"id":"1","title":"Gate","html":format!("<p>{route}</p><img loading=\"lazy\" src=\"{URL}\">")}]
    });
    format!("{document}\n").into_bytes()
}

struct Fixture {
    directory: TestDirectory,
    position_bytes: Vec<u8>,
    receipt_bytes: Vec<u8>,
}

impl Fixture {
    fn published() -> Self {
        // A pre-existing v2 installation with two different saved reader positions.
        let directory = TestDirectory::new();
        let root = &directory.0;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        let scope = root.join("guide-sources-v1");
        let edition = root.join("guide-editions-v2").join(GUIDE).join(BASE);
        fs::create_dir_all(edition.join("images")).unwrap();
        fs::create_dir(&scope).unwrap();
        fs::create_dir(root.join("guides")).unwrap();
        let bytes = body("East");
        let receipt = json!({"version":2,"state":"ready","guideId":GUIDE,"publicationId":BASE,
            "appId":"123","appIds":["123","456"],"bodySha256":sha(&bytes),"images":{(image_name()):sha(PNG)}});
        let receipt_bytes = serde_json::to_vec(&receipt).unwrap();
        fs::write(scope.join(format!("{GUIDE}.json")), &receipt_bytes).unwrap();
        fs::write(scope.join(format!("{GUIDE}.v2")), []).unwrap();
        fs::write(edition.join("body.json"), &bytes).unwrap();
        fs::write(edition.join("images").join(image_name()), PNG).unwrap();
        let progress = |n: i32| {
            json!({
                "section_id":"1", "anchor_text":format!("Mark {n}"), "updated_at_ms":1000+n,
                "scroll_top":20*n, "anchor_offset":n
            })
        };
        let positions = json!({"schema_version":1,"positions":{
            (format!("123:{GUIDE}")):progress(1), (format!("456:{GUIDE}")):progress(2)
        }});
        let position_bytes = serde_json::to_vec(&positions).unwrap();
        fs::write(root.join("reader_positions.json"), &position_bytes).unwrap();
        let f = Self {
            directory,
            position_bytes,
            receipt_bytes,
        };
        f.assert_original();
        f
    }

    fn receipt(&self) -> Vec<u8> {
        fs::read(
            self.directory
                .0
                .join("guide-sources-v1")
                .join(format!("{GUIDE}.json")),
        )
        .unwrap()
    }

    fn edition(&self, generation: &str) -> PathBuf {
        self.directory
            .0
            .join("guide-editions-v2")
            .join(GUIDE)
            .join(generation)
    }

    fn assert_edition(&self, generation: &str, expected: &[u8]) {
        let receipt: Value = serde_json::from_slice(&self.receipt()).unwrap();
        assert_eq!(receipt["publicationId"], generation);
        assert_eq!(receipt["state"], "ready");
        assert_eq!(receipt["appIds"], json!(["123", "456"]));
        assert_eq!(receipt["bodySha256"], sha(expected));
        assert_eq!(receipt["images"], json!({(image_name()):sha(PNG)}));
        let edition = self.edition(generation);
        assert_eq!(fs::read(edition.join("body.json")).unwrap(), expected);
        assert_eq!(
            fs::read(edition.join("images").join(image_name())).unwrap(),
            PNG
        );
        assert_eq!(
            fs::read(self.directory.0.join("reader_positions.json")).unwrap(),
            self.position_bytes
        );
        // A newly created offline reader must resolve the same document after process exit.
        let reader = GuideReader::new(self.directory.0.join("guides"));
        let guide = reader.get_cached(GUIDE).unwrap().unwrap();
        assert_eq!(guide["publicationId"], generation);
        let mut expected: Value = serde_json::from_slice(expected).unwrap();
        let html = expected["sections"][0]["html"].as_str().unwrap();
        expected["sections"][0]["html"] =
            grip_sidecar::guide_html::localize_guide_images(html).into();
        assert_eq!(guide["sections"], expected["sections"]);
    }

    fn assert_original(&self) {
        assert_eq!(self.receipt(), self.receipt_bytes);
        self.assert_edition(BASE, &body("East"));
    }

    fn sidecar(&self) -> Command {
        let root = &self.directory.0;
        let mut command = Command::new(env!("CARGO_BIN_EXE_grip-sidecar"));
        command.env_clear().current_dir(root);
        for (key, name) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_RUNTIME_DIR", "run"),
            ("XDG_CONFIG_DIRS", "system-config"),
            ("XDG_DATA_DIRS", "system-data"),
            ("TMPDIR", "tmp"),
        ] {
            let private = root.join(name);
            fs::create_dir_all(&private).unwrap();
            fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
            command.env(key, private);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn command(&self, app: &str, base: &str) -> Command {
        let mut command = self.sidecar();
        command
            .arg("guide-import-local")
            .arg(self.directory.0.join("positions.json"))
            .args([
                "--app-id",
                app,
                "--guide-id",
                GUIDE,
                "--expected-publication",
                base,
            ]);
        command
    }

    fn enabled_command(&self, app: &str, base: &str) -> Command {
        let mut command = self.command(app, base);
        command.env("GRIP_GUIDE_SOURCES_V1", "1");
        command
    }

    fn send(&self, app: &str, base: &str, bytes: &[u8]) -> Child {
        let mut child = self.enabled_command(app, base).spawn().unwrap();
        if let Err(e) = child.stdin.take().unwrap().write_all(bytes) {
            assert_eq!(e.kind(), ErrorKind::BrokenPipe);
        }
        child
    }

    fn import(&self, app: &str, base: &str, bytes: &[u8]) -> Output {
        self.send(app, base, bytes).wait_with_output().unwrap()
    }
}

fn result(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn disabled_publication_keeps_an_already_enrolled_edition_and_both_positions() {
    let f = Fixture::published();
    for setting in [None, Some("0")] {
        let mut command = f.command("123", BASE);
        if let Some(value) = setting {
            command.env("GRIP_GUIDE_SOURCES_V1", value);
        }
        let mut child = command.spawn().unwrap();
        if let Err(e) = child.stdin.take().unwrap().write_all(&body("West")) {
            assert_eq!(e.kind(), ErrorKind::BrokenPipe);
        }
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("未启用"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        f.assert_original();
    }
}

#[test]
fn byte_identical_import_and_rejected_inputs_preserve_the_offline_edition() {
    let f = Fixture::published();
    let same = result(&f.import("456", BASE, &body("East")));
    assert_eq!(same["changed"], false);
    assert_eq!(same["publicationId"], BASE);
    f.assert_original();
    let other_image = String::from_utf8(body("West"))
        .unwrap()
        .replace(URL, "https://imgheybox.max-c.com/new.png");
    let mut other_id: Value = serde_json::from_slice(&body("West")).unwrap();
    other_id["guideId"] = json!("heybox-76543210fedc");
    let mut other_source: Value = serde_json::from_slice(&body("West")).unwrap();
    other_source["sourceUrl"] = json!("https://www.xiaoheihe.cn/app/bbs/link/76543210fedc");
    for (app, base, bytes) in [
        ("999", BASE, body("West")),
        ("123", "f0000000000000000000000000000001", body("West")),
        ("456", BASE, other_image.into_bytes()),
        ("123", BASE, serde_json::to_vec(&other_id).unwrap()),
        ("456", BASE, serde_json::to_vec(&other_source).unwrap()),
        ("123", BASE, b"{".to_vec()),
    ] {
        assert!(!f.import(app, base, &bytes).status.success());
        f.assert_original();
    }
}

#[test]
fn stdin_accepts_twenty_mib_and_rejects_one_byte_more() {
    let f = Fixture::published();
    let mut bytes = body("West");
    bytes.resize(20 * 1024 * 1024 + 1, b' ');
    let refused = f.import("123", BASE, &bytes);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("20 MiB"));
    f.assert_original();
    bytes.pop();
    let accepted = result(&f.import("123", BASE, &bytes));
    assert_eq!(accepted["changed"], true);
    f.assert_edition(accepted["publicationId"].as_str().unwrap(), &bytes);
}

#[test]
fn reimport_requires_both_live_progress_and_a_managed_v2_edition() {
    let f = Fixture::published();
    let root = &f.directory.0;
    let positions = root.join("reader_positions.json");
    let mut without_app: Value = serde_json::from_slice(&f.position_bytes).unwrap();
    without_app["positions"]
        .as_object_mut()
        .unwrap()
        .remove(&format!("123:{GUIDE}"));
    let unlinked = serde_json::to_vec(&without_app).unwrap();
    fs::write(&positions, &unlinked).unwrap();
    assert!(!f.import("123", BASE, &body("West")).status.success());
    assert_eq!(fs::read(&positions).unwrap(), unlinked);
    assert_eq!(f.receipt(), f.receipt_bytes);

    fs::write(&positions, &f.position_bytes).unwrap();
    let scope = root.join("guide-sources-v1");
    let floor = scope.join(format!("{GUIDE}.v2"));
    let marker = scope.join(format!("{GUIDE}.json"));
    fs::remove_file(&floor).unwrap();
    assert!(!f.import("456", BASE, &body("West")).status.success());
    assert_eq!(f.receipt(), f.receipt_bytes);
    assert!(!floor.exists());
    fs::write(
        root.join("guides").join(format!("{GUIDE}.json")),
        body("East"),
    )
    .unwrap();
    let mut legacy: Value = serde_json::from_slice(&f.receipt_bytes).unwrap();
    legacy["version"] = json!(1);
    let legacy = serde_json::to_vec(&legacy).unwrap();
    fs::write(&marker, &legacy).unwrap();
    assert!(!f.import("456", BASE, &body("West")).status.success());
    assert_eq!(f.receipt(), legacy);
    assert!(!floor.exists());

    fs::remove_file(&marker).unwrap();
    assert!(!f.import("456", BASE, &body("West")).status.success());
    assert!(!marker.exists() && !floor.exists());
    assert_eq!(fs::read(positions).unwrap(), f.position_bytes);
    assert_eq!(
        fs::read(root.join("guides").join(format!("{GUIDE}.json"))).unwrap(),
        body("East")
    );
}

#[test]
fn current_images_must_exist_in_the_edition_even_when_a_shared_copy_exists() {
    let f = Fixture::published();
    let image = f.edition(BASE).join("images").join(image_name());
    let shared = f.directory.0.join("images");
    fs::create_dir_all(&shared).unwrap();
    fs::write(shared.join(image_name()), PNG).unwrap();
    fs::remove_file(&image).unwrap();
    assert!(!f.import("123", BASE, &body("West")).status.success());
    assert_eq!(f.receipt(), f.receipt_bytes);
    assert!(!image.exists());
    fs::write(&image, b"wrong image bytes").unwrap();
    assert!(!f.import("456", BASE, &body("West")).status.success());
    assert_eq!(f.receipt(), f.receipt_bytes);
    assert_eq!(fs::read(&image).unwrap(), b"wrong image bytes");
    fs::write(&image, PNG).unwrap();
    f.assert_original();
}

#[test]
fn failed_local_file_install_keeps_the_previous_publication_available_to_a_later_retry() {
    let f = Fixture::published();
    let bytes = body(&"West ".repeat(6000));
    let mut command = f.enabled_command("123", BASE);
    // Restrict just this child. The pipe can carry the complete input, but a new
    // edition file cannot hold it. SIG_IGN turns the file-size limit into EFBIG.
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 4096,
                rlim_max: 4096,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
                || libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    if let Err(e) = child.stdin.take().unwrap().write_all(&bytes) {
        assert_eq!(e.kind(), ErrorKind::BrokenPipe);
    }
    assert!(!child.wait().unwrap().success());
    f.assert_original();

    let updated = result(&f.import("456", BASE, &bytes));
    assert_eq!(updated["changed"], true);
    f.assert_edition(updated["publicationId"].as_str().unwrap(), &bytes);
}

#[cfg(target_os = "linux")]
#[path = "local_edition_command/process_races.rs"]
mod process_races;

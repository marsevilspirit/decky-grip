use super::*;
use std::io::Write;

const BOOKMARK_ONLY: &str = "9";

fn current_body(root: &Path, receipt: &Value) -> Vec<u8> {
    let edition = root
        .join("guide-editions-v2")
        .join(ID)
        .join(receipt["publicationId"].as_str().unwrap());
    fs::read(edition.join("body.json")).unwrap()
}

fn import(root: &Path, app: &str, receipt: &Value, body: &[u8]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_grip-sidecar"))
        .arg("guide-import-local")
        .arg(root.join("positions.json"))
        .args([
            "--app-id",
            app,
            "--guide-id",
            ID,
            "--expected-publication",
            receipt["publicationId"].as_str().unwrap(),
        ])
        .env("GRIP_GUIDE_SOURCES_V1", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(body).unwrap();
    child.wait_with_output().unwrap()
}

fn edit(root: &Path, current: &Value, title: &str) -> Value {
    let mut body: Value = serde_json::from_slice(&current_body(root, current)).unwrap();
    body["title"] = json!(title);
    let output = import(root, OWNER, current, &serde_json::to_vec(&body).unwrap());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let next = document(&marker(root));
    assert_ne!(next["publicationId"], current["publicationId"]);
    assert_eq!(
        result,
        json!({"changed":true,"publicationId":next["publicationId"]})
    );
    next
}

#[test]
fn local_edits_publish_explicitly_linked_games_and_preserve_their_offline_edition() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut owner = Sidecar::start(root, true);
    let first = publish(&mut owner, root, 2);
    let mut linked = Sidecar::start(root, true);
    associate(&mut linked);
    let bookmark = save(&mut linked, LINKED, 19.25)["result"].clone();
    assert_eq!(save(&mut linked, BOOKMARK_ONLY, 31.5)["ok"], true);

    // A reader link cannot authorize the command that would sign its own game.
    assert!(
        !import(root, LINKED, &first, &current_body(root, &first))
            .status
            .success()
    );
    assert_eq!(document(&marker(root)), first);
    let second = edit(root, &first, "West gate");
    let third = edit(root, &second, "West stairs");
    assert!(
        !import(root, LINKED, &first, &current_body(root, &third))
            .status
            .success()
    );
    assert_eq!(document(&marker(root)), third);
    assert_eq!(forget(&mut owner, OWNER)["result"], json!({"removed":true}));
    drop(owner);
    drop(linked);

    let mut cold = Sidecar::start(root, true);
    assert_eq!(position(&mut cold, LINKED), bookmark);
    let list = cold.call("guides.list", json!({"app_id":LINKED}));
    let body = query(&mut cold, "guides.get_cached");
    let status = query(&mut cold, "guides.download_status");
    assert_eq!(
        list["result"][0]["guideId"], ID,
        "signers after each local edit: {} / {}, cold body: {}, download: {}",
        second["appIds"], third["appIds"], body["title"], status["state"]
    );
    assert_eq!(body["title"], "West stairs");
    assert_eq!(status["state"], "complete");
    assert_eq!(second["appIds"], json!([OWNER, LINKED]));
    assert_eq!(third["appIds"], json!([OWNER, LINKED]));
    let stage = cold.try_stage("B refreshed", false, true);
    assert_eq!(stage["ok"], true);
    assert_eq!(
        cold.commit(stage["result"]["token"].clone(), LINKED)["ok"],
        true
    );
    assert_eq!(document(&marker(root))["appIds"], json!([LINKED]));
    assert_eq!(position(&mut cold, LINKED), bookmark);
}

#[test]
fn refused_or_identical_local_input_preserves_the_reader_link_without_signing_it() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut reader = Sidecar::start(root, true);
    let first = publish(&mut reader, root, 2);
    associate(&mut reader);
    let bookmark = save(&mut reader, LINKED, 21.0)["result"].clone();
    assert!(!import(root, OWNER, &first, b"{}").status.success());
    let output = import(root, OWNER, &first, &current_body(root, &first));
    assert!(output.status.success());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result,
        json!({"changed":false,"publicationId":first["publicationId"]})
    );
    assert_eq!(document(&marker(root)), first);
    assert_eq!(
        forget(&mut reader, OWNER)["result"],
        json!({"removed":true})
    );
    drop(reader);
    let mut cold = Sidecar::start(root, false);
    assert_eq!(position(&mut cold, LINKED), bookmark);
    assert_offline(&mut cold, LINKED);
}

#[test]
fn revoked_games_and_recreated_bookmarks_are_not_carried_into_a_local_edit() {
    for intervening_edit in [false, true] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut owner = Sidecar::start(root, true);
        let mut current = publish(&mut owner, root, 2);
        let mut linked = Sidecar::start(root, false);
        associate(&mut linked);
        if intervening_edit {
            current = edit(root, &current, "Middle edition");
        }
        assert_eq!(
            forget(&mut linked, LINKED)["result"],
            json!({"removed":true})
        );
        assert_eq!(save(&mut linked, LINKED, 28.0)["ok"], true);
        let latest = edit(root, &document(&marker(root)), "Final edition");
        assert_ne!(latest["publicationId"], current["publicationId"]);
        assert_eq!(latest["appIds"], json!([OWNER]));
        assert_eq!(forget(&mut owner, OWNER)["result"], json!({"removed":true}));
        assert_withdrawn(&mut linked, root, &latest);
    }
}

#[test]
fn links_from_a_cleared_edition_do_not_return_after_recovery_and_a_local_edit() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut owner = Sidecar::start(root, true);
    publish(&mut owner, root, 2);
    associate(&mut owner);
    let bookmark = save(&mut owner, LINKED, 36.5)["result"].clone();
    assert_eq!(owner.call("guides.clear", json!({}))["ok"], true);
    let pending = query(&mut owner, "guides.download_status");
    let linked = owner.call(
        "guides.link_offline",
        json!({"guide_id":ID, "app_id":OWNER,
        "reimport_publication_id":pending["reimportPublicationId"]}),
    );
    assert_eq!(linked["result"], true, "{linked}");
    let stage = owner.try_stage("Restored", false, true);
    assert_eq!(
        owner.commit(stage["result"]["token"].clone(), OWNER)["ok"],
        true
    );
    let restored = document(&marker(root));
    assert_eq!(restored["appIds"], json!([OWNER]));
    assert_eq!(position(&mut owner, LINKED), bookmark);
    let latest = edit(root, &restored, "Edited after recovery");
    assert_eq!(latest["appIds"], json!([OWNER]));
    assert_eq!(forget(&mut owner, OWNER)["result"], json!({"removed":true}));
    assert_withdrawn(&mut owner, root, &latest);
}

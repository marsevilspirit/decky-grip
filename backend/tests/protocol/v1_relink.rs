use super::*;
use std::io::Write;

fn status(client: &mut Sidecar) -> Value {
    client.call("guides.download_status", json!({"guide_id":ID}))
}

fn authorize(client: &mut Sidecar, id: &Value) -> Value {
    client.call(
        "guides.link_offline",
        json!({"guide_id":ID,"app_id":"8","reimport_publication_id":id}),
    )
}

fn recover(root: &Path, mut client: Sidecar, residual: bool) {
    let raw = root.join("guides").join(format!("{ID}.json"));
    assert_eq!(raw.is_file(), residual);
    let receipt = fs::read(marker(root)).unwrap();
    let current = document(&marker(root));
    assert_eq!(current["version"], 1);
    assert_eq!(current["state"], "pending");
    let id = &current["publicationId"];
    let read = client.call("guides.get_cached", json!({"guide_id":ID}));
    assert!(read["ok"] == true && read["result"].is_null(), "{read}");
    assert_eq!(
        client.call("guides.get", json!({"guide_id":ID,"force_refresh":false}))["ok"],
        false
    );
    assert_eq!(
        status(&mut client)["result"],
        json!({"state":"missing","completed":0,"total":0,"reimportPublicationId":id})
    );
    assert_eq!(client.try_stage("Ordinary", false, false)["ok"], false);
    let pre = client.try_stage("Too soon", false, true);
    assert_eq!(pre["result"]["refreshImages"], true);
    assert_eq!(
        client.commit(pre["result"]["token"].clone(), "8")["ok"],
        false
    );

    let pos = root.join("reader_positions.json");
    let previous = fs::read(&pos).ok();
    let mut disabled = Sidecar::start(root, false);
    assert_eq!(
        disabled.call("guides.get_cached", json!({"guide_id":ID}))["result"],
        Value::Null
    );
    assert!(
        status(&mut disabled)["result"]
            .get("reimportPublicationId")
            .is_none()
    );
    assert_eq!(authorize(&mut disabled, id)["ok"], false);
    assert_eq!(disabled.try_stage("Disabled", false, true)["ok"], false);
    assert_eq!(fs::read(&pos).ok(), previous);
    let floor = marker(root).with_extension("v2");
    fs::write(&floor, b"").unwrap(); // A historical writer downgraded the receipt.
    assert_eq!(status(&mut client)["ok"], false);
    assert_eq!(authorize(&mut client, id)["ok"], false);
    assert_eq!(fs::read(&pos).ok(), previous);
    fs::remove_file(floor).unwrap();
    assert_eq!(fs::read(marker(root)).unwrap(), receipt);

    // Another sidecar's withdrawal invalidates the first prompt.
    let mut other = Sidecar::start(root, true);
    assert_eq!(
        other.call("guides.remove_offline", json!({"guide_id":ID}))["ok"],
        true
    );
    let next = status(&mut client)["result"]["reimportPublicationId"].clone();
    assert_ne!(&next, id);
    assert_eq!(authorize(&mut client, id)["ok"], false);
    assert_eq!(fs::read(&pos).ok(), previous);
    assert_eq!(authorize(&mut client, &next)["result"], true);
    let approved = fs::read(&pos).unwrap();
    assert_eq!(authorize(&mut other, &next)["result"], true);
    assert_eq!(fs::read(&pos).unwrap(), approved);
    let bad = client.try_stage("Missing image", true, true);
    assert_eq!(
        client.commit(bad["result"]["token"].clone(), "8")["ok"],
        false
    );
    assert_eq!(document(&marker(root))["publicationId"], next);
    assert_eq!(
        client.call("guides.get_cached", json!({"guide_id":ID}))["result"],
        Value::Null
    );
    let good = client.try_stage("Recovered", false, true);
    assert_eq!(
        client.commit(good["result"]["token"].clone(), "8")["ok"],
        true
    );
    let ready = document(&marker(root));
    assert_eq!(ready["version"], 2);
    assert_eq!(ready["state"], "ready");
    assert_eq!(ready["appIds"], json!(["8"]));
    assert_eq!(
        other.call("guides.get_cached", json!({"guide_id":ID}))["result"]["title"],
        "Recovered"
    );
    assert_eq!(authorize(&mut other, &next)["ok"], false);
}

#[test]
fn v1_last_forget_exposes_only_reimport_even_when_offline_body_remains() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut client = Sidecar::start(root, true);
    let stage = client.stage("Old draft", false);
    assert_eq!(client.commit(stage, "7")["ok"], true);
    // Warm the normal body and summary readers before revocation.
    assert_eq!(
        client.call("guides.get_cached", json!({"guide_id":ID}))["result"]["title"],
        "Old draft"
    );
    assert_eq!(
        client.call("guides.list", json!({"app_id":"7"}))["ok"],
        true
    );
    assert_eq!(forget(&mut client, "7")["result"]["removed"], true);
    recover(root, client, true);
}

#[test]
fn v1_first_import_interrupted_before_association_can_be_reimported_after_restart() {
    for residual in [true, false] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut writer = Sidecar::start(root, true);
        let token = writer.stage("Uncommitted draft", false);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("reader_positions.json.lock"))
            .unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        writeln!(&mut writer.input,"{}",json!({"id":8,"method":"guides.commit_import","params":{"guide_id":ID,"token":token,"app_id":"7"}})).unwrap();
        writer.input.flush().unwrap();
        let body = root.join("guides").join(format!("{ID}.json"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !body.is_file() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for first body"
            );
            std::thread::sleep(Duration::from_millis(3));
        }
        writer.child.kill().unwrap();
        writer.child.wait().unwrap();
        drop(lock);
        let mut cold = Sidecar::start(root, true);
        assert!(!root.join("reader_positions.json").exists());
        if !residual {
            assert_eq!(
                cold.call("guides.remove_offline", json!({"guide_id":ID}))["ok"],
                true
            );
        }
        recover(root, cold, residual);
    }
}

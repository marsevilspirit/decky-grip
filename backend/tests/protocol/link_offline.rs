use super::*;

fn link(client: &mut Sidecar, app: &str) -> Value {
    client.call("guides.link_offline", json!({"guide_id":ID,"app_id":app}))
}

#[test]
fn linking_a_complete_offline_guide_survives_restart_and_preserves_each_bookmark_and_publication() {
    for version in [0, 1, 2] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let enrolled = version != 0;
        let mut writer = Sidecar::start(root, enrolled);
        // Initial "download complete guide" uses force_refresh in the real importer.
        let first = writer.try_stage("Route", false, true);
        assert_eq!(first["ok"], true, "{first}");
        assert_ne!(first["result"]["refreshImages"], true);
        assert_eq!(
            writer.commit(first["result"]["token"].clone(), "7")["ok"],
            true
        );
        if version == 2 {
            let refresh = writer.try_stage("Current", false, true);
            assert_eq!(refresh["result"]["refreshImages"], true);
            assert_eq!(
                writer.commit(refresh["result"]["token"].clone(), "7")["ok"],
                true
            );
        }
        assert_eq!(save(&mut writer, "7", 33.5)["ok"], true);
        let public = fs::read(marker(root)).ok();
        let pos = root.join("reader_positions.json");
        let previous = document(&pos)["positions"][format!("7:{ID}")].clone();
        let title = if version == 2 { "Current" } else { "Route" };
        assert_eq!(
            writer.call("guides.get_cached", json!({"guide_id":ID}))["result"]["title"],
            title
        );
        assert_eq!(link(&mut writer, "8")["result"], true);
        assert_eq!(document(&pos)["positions"][format!("7:{ID}")], previous);
        assert_eq!(save(&mut writer, "8", 19.25)["ok"], true);
        let after_save = fs::read(&pos).unwrap();
        drop(writer);

        let mut cold = Sidecar::start(root, enrolled);
        assert_eq!(link(&mut cold, "8")["result"], true);
        assert_eq!(fs::read(&pos).unwrap(), after_save);
        assert_eq!(fs::read(marker(root)).ok(), public);
        let listed = cold.call("guides.list", json!({"app_id":"8"}));
        assert_eq!(listed["result"][0]["guideId"], ID, "{listed}");
        assert_eq!(
            cold.call("guides.get_cached", json!({"guide_id":ID}))["result"]["title"],
            title
        );
        if version == 2 {
            let stats = cold.call("guides.stats", json!({}));
            let edition = root
                .join("guide-editions-v2")
                .join(ID)
                .join(document(&marker(root))["publicationId"].as_str().unwrap())
                .join("body.json");
            let legacy = root.join("guides").join(format!("{ID}.json"));
            assert!(!legacy.exists());
            assert_eq!(stats["result"]["files"], 1);
            assert_eq!(
                stats["result"]["bytes"],
                fs::metadata(edition).unwrap().len()
            );
            assert_eq!(document(&marker(root))["appIds"], json!(["7"]));
            let refresh = cold.try_stage("Next", false, true);
            assert_eq!(
                cold.commit(refresh["result"]["token"].clone(), "8")["ok"],
                true
            );
            assert_eq!(document(&marker(root))["appIds"], json!(["7", "8"]));
        }
    }
}

#[test]
fn linking_refuses_missing_unreadable_and_withdrawn_publications_without_writing_progress() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut writer = Sidecar::start(root, true);
    let pos = root.join("reader_positions.json");
    assert_eq!(link(&mut writer, "8")["ok"], false);
    assert!(!pos.exists());

    let first = writer.stage("Route", true);
    let filename = format!("offline-{}.png", sha(URL.as_bytes()));
    let images = root.join("images");
    fs::create_dir_all(&images).unwrap();
    let pinned = images.join(&filename);
    let png = include!("../fixtures/static_png.rs");
    fs::write(&pinned, png).unwrap();
    assert_eq!(writer.commit(first, "7")["ok"], true);
    let before = fs::read(&pos).unwrap();
    let good_marker = fs::read(marker(root)).unwrap();
    fs::remove_file(&pinned).unwrap();
    assert_eq!(link(&mut writer, "8")["ok"], false);
    fs::write(&pinned, png).unwrap();
    let live = root.join("guides").join(format!("{ID}.json"));
    let good_body = fs::read(&live).unwrap();
    let changed = String::from_utf8(good_body.clone())
        .unwrap()
        .replace("Route", "Other");
    fs::write(&live, changed).unwrap();
    assert_eq!(link(&mut writer, "8")["ok"], false);
    fs::write(&live, good_body).unwrap();
    assert_eq!(fs::read(&pos).unwrap(), before);
    assert_eq!(fs::read(marker(root)).unwrap(), good_marker);

    assert_eq!(writer.call("images.clear", json!({}))["ok"], true);
    assert_eq!(document(&marker(root))["state"], "pending");
    assert!(live.is_file());
    assert_eq!(link(&mut writer, "8")["ok"], false);
    assert_eq!(fs::read(&pos).unwrap(), before);
}

#[test]
fn linking_does_not_substitute_the_legacy_image_for_a_missing_published_image() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut writer = Sidecar::start(root, true);
    let token = writer.stage("Original", true);
    let images = root.join("images");
    fs::create_dir_all(&images).unwrap();
    let filename = format!("offline-{}.png", sha(URL.as_bytes()));
    let png = include!("../fixtures/static_png.rs");
    fs::write(images.join(&filename), png).unwrap();
    assert_eq!(writer.commit(token, "7")["ok"], true);
    let token = writer.stage("Current", true);
    assert_eq!(writer.commit(token, "7")["ok"], true);
    assert!(!root.join("guides").join(format!("{ID}.json")).exists());
    assert!(!images.join(&filename).exists());
    let receipt = document(&marker(root));
    let id = receipt["publicationId"].as_str().unwrap();
    let params = json!({"guide_id":ID,"publication_id":id,"url":URL});
    assert_eq!(
        writer.call("guides.get_published_image", params.clone())["ok"],
        true
    );
    assert_eq!(link(&mut writer, "8")["result"], true);
    let pos = root.join("reader_positions.json");
    let before = fs::read(&pos).unwrap();
    fs::remove_file(
        root.join("guide-editions-v2")
            .join(ID)
            .join(id)
            .join("images")
            .join(&filename),
    )
    .unwrap();
    // Another legacy download may pin the same URL after this guide has migrated.
    fs::write(images.join(filename), png).unwrap();
    assert_eq!(
        writer.call("guides.get_published_image", params)["ok"],
        false
    );
    assert_eq!(link(&mut writer, "9")["ok"], false);
    assert_eq!(document(&marker(root)), receipt);
    assert_eq!(fs::read(pos).unwrap(), before);
}

fn force_import(client: &mut Sidecar, id: &str, app: &str) {
    let suffix = id.strip_prefix("heybox-").unwrap();
    let staged = client.call("guides.prepare_import", json!({"force_refresh":true, "guide":{
        "guideId":id,"title":"Current","author":"A","sourceUrl":format!("https://www.xiaoheihe.cn/app/bbs/link/{suffix}"),
        "sections":[{"id":"1","title":"Chapter","html":"<p>via bench</p>"}],"imageUrls":[]
    }}));
    assert_eq!(staged["ok"], true, "{staged}");
    let committed = client.call(
        "guides.commit_import",
        json!({"guide_id":id,"app_id":app,"token":staged["result"]["token"]}),
    );
    assert_eq!(committed["ok"], true, "{committed}");
}

#[test]
fn reimport_after_last_forget_requires_current_guide_tombstone_and_keeps_offline_empty_until_success()
 {
    const OTHER: &str = "heybox-223456789012";
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut client = Sidecar::start(root, true);
    let status = |c: &mut Sidecar, id: &str| {
        c.call("guides.download_status", json!({"guide_id":id}))["result"].clone()
    };
    let authorize = |c: &mut Sidecar, id: &str, token: &Value| {
        c.call(
            "guides.link_offline",
            json!({"guide_id":id,"app_id":"8","reimport_publication_id":token}),
        )
    };
    for id in [ID, OTHER] {
        force_import(&mut client, id, "7");
        let path = root.join("guides").join(format!("{id}.json"));
        let previous_body = fs::read(&path).unwrap();
        force_import(&mut client, id, "7");
        assert_eq!(
            client.call(
                "reader_positions.forget",
                json!({"guide_key":format!("7:{id}")})
            )["result"]["removed"],
            true
        );
        // An upgrade or interrupted cleanup can leave a legacy body beneath a tombstone.
        fs::write(path, previous_body).unwrap();
    }
    let pending = status(&mut client, ID);
    let old = &pending["reimportPublicationId"];
    assert_eq!(pending["state"], "missing");
    assert!(old.as_str().is_some_and(|s| s.len() == 32));
    assert_ne!(&status(&mut client, OTHER)["reimportPublicationId"], old);
    let pos = root.join("reader_positions.json");
    let empty = fs::read(&pos).unwrap();
    assert_eq!(authorize(&mut client, OTHER, old)["ok"], false);
    assert_eq!(link(&mut client, "8")["ok"], false);
    assert_eq!(fs::read(&pos).unwrap(), empty);
    // The retained legacy body beneath the other guide's tombstone cannot block removal.
    assert_eq!(
        client.call("guides.remove_offline", json!({"guide_id":OTHER}))["ok"],
        true
    );
    assert_eq!(status(&mut client, ID), pending);
    assert_eq!(
        client.call("guides.remove_offline", json!({"guide_id":ID}))["ok"],
        true
    );
    let current = status(&mut client, ID)["reimportPublicationId"].clone();
    assert_ne!(&current, old);
    assert_eq!(authorize(&mut client, ID, old)["ok"], false);
    let receipt = fs::read(marker(root)).unwrap();
    let floor = marker(root).with_extension("v2");
    fs::remove_file(&floor).unwrap();
    assert!(
        status(&mut client, ID)
            .get("reimportPublicationId")
            .is_none()
    );
    assert_eq!(authorize(&mut client, ID, &current)["ok"], false);
    assert_eq!(fs::read(&pos).unwrap(), empty);
    fs::write(floor, b"").unwrap();

    assert_eq!(authorize(&mut client, ID, &current)["result"], true);
    let added = fs::read(&pos).unwrap();
    assert_eq!(authorize(&mut client, ID, &current)["result"], true);
    assert_eq!(fs::read(&pos).unwrap(), added);
    let broken = client.try_stage("Missing image", true, true);
    assert_eq!(
        client.commit(broken["result"]["token"].clone(), "8")["ok"],
        false
    );
    assert_eq!(fs::read(marker(root)).unwrap(), receipt);
    assert_eq!(fs::read(&pos).unwrap(), added);
    assert!(client.call("guides.get_cached", json!({"guide_id":ID}))["result"].is_null());
    assert_eq!(status(&mut client, ID)["state"], "missing");
    let next = client.try_stage("Recovered", false, true);
    assert_eq!(
        client.commit(next["result"]["token"].clone(), "8")["ok"],
        true
    );
    assert_eq!(
        client.call("guides.get_cached", json!({"guide_id":ID}))["result"]["title"],
        "Recovered"
    );
    assert_eq!(document(&marker(root))["appIds"], json!(["8"]));
    assert!(
        status(&mut client, ID)
            .get("reimportPublicationId")
            .is_none()
    );
    assert_eq!(authorize(&mut client, ID, &current)["ok"], false);
}

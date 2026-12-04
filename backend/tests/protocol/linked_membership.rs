use super::*;

const OWNER: &str = "7";
const LINKED: &str = "8";

fn publish(client: &mut Sidecar, root: &Path, version: u64) -> Value {
    // A first ordinary download creates v1. Updating the same guide selects a v2 edition.
    for _ in 0..version {
        let staged = client.try_stage("Bridge", false, true);
        assert_eq!(staged["ok"], true, "{staged}");
        assert_eq!(
            client.commit(staged["result"]["token"].clone(), OWNER)["ok"],
            true
        );
    }
    let receipt = document(&marker(root));
    assert_eq!(receipt["version"], version);
    assert_eq!(receipt["appIds"], json!([OWNER]));
    receipt
}

fn position(client: &mut Sidecar, app: &str) -> Value {
    let response = client.call(
        "reader_positions.get",
        json!({"guide_key": format!("{app}:{ID}")}),
    );
    assert_eq!(response["ok"], true, "{response}");
    response["result"].clone()
}

fn query(client: &mut Sidecar, method: &str) -> Value {
    let response = client.call(method, json!({"guide_id": ID}));
    assert_eq!(response["ok"], true, "{response}");
    response["result"].clone()
}

fn associate(client: &mut Sidecar) {
    let linked = client.call(
        "guides.link_offline",
        json!({"guide_id": ID, "app_id": LINKED}),
    );
    assert_eq!(linked["result"], true, "{linked}");
}

fn assert_offline(client: &mut Sidecar, app: &str) {
    let listed = client.call("guides.list", json!({"app_id": app}));
    assert_eq!(listed["result"][0]["guideId"], ID, "{listed}");
    assert_eq!(query(client, "guides.download_status")["state"], "complete");
    let body = query(client, "guides.get_cached");
    assert_eq!(body["title"], "Bridge");
    assert_eq!(body["offline"], true);
}

fn assert_withdrawn(client: &mut Sidecar, root: &Path, prior: &Value) {
    assert_eq!(query(client, "guides.download_status")["state"], "missing");
    assert!(query(client, "guides.get_cached").is_null());
    assert_eq!(document(&marker(root))["state"], "pending");
    if prior["version"] == 2 {
        let edition = root
            .join("guide-editions-v2")
            .join(ID)
            .join(prior["publicationId"].as_str().unwrap());
        assert!(!edition.join("body.json").exists());
    }
}

#[test]
fn reopening_checks_the_current_publication_for_the_selected_game() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut writer = Sidecar::start(root, true);
    let mut reader = Sidecar::start(root, false);
    let selected = |peer: &mut Sidecar, app: &str| {
        peer.call(
            "guides.get_publication",
            json!({"guide_id": ID, "app_id": app}),
        )
    };

    let unmanaged = selected(&mut reader, OWNER);
    assert_eq!(unmanaged["ok"], true, "{unmanaged}");
    assert!(unmanaged["result"].is_null());
    publish(&mut writer, root, 1);
    let legacy = selected(&mut reader, OWNER);
    assert_eq!(legacy["ok"], true, "{legacy}");
    assert!(legacy["result"].is_null());
    assert_eq!(selected(&mut reader, LINKED)["error"]["kind"], "cache");
    let refresh = writer.try_stage("West", false, true);
    assert_eq!(
        writer.commit(refresh["result"]["token"].clone(), OWNER)["ok"],
        true
    );
    let id = document(&marker(root))["publicationId"].clone();
    assert_eq!(selected(&mut reader, OWNER)["result"], id);
    assert_eq!(save(&mut reader, LINKED, 20.0)["ok"], true);
    assert_eq!(selected(&mut reader, LINKED)["error"]["kind"], "cache");
    associate(&mut writer);
    assert_eq!(selected(&mut reader, LINKED)["result"], id);
    assert_eq!(forget(&mut writer, OWNER)["result"]["removed"], true);
    assert_eq!(selected(&mut reader, OWNER)["error"]["kind"], "cache");
    assert_eq!(selected(&mut reader, LINKED)["result"], id);
    assert_eq!(forget(&mut writer, LINKED)["result"]["removed"], true);
    assert_eq!(selected(&mut reader, LINKED)["error"]["kind"], "cache");
    assert_eq!(selected(&mut reader, "bad")["error"]["kind"], "validation");
}

fn remaining_offline_reader(version: u64) {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut writer = Sidecar::start(root, true);
    let prior = publish(&mut writer, root, version);
    let mut reader = Sidecar::start(root, false);
    associate(&mut reader);
    let bookmark = save(&mut reader, LINKED, 19.25)["result"].clone();
    assert_eq!(bookmark["scroll_top"], 19.25);
    assert_offline(&mut reader, LINKED);
    assert_eq!(document(&marker(root))["appIds"], json!([OWNER]));

    let staged = writer.try_stage("Late route", false, true);
    assert_eq!(staged["ok"], true, "{staged}");
    assert_eq!(
        forget(&mut reader, OWNER)["result"],
        json!({"removed": true})
    );
    drop(reader);

    let mut cold = Sidecar::start(root, false);
    assert_eq!(position(&mut cold, LINKED), bookmark);
    assert!(position(&mut cold, OWNER).is_null());
    assert_offline(&mut cold, LINKED);
    let receipt = document(&marker(root));
    if receipt["state"] == "ready" {
        // This is the public Decky receipt. Merely linking a reader or forgetting
        // the signer cannot sign the new game, or keep the removed signer authorized.
        let apps = receipt["appIds"].as_array().unwrap();
        assert!(!apps.iter().any(|app| app == OWNER || app == LINKED));
    }
    let updated = save(&mut cold, LINKED, 80.5)["result"].clone();
    assert_eq!(updated["scroll_top"], 80.5);
    // A late progress writer can recreate a mark, but cannot revive A's authorization.
    assert_eq!(save(&mut cold, OWNER, 2.0)["ok"], true);
    assert_eq!(
        writer.commit(staged["result"]["token"].clone(), OWNER)["ok"],
        false
    );
    drop(writer);
    drop(cold);

    let mut restarted = Sidecar::start(root, false);
    assert_eq!(position(&mut restarted, LINKED), updated);
    assert_offline(&mut restarted, LINKED);
    assert_eq!(
        forget(&mut restarted, LINKED)["result"],
        json!({"removed":true})
    );
    assert_withdrawn(&mut restarted, root, &prior);
}

#[test]
fn v1_reader_stays_offline_after_its_signer_leaves() {
    remaining_offline_reader(1);
}

#[test]
fn v2_reader_stays_offline_after_its_signer_leaves() {
    remaining_offline_reader(2);
}

#[test]
fn forget_the_linked_game_first_keeps_the_signer_but_late_saves_cannot_hold_the_guide() {
    for version in [1, 2] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut signer = Sidecar::start(root, true);
        let prior = publish(&mut signer, root, version);
        let own = save(&mut signer, OWNER, 31.5)["result"].clone();
        let mut reader = Sidecar::start(root, false);
        associate(&mut reader);
        assert_eq!(
            forget(&mut reader, LINKED)["result"],
            json!({"removed":true})
        );
        assert!(position(&mut reader, LINKED).is_null());
        assert_eq!(position(&mut signer, OWNER), own);
        assert_offline(&mut signer, OWNER);
        assert_eq!(document(&marker(root)), prior);

        assert_eq!(save(&mut reader, LINKED, 22.0)["ok"], true);
        assert_eq!(
            forget(&mut signer, OWNER)["result"],
            json!({"removed":true})
        );
        assert_withdrawn(&mut reader, root, &prior);
    }
}

#[test]
fn a_bookmark_alone_cannot_keep_an_edition_after_the_last_player_forgets_it() {
    for version in [1, 2] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut signer = Sidecar::start(root, true);
        let prior = publish(&mut signer, root, version);
        let mut other = Sidecar::start(root, false);
        assert_eq!(save(&mut other, LINKED, 19.25)["ok"], true);
        assert_eq!(
            forget(&mut signer, OWNER)["result"],
            json!({"removed":true})
        );
        assert_eq!(position(&mut other, LINKED)["scroll_top"], 19.25);
        assert_withdrawn(&mut other, root, &prior);
    }
}

#[test]
fn relinking_after_a_late_bookmark_does_not_restore_a_revoked_prepare_token() {
    for version in [1, 2] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut owner = Sidecar::start(root, true);
        let initial = publish(&mut owner, root, version);
        let mut reader = Sidecar::start(root, true);
        associate(&mut reader);
        let staged = reader.try_stage("Withdrawn route", false, true);
        assert_eq!(staged["ok"], true, "{staged}");

        assert_eq!(
            forget(&mut owner, LINKED)["result"],
            json!({"removed":true})
        );
        assert_eq!(save(&mut owner, LINKED, 22.0)["ok"], true);
        associate(&mut owner);
        let rejected = reader.commit(staged["result"]["token"].clone(), LINKED);
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(
            document(&marker(root))["publicationId"],
            initial["publicationId"]
        );
        assert_eq!(document(&marker(root))["appIds"], json!([OWNER]));
        assert_offline(&mut reader, LINKED);
    }
}

#[test]
fn the_remaining_linked_game_can_republish_without_signing_a_recreated_owner_bookmark() {
    for version in [1, 2] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut owner = Sidecar::start(root, true);
        publish(&mut owner, root, version);
        let mut reader = Sidecar::start(root, true);
        associate(&mut reader);
        assert_eq!(forget(&mut owner, OWNER)["result"], json!({"removed":true}));
        assert_eq!(save(&mut owner, OWNER, 12.5)["ok"], true);
        let staged = reader.try_stage("Updated by B", false, true);
        assert_eq!(staged["ok"], true, "{staged}");
        let committed = reader.commit(staged["result"]["token"].clone(), LINKED);
        assert_eq!(committed["ok"], true, "{committed}");
        let record = document(&marker(root));
        assert_eq!(record["state"], "ready");
        assert_eq!(record["appIds"], json!([LINKED]));
        assert_eq!(
            query(&mut reader, "guides.get_cached")["title"],
            "Updated by B"
        );
    }
}

fn recover_pending_without_the_departing_game(a_was_authorized: bool) {
    for version in [1, 2] {
        let temp = TestDirectory::new();
        let root = &temp.0;
        let mut a = Sidecar::start(root, true);
        publish(&mut a, root, version);
        assert_eq!(forget(&mut a, OWNER)["result"], json!({"removed":true}));
        let status = query(&mut a, "guides.download_status");
        assert_eq!(status["state"], "missing");
        let current = &status["reimportPublicationId"];
        assert!(current.is_string());
        let claim = |client: &mut Sidecar, app: &str| {
            let reply = client.call(
                "guides.link_offline",
                json!({
                    "guide_id":ID, "app_id":app, "reimport_publication_id":current
                }),
            );
            assert_eq!(reply["result"], true, "{reply}");
        };
        if a_was_authorized {
            claim(&mut a, OWNER);
        } else {
            assert_eq!(save(&mut a, OWNER, 12.5)["ok"], true);
        }
        let mut b = Sidecar::start(root, true);
        claim(&mut b, LINKED);
        let bookmark = save(&mut b, LINKED, 72.5)["result"].clone();
        let held = a_was_authorized.then(|| {
            let stage = a.try_stage("A stale download", false, true);
            assert_eq!(stage["ok"], true, "{stage}");
            stage["result"]["token"].clone()
        });
        assert_eq!(forget(&mut b, OWNER)["result"], json!({"removed":true}));
        if let Some(stale_token) = held {
            assert_eq!(save(&mut b, OWNER, 14.5)["ok"], true);
            let late = a.commit(stale_token, OWNER);
            assert_eq!(late["ok"], false, "{late}");
        }
        drop(a);
        drop(b);

        let mut cold = Sidecar::start(root, true);
        assert_eq!(position(&mut cold, LINKED), bookmark);
        assert!(query(&mut cold, "guides.get_cached").is_null());
        assert_eq!(
            query(&mut cold, "guides.download_status")["state"],
            "missing"
        );
        // B already chose to download on this withdrawal; a second link prompt
        // must not be needed after another reader removes an unrelated bookmark.
        let stage = cold.try_stage("B recovered", false, true);
        assert_eq!(stage["ok"], true, "{stage}");
        let ready = cold.commit(stage["result"]["token"].clone(), LINKED);
        assert_eq!(ready["ok"], true, "{ready}");
        assert_eq!(document(&marker(root))["appIds"], json!([LINKED]));
        assert_eq!(position(&mut cold, LINKED), bookmark);
        assert_eq!(
            query(&mut cold, "guides.get_cached")["title"],
            "B recovered"
        );
    }
}

#[test]
fn forgetting_one_of_two_pending_claims_preserves_the_other_and_rejects_the_old_token() {
    recover_pending_without_the_departing_game(true);
}

#[test]
fn forgetting_only_a_bookmark_on_a_pending_guide_preserves_the_other_games_claim() {
    recover_pending_without_the_departing_game(false);
}

#[path = "local_edit_membership.rs"]
mod local_edit_membership;

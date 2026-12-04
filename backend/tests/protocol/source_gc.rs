use super::*;
use std::os::unix::fs::MetadataExt;
use std::thread;

#[test]
fn another_sidecars_discard_waits_for_the_publisher_before_reclaiming_images() {
    let temp = TestDirectory::new();
    let root = &temp.0;
    let mut cleanup = Sidecar::start(root, false);
    let other = "heybox-111111111111";
    let candidate = json!({
        "guideId":other, "title":"Other", "author":"A",
        "sourceUrl":"https://www.xiaoheihe.cn/app/bbs/link/111111111111",
        "sections":[{"id":"1","title":"Other","html":"<p>Other</p>"}], "imageUrls":[]
    });
    let staged = cleanup.call("guides.prepare_import", json!({"guide":candidate}));
    assert_eq!(staged["ok"], true, "{staged}");
    let cleanup_token = staged["result"]["token"].clone();

    let mut publisher = Sidecar::start(root, true);
    let token = publisher.stage("Ready", true);
    let images = root.join("images");
    fs::create_dir_all(&images).unwrap();
    let name = format!("offline-{}.png", sha(URL.as_bytes()));
    let bytes = include!("../fixtures/static_png.rs");
    fs::write(images.join(&name), bytes).unwrap();
    let association = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("reader_positions.json.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(association.as_raw_fd(), libc::LOCK_EX) },
        0
    );
    let writer = thread::spawn(move || publisher.commit(token, "9"));
    let body = root.join("guides").join(format!("{ID}.json"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !body.is_file() {
        assert!(
            Instant::now() < deadline,
            "publisher did not install its body"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(document(&marker(root))["state"], "pending");

    let pid = cleanup.child.id().to_string();
    let inode = format!(":{}", fs::metadata(root).unwrap().ino());
    let discard = thread::spawn(move || {
        cleanup.call(
            "guides.discard",
            json!({"guide_id":other,"token":cleanup_token}),
        )
    });
    // Observe the second RPC waiting on this settings directory rather than
    // infer that it has reached image reclamation from a fixed sleep.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            !discard.is_finished(),
            "discard bypassed active publication"
        );
        let locks = fs::read_to_string("/proc/locks").unwrap();
        if locks.lines().any(|line| {
            line.contains("-> FLOCK")
                && line.split_whitespace().any(|field| field == pid)
                && line.split_whitespace().any(|field| field.ends_with(&inode))
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "discard did not wait on the settings lock"
        );
        thread::sleep(Duration::from_millis(5));
    }
    drop(association);
    assert_eq!(writer.join().unwrap()["ok"], true);
    assert_eq!(discard.join().unwrap()["result"], true);
    assert_eq!(document(&marker(root))["images"][&name], sha(&bytes));
    assert_eq!(fs::read(images.join(name)).unwrap(), bytes.as_slice());
}

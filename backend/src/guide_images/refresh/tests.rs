use super::*;
use crate::test_support::TestDirectory;
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::process::Command;
use std::thread;

const URL: &str = "https://imgheybox.max-c.com/test/route.png";

fn png(rgb: [u8; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(&rgb, 1, 1, ExtendedColorType::Rgb8)
        .unwrap();
    out
}

#[test]
fn normal_download_reuses_red_and_explicit_refresh_privately_fetches_blue() {
    let temp = TestDirectory::new("images");
    let red = png([255, 0, 0]);
    let blue = png([0, 0, 255]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let responses = [red.clone(), blue.clone(), b"not a PNG".to_vec()];
    let server = thread::spawn(move || {
        for body in responses {
            let start = Instant::now();
            let socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        assert!(start.elapsed() < Duration::from_secs(5));
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = BufReader::new(socket);
            let mut line = String::new();
            request.read_line(&mut line).unwrap();
            assert!(line.starts_with("GET /test/route.png "));
            while line != "\r\n" {
                line.clear();
                assert_ne!(request.read_line(&mut line).unwrap(), 0);
            }
            let mut socket = request.into_inner();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            socket.write_all(&body).unwrap();
        }
    });
    // The test transport routes the allowlisted origin to our binary fixture.
    // Production download still validates the URL, response size, type and body.
    let count = Arc::new(AtomicU64::new(0));
    let requests = count.clone();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .proxy(None)
        .middleware(
            move |mut req: ureq::http::Request<ureq::SendBody>,
                  next: ureq::middleware::MiddlewareNext| {
                requests.fetch_add(1, Ordering::Relaxed);
                *req.uri_mut() = format!("http://{address}{}", req.uri().path_and_query().unwrap())
                    .parse()
                    .unwrap();
                next.handle(req)
            },
        )
        .build()
        .into();
    let cache = GuideImageCache::with_fetcher(
        temp.path(),
        move |u, t, b| download(&agent, u, t, b),
        ImageLimits::default(),
    )
    .unwrap();
    let urls = HashSet::from([URL.to_owned()]);
    let name = format!("offline-{}.png", cache_digest(URL));
    let old = temp.path().join(&name);
    assert!(cache.download(URL).unwrap());
    assert!(cache.download(URL).unwrap());
    assert_eq!(fs::read(&old).unwrap(), red);
    let retained = cache.stage_pinned(&urls).unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);
    let same = temp.0.join("old-edition");
    retained.install(&same).unwrap();
    assert_eq!(fs::read(same.join(&name)).unwrap(), red);

    let fresh = cache.start_refresh(&urls).unwrap();
    assert!(fresh.total_bytes().is_err());
    assert!(cache.refresh_one(&fresh, "http://127.0.0.1/").is_err());
    assert!(
        cache
            .refresh_one(&fresh, "https://imgheybox.max-c.com/other.png")
            .is_err()
    );
    assert_eq!(count.load(Ordering::Relaxed), 1);
    cache.refresh_one(&fresh, URL).unwrap();
    cache.refresh_one(&fresh, URL).unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 2);
    assert_eq!(fresh.total_bytes().unwrap(), blue.len() as u64);
    assert_eq!(fs::read(&old).unwrap(), red);
    let edition = temp.0.join("blue-edition");
    let manifest = fresh.install(&edition).unwrap();
    assert_eq!(manifest[&name], format!("{:x}", Sha256::digest(&blue)));
    let recovered = fs::read(edition.join(&name)).unwrap();
    assert_eq!(recovered, blue);
    assert_eq!(
        cache.render_published(&name, recovered).unwrap()["fromCache"],
        true
    );
    let invalid = cache.start_refresh(&urls).unwrap();
    assert!(cache.refresh_one(&invalid, URL).is_err());
    assert!(invalid.install(&temp.0.join("failed")).is_err());
    assert_eq!(count.load(Ordering::Relaxed), 3);
    assert_eq!(fs::read(old).unwrap(), red);
    assert_eq!(fs::read(edition.join(name)).unwrap(), blue);
    server.join().unwrap();
}

fn tiny_cache(root: &Path) -> GuideImageCache {
    let bytes = png([1, 2, 3]);
    let limit = bytes.len();
    GuideImageCache::with_fetcher(
        root,
        move |_, _, _| Ok(("image/png".into(), bytes.clone())),
        ImageLimits {
            max_disk_bytes: limit,
            ..ImageLimits::default()
        },
    )
    .unwrap()
}

#[test]
fn legacy_image_writes_and_quota_changes_include_published_images() {
    let temp = TestDirectory::new("images");
    let edition = temp
        .0
        .join("guide-editions-v2/heybox-123456789012/0123456789abcdef0123456789abcdef/images");
    fs::create_dir_all(&edition).unwrap();
    let bytes = png([0, 0, 255]);
    let size = bytes.len();
    let label = format!("offline-{}.png", cache_digest(URL));
    let published = edition.join(label);
    fs::write(&published, &bytes).unwrap();
    let cache = GuideImageCache::with_fetcher(
        temp.path(),
        move |_, _, _| Ok(("image/png".into(), bytes.clone())),
        ImageLimits {
            max_disk_bytes: size * 2,
            ..ImageLimits::default()
        },
    )
    .unwrap();
    assert!(cache.download(URL).unwrap());
    assert_eq!(
        cache
            .download("https://imgheybox.max-c.com/test/other.png")
            .unwrap_err()
            .kind(),
        ImageErrorKind::Capacity
    );
    assert_eq!(cache.legacy_disk_bytes(), size as u64);
    let stats = cache.stats();
    assert_eq!(stats["diskBytes"], size * 2);
    assert_eq!(stats["offlineBytes"], size * 2);
    assert_eq!(stats["files"], 2);
    File::options()
        .write(true)
        .open(published)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    assert!(cache.set_disk_limit(64 * 1024 * 1024).is_err());
    assert!(cache.is_downloaded(URL).unwrap());
}

#[test]
#[ignore = "spawned by staging_reservations_recover_after_worker_exit"]
fn hold_reservation() {
    let root = PathBuf::from(std::env::var_os("GRIP_TEST_STAGE_ROOT").unwrap());
    let cache = tiny_cache(&root);
    let stage = cache
        .start_refresh(&HashSet::from([URL.to_owned()]))
        .unwrap();
    cache.refresh_one(&stage, URL).unwrap();
    fs::write(root.join("reserved"), b"").unwrap();
    // The parent kills this process after observing its reservation.
    thread::sleep(Duration::from_secs(8));
}

#[test]
fn staging_reservations_recover_after_worker_exit() {
    let temp = TestDirectory::new("images");
    let cache = tiny_cache(&temp.path());
    let mut worker = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "guide_images::refresh::tests::hold_reservation",
        ])
        .env("GRIP_TEST_STAGE_ROOT", temp.path())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !temp.path().join("reserved").is_file() {
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "child did not reserve space"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let stage = cache
        .start_refresh(&HashSet::from([URL.to_owned()]))
        .unwrap();
    assert_eq!(
        cache.refresh_one(&stage, URL).unwrap_err().kind(),
        ImageErrorKind::Capacity
    );
    worker.kill().unwrap();
    worker.wait().unwrap();
    cache.refresh_one(&stage, URL).unwrap();
    assert_eq!(fs::read_dir(temp.path().join(STAGING)).unwrap().count(), 1);
    drop(stage);
    assert_eq!(fs::read_dir(temp.path().join(STAGING)).unwrap().count(), 0);
}

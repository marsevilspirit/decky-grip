// Loaded by the library test binary only. The Python cross-repository driver
// supplies two independent loopback ports for RPC and for the synthetic origin.
thread_local! {
    static REFRESH_ORIGIN_PORT: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
}

pub(super) fn refresh_fixture_images(directory: PathBuf) -> GuideImageCache {
    let Some(port) = REFRESH_ORIGIN_PORT.get() else {
        return GuideImageCache::new(directory);
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .build()
        .into();
    GuideImageCache::with_fetcher(
        directory,
        move |url, timeout, max_bytes| {
            let file = match url {
                "https://imgheybox.max-c.com/synthetic.png"
                | "https://imgheybox.max-c.com/third.png" => "synthetic.png",
                "https://imgheybox.max-c.com/second.png"
                | "https://imgheybox.max-c.com/fourth.png" => "second.png",
                _ => return Err(ImageError::download("unknown fixture image")),
            };
            let mut response = agent
                .get(format!("http://127.0.0.1:{port}/{file}"))
                .config()
                .timeout_global(Some(timeout))
                .build()
                .call()
                .map_err(|error| ImageError::download(error.to_string()))?;
            let mime = response.headers()["content-type"]
                .to_str()
                .unwrap()
                .to_owned();
            let bytes = response
                .body_mut()
                .with_config()
                .limit(max_bytes as u64)
                .read_to_vec()
                .map_err(|error| ImageError::download(error.to_string()))?;
            Ok((mime, bytes))
        },
        crate::guide_images::ImageLimits::default(),
    )
    .unwrap()
}

#[test]
#[ignore = "started by Decky AI tests/integration/guide_image_refresh.py"]
fn refresh_loopback_rpc() {
    let port = |name| std::env::var(name).unwrap().parse::<u16>().unwrap();
    REFRESH_ORIGIN_PORT.set(Some(port("GRIP_FIXTURE_ORIGIN_PORT")));
    let stream = std::net::TcpStream::connect((
        std::net::Ipv4Addr::LOCALHOST,
        port("GRIP_FIXTURE_RPC_PORT"),
    ))
    .unwrap();
    let root = PathBuf::from(std::env::var_os("GRIP_FIXTURE_SETTINGS").unwrap());
    let (device, sysfs, proc_root) = missing_roots();
    serve_with_hotkey_roots(
        root.join("positions.json"),
        std::io::BufReader::new(stream.try_clone().unwrap()),
        stream,
        device,
        sysfs,
        proc_root,
    )
    .unwrap();
}

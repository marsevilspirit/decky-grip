use super::*;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::process::ChildStdin;
use std::time::{Duration, Instant};

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "child did not reach the requested I/O boundary"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn lock_scope(f: &Fixture) -> File {
    let scope = File::open(&f.directory.0).unwrap();
    assert_eq!(unsafe { libc::flock(scope.as_raw_fd(), libc::LOCK_EX) }, 0);
    scope
}

fn wait_for_flock(scope: &File, child: &mut Child) {
    let pid = child.id().to_string();
    let inode = format!(":{}", scope.metadata().unwrap().ino());
    wait_until(|| {
        assert!(
            child.try_wait().unwrap().is_none(),
            "writer exited before acquiring the settings lock"
        );
        fs::read_to_string("/proc/locks")
            .unwrap()
            .lines()
            .any(|line| {
                line.contains("-> FLOCK")
                    && line.split_whitespace().any(|s| s == pid)
                    && line.split_whitespace().any(|s| s.ends_with(&inode))
            })
    });
}

fn terminate(child: &mut Child) {
    assert_eq!(unsafe { libc::kill(child.id() as _, libc::SIGTERM) }, 0);
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
}

fn stream_before_eof(f: &Fixture) -> (Child, ChildStdin) {
    let mut streaming = f.enabled_command("123", BASE).spawn().unwrap();
    let mut input = streaming.stdin.take().unwrap();
    input.write_all(&body("West")).unwrap();
    wait_until(|| {
        assert!(streaming.try_wait().unwrap().is_none());
        let mut unread: libc::c_int = -1;
        assert_eq!(
            unsafe { libc::ioctl(input.as_raw_fd(), libc::FIONREAD, &mut unread) },
            0
        );
        unread == 0
    });
    (streaming, input)
}

#[test]
fn cancelling_before_stdin_eof_or_while_waiting_for_the_writer_lock_preserves_a() {
    let f = Fixture::published();
    let (mut streaming, input) = stream_before_eof(&f);
    terminate(&mut streaming);
    drop(input);
    f.assert_original();

    let scope = lock_scope(&f);
    let mut waiting = f.send("123", BASE, &body("West"));
    wait_for_flock(&scope, &mut waiting);
    terminate(&mut waiting);
    drop(scope);
    f.assert_original();
}

#[test]
fn clear_from_a_disabled_sidecar_rejects_a_writer_that_already_read_the_body() {
    let f = Fixture::published();
    let (late, input) = stream_before_eof(&f);
    let root = &f.directory.0;
    let mut clearer = f
        .sidecar()
        .arg(root.join("positions.json"))
        .spawn()
        .unwrap();
    let mut requests = clearer.stdin.take().unwrap();
    writeln!(requests, "{}", json!({"id":1, "method":"guides.clear"})).unwrap();
    let response = BufReader::new(clearer.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .find(|message| message["id"] == 1)
        .unwrap();
    assert_eq!(response["ok"], true, "{response}");
    drop(requests);
    assert!(clearer.wait().unwrap().success());
    let tombstone = f.receipt();
    assert_eq!(
        serde_json::from_slice::<Value>(&tombstone).unwrap()["state"],
        "pending"
    );
    let progress = fs::read(root.join("reader_positions.json")).unwrap();
    drop(input);
    let rejected = late.wait_with_output().unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("版本不匹配"));
    assert_eq!(f.receipt(), tombstone);
    assert_eq!(
        fs::read(root.join("reader_positions.json")).unwrap(),
        progress
    );
    assert!(
        GuideReader::new(root.join("guides"))
            .get_cached(GUIDE)
            .unwrap()
            .is_none()
    );
}

#[test]
fn only_one_waiting_writer_can_replace_the_same_generation() {
    let f = Fixture::published();
    let scope = lock_scope(&f);
    let mut west = f.send("123", BASE, &body("West"));
    let mut north = f.send("456", BASE, &body("North"));
    wait_for_flock(&scope, &mut west);
    wait_for_flock(&scope, &mut north);
    drop(scope);
    let west = west.wait_with_output().unwrap();
    let north = north.wait_with_output().unwrap();
    assert_ne!(west.status.success(), north.status.success());
    let (winner, route) = if west.status.success() {
        (west, "West")
    } else {
        (north, "North")
    };
    let winner = result(&winner);
    assert_eq!(winner["changed"], true);
    let id = winner["publicationId"].as_str().unwrap();
    assert_ne!(id, BASE);
    f.assert_edition(id, &body(route));
    assert!(!f.import("456", BASE, &body("East")).status.success());
    f.assert_edition(id, &body(route));

    let restored = result(&f.import("456", id, &body("East")));
    let restored_id = restored["publicationId"].as_str().unwrap();
    assert_eq!(restored["changed"], true);
    assert_ne!(restored_id, id);
    assert_ne!(restored_id, BASE);
    assert!(!f.import("123", BASE, &body("South")).status.success());
    let identical = result(&f.import("123", restored_id, &body("East")));
    assert_eq!(identical["changed"], false);
    assert_eq!(identical["publicationId"], restored_id);
    f.assert_edition(restored_id, &body("East"));
}

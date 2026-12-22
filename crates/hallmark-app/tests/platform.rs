//! Platform capability checks for the M0 Rune spike (file watching and process spawning).

#![forbid(unsafe_code)]

use std::fs;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rune_fs_watch::{RecursiveMode, WatchEvent, Watcher};

#[test]
fn native_file_watcher_observes_a_new_file() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("hallmark-watch-{}-{unique}", std::process::id()));
    fs::create_dir(&dir).expect("create temp watch dir");

    let (tx, rx) = mpsc::channel::<WatchEvent>();
    let mut watcher = Watcher::new(move |event| {
        if let Ok(event) = event {
            let _ = tx.send(event);
        }
    })
    .expect("create platform watcher");

    // All three launch platforms have a native backend; other platforms fall back to polling.
    if cfg!(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows"
    )) {
        assert!(
            watcher.is_event_driven(),
            "expected native OS watcher backend"
        );
    }
    watcher
        .watch(&dir, RecursiveMode::Recursive)
        .expect("register directory watch");

    let file = dir.join("index");
    fs::write(&file, b"ref: refs/heads/main\n").expect("write watched file");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_file = false;
    while Instant::now() < deadline {
        match rx.recv_timeout(deadline - Instant::now()) {
            Ok(event) if event.paths.iter().any(|p| p == &file) => {
                saw_file = true;
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }

    drop(watcher);
    let _ = fs::remove_dir_all(&dir);
    assert!(saw_file, "watcher did not report the created file");
}

#[test]
fn off_thread_task_can_spawn_a_process() {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", "exit", "0"]);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = Command::new("true");

    let (tx, rx) = mpsc::channel();
    rune::task::spawn("hallmark-process-smoke", move || {
        let ok = cmd.status().map(|status| status.success());
        let _ = tx.send(ok);
    })
    .expect("spawn off-thread task");

    let status = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("process task finished");
    assert!(status.expect("process status"), "child process failed");
}

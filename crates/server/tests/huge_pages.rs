//! Собранный бинарник отказывается от огромных страниц ядра (`disable_huge_pages`).
#![cfg(target_os = "linux")]

use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn the_process_has_no_huge_pages() {
    let dir = tempfile::tempdir().unwrap();
    // Канал вместо файла: процесс останавливается на чтении настроек.
    let made = Command::new("mkfifo")
        .arg(dir.path().join("init.yaml"))
        .status()
        .unwrap();
    assert!(made.success());
    let mut child = Command::new(env!("CARGO_BIN_EXE_ulov"))
        .arg("maintain")
        .current_dir(dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let status = format!("/proc/{}/status", child.id());
    let mut off = false;
    for _ in 0..100 {
        let text = std::fs::read_to_string(&status).unwrap_or_default();
        off = text
            .lines()
            .any(|l| l.split_whitespace().eq(["THP_enabled:", "0"]));
        if off {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(off);
}

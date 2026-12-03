//! Malformed input from the terminal never stops the app: a mouse report
//! with a 0 for its row or column (cells count from 1) is ignored, and the
//! app still quits on `q`.
#![cfg(unix)]

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_meat-proxy");

/// A scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_mouse_report_at_row_or_column_0_is_ignored() {
    let dir = Scratch(std::env::temp_dir().join(format!("mp-malformed-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(dir.0.join("config")).unwrap();

    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(BIN);
    // Not a repository, with a config of its own: no repositories.
    cmd.cwd(&dir.0);
    cmd.env("XDG_CONFIG_HOME", dir.0.join("config"));
    cmd.env("MEAT_PROXY_HOOKS", "off");
    cmd.env("MEAT_PROXY_NOTIFY", "off");
    let mut child = pty.slave.spawn_command(cmd).unwrap();
    drop(pty.slave);

    let out = Arc::new(Mutex::new(Vec::new()));
    let mut reader = pty.master.try_clone_reader().unwrap();
    std::thread::spawn({
        let out = out.clone();
        move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                out.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        }
    });
    let shown = |text: &str| String::from_utf8_lossy(&out.lock().unwrap()).contains(text);
    let mut writer = pty.master.take_writer().unwrap();

    // Drawn: it waits up to 2 s for the keyboard query's answer first.
    let drawn = Instant::now() + Duration::from_secs(20);
    // (Cursor moves stand for its spaces.)
    while !shown("repositories") {
        assert!(Instant::now() < drawn, "never drawn");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Presses, releases and the wheel at row 0 and at column 0.
    for report in [
        "\x1b[<0;5;0M",
        "\x1b[<0;5;0m",
        "\x1b[<0;0;5M",
        "\x1b[<0;0;5m",
        "\x1b[<65;5;0M",
        "\x1b[<64;0;5M",
    ] {
        writer.write_all(report.as_bytes()).unwrap();
        writer.flush().unwrap();
        std::thread::sleep(Duration::from_millis(50));
    }
    writer.write_all(b"q").unwrap();
    writer.flush().unwrap();

    let quit = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > quit {
            let _ = child.kill();
            panic!(
                "still running after q: {}",
                String::from_utf8_lossy(&out.lock().unwrap())
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status:?}");
    assert!(!shown("panicked"));
}

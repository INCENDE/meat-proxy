//! `meat-proxy --hook`, as a Claude Code hook runs it: one datagram to the
//! socket, no output, exit 0, and quickly.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_meat-proxy");

/// A socket in a scratch directory, both removed on drop.
struct Sock {
    dir: PathBuf,
    sock: UnixDatagram,
}

impl Sock {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mp-hook-cli-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = UnixDatagram::bind(dir.join("s.sock")).unwrap();
        Sock { dir, sock }
    }

    fn path(&self) -> PathBuf {
        self.dir.join("s.sock")
    }

    /// The next line received within `wait`.
    fn recv(&self, wait: Duration) -> Option<String> {
        self.sock.set_read_timeout(Some(wait)).unwrap();
        let mut buf = [0u8; 4096];
        let n = self.sock.recv(&mut buf).ok()?;
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    }
}

impl Drop for Sock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Run the binary once, so a timed run measures the hook and not the
/// first launch of a freshly built binary (which macOS checks first, and
/// that can take seconds).
fn warm_up() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = Command::new(BIN).arg("--help").output();
    });
}

/// Run `meat-proxy --hook <sock> <id> <event>` with `input` on stdin.
fn run(sock: &Path, id: &str, event: &str, input: &str) -> Output {
    let mut child = Command::new(BIN)
        .arg("--hook")
        .arg(sock)
        .args([id, event])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn assert_silent_success(out: &Output) {
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
}

#[test]
fn hook_sends_one_datagram_and_prints_nothing() {
    let s = Sock::new();
    let out = run(
        &s.path(),
        "7",
        "StopFailure",
        r#"{"session_id":"x","hook_event_name":"StopFailure","error":"rate_limit"}"#,
    );
    assert_silent_success(&out);
    assert_eq!(
        s.recv(Duration::from_secs(5)).as_deref(),
        Some("mp1\t7\tStopFailure\trate_limit\n")
    );
    assert_eq!(s.recv(Duration::from_millis(200)), None, "exactly one");
}

#[test]
fn subagent_stop_failure_dropped() {
    let s = Sock::new();
    for event in ["StopFailure", "Stop"] {
        let input = format!(
            r#"{{"session_id":"x","agent_id":"a1","hook_event_name":"{event}","error":"rate_limit"}}"#
        );
        let out = run(&s.path(), "7", event, &input);
        assert_silent_success(&out);
        assert_eq!(s.recv(Duration::from_millis(500)), None, "{event}");
    }

    let out = run(
        &s.path(),
        "7",
        "PermissionRequest",
        r#"{"session_id":"x","agent_id":"a1","tool_name":"Bash","tool_input":{}}"#,
    );
    assert_silent_success(&out);
    assert_eq!(
        s.recv(Duration::from_secs(5)).as_deref(),
        Some("mp1\t7\tPermissionRequest\tBash\n"),
        "a subagent's question still needs you"
    );
}

#[test]
fn missing_socket_silent_and_fast() {
    let s = Sock::new();
    warm_up();
    // Fast means it doesn't wait out its 2 s deadline. The best of three
    // runs is measured: a busy machine can slow one launch that much,
    // while a client that waits does so every time.
    let fastest = (0..3)
        .map(|_| {
            let start = Instant::now();
            let out = run(&s.dir.join("missing.sock"), "7", "Stop", "{}");
            assert_silent_success(&out);
            start.elapsed()
        })
        .min()
        .unwrap();
    assert!(fastest < Duration::from_secs(2), "{fastest:?}");
}

#[test]
fn watchdog_when_stdin_never_closes() {
    let s = Sock::new();
    warm_up();
    let start = Instant::now();
    let mut child = Command::new(BIN)
        .arg("--hook")
        .arg(s.path())
        .args(["7", "Stop"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Held open (and unwritten) until the child is done.
    let stdin = child.stdin.take().unwrap();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            panic!("still running after 5 s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(stdin);
    assert!(status.success());
}

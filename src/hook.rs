//! Claude Code hooks that report each pane session's turns to meat-proxy.
//!
//! Every session is started with `claude --settings <json>` adding a few
//! hooks. Each runs `meat-proxy --hook <socket> <session id> <event>`
//! (`run_client`), which sends one line to this process's datagram socket
//! (`HookServer`). The line is `mp1\t<id>\t<event>\t<detail>\n`; nothing
//! here parses JSON beyond picking out one string field.

use crate::event::AppEvent;
use crate::pane::SessionId;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;

/// The wire format's version, the first field of every line.
const VERSION: &str = "mp1";
/// Longest event name and detail sent, in bytes.
const EVENT_MAX: usize = 64;
const DETAIL_MAX: usize = 128;
/// Most of a hook's input read (Claude's JSON); the rest is discarded.
const INPUT_MAX: u64 = 64 * 1024;
/// The hook client exits by then whatever happens.
const CLIENT_DEADLINE: Duration = Duration::from_secs(2);

/// A hook's report about one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookEvent {
    pub session: SessionId,
    pub kind: HookKind,
    /// The tool asking permission (PermissionRequest) or the error kind
    /// (StopFailure); empty otherwise.
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookKind {
    SessionStart,
    /// A turn starts (UserPromptSubmit).
    Prompt,
    /// Claude asks something: a permission request, AskUserQuestion or an
    /// MCP input dialog.
    Ask,
    /// The main agent's turn ended.
    Stop,
    /// The turn ended on an API error.
    StopFailure,
}

/// Up to `max` bytes of `s` (cut on a character boundary), without tabs,
/// newlines or other control characters.
fn clean(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

pub fn format_line(id: SessionId, event: &str, detail: Option<&str>) -> String {
    format!(
        "{VERSION}\t{id}\t{}\t{}\n",
        clean(event, EVENT_MAX),
        clean(detail.unwrap_or(""), DETAIL_MAX)
    )
}

pub fn parse_line(line: &str) -> Option<HookEvent> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let mut fields = line.splitn(4, '\t');
    let (version, id, event, detail) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
    );
    if version != VERSION {
        return None;
    }
    let session = id.parse().ok()?;
    let kind = kind_of(event, detail)?;
    // Only a permission request's tool and an error's kind are shown.
    let detail = match event {
        "PermissionRequest" | "StopFailure" => detail.to_string(),
        _ => String::new(),
    };
    Some(HookEvent {
        session,
        kind,
        detail,
    })
}

fn kind_of(event: &str, detail: &str) -> Option<HookKind> {
    Some(match event {
        "SessionStart" => HookKind::SessionStart,
        "UserPromptSubmit" => HookKind::Prompt,
        "PermissionRequest" => HookKind::Ask,
        "PreToolUse" if detail == "AskUserQuestion" => HookKind::Ask,
        "Notification" if detail.starts_with("elicitation") => HookKind::Ask,
        "Stop" => HookKind::Stop,
        "StopFailure" => HookKind::StopFailure,
        _ => return None,
    })
}

/// The string value of the first `"key": "…"` in `input`, unescaping only
/// `\"` and `\\`, at most `DETAIL_MAX` bytes. Claude puts the fields every
/// hook gets (`agent_id` among them) first; a key quoted inside a string
/// value reads `\"key\"` there, so it doesn't match.
fn json_str_field(input: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let mut from = 0;
    while let Some(at) = input[from..].find(&pat) {
        from += at + pat.len();
        let rest = input[from..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let Some(value) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let mut out = String::new();
        let mut chars = value.chars();
        while let Some(c) = chars.next() {
            let c = match c {
                '"' => break,
                '\\' => match chars.next() {
                    Some(e @ ('"' | '\\')) => e,
                    Some(e) => {
                        out.push('\\');
                        e
                    }
                    None => break,
                },
                c => c,
            };
            if out.len() + c.len_utf8() > DETAIL_MAX {
                break;
            }
            out.push(c);
        }
        return Some(out);
    }
    None
}

/// The shell command a hook runs for `event`. Its output goes nowhere and
/// it always succeeds, so a missing or replaced binary never shows Claude
/// an error or puts text into its context.
pub fn hook_command(exe: &Path, sock: &Path, id: SessionId, event: &str) -> String {
    use crate::claude::shell_quote;
    format!(
        "{} --hook {} {id} {event} >/dev/null 2>&1 || true",
        shell_quote(&exe.to_string_lossy()),
        shell_quote(&sock.to_string_lossy())
    )
}

/// `s` as a JSON string.
fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The settings (compact JSON) that add our hooks to session `id`, for
/// `claude --settings`. `None` if a path isn't UTF-8.
pub fn settings_json(exe: &Path, sock: &Path, id: SessionId) -> Option<String> {
    exe.to_str()?;
    sock.to_str()?;
    // (event, matcher)
    const HOOKS: [(&str, Option<&str>); 7] = [
        ("SessionStart", None),
        ("UserPromptSubmit", None),
        ("PermissionRequest", None),
        ("PreToolUse", Some("AskUserQuestion")),
        (
            "Notification",
            Some("elicitation_dialog|elicitation_url_dialog"),
        ),
        ("Stop", None),
        ("StopFailure", None),
    ];
    let entries: Vec<String> = HOOKS
        .iter()
        .map(|&(event, matcher)| {
            let matcher = matcher
                .map(|m| format!("\"matcher\":{},", json_string(m)))
                .unwrap_or_default();
            format!(
                "\"{event}\":[{{{matcher}\"hooks\":[{{\"type\":\"command\",\"command\":{},\"timeout\":5}}]}}]",
                json_string(&hook_command(exe, sock, id, event))
            )
        })
        .collect();
    Some(format!("{{\"hooks\":{{{}}}}}", entries.join(",")))
}

/// The socket hooks report to, and the private directory holding it. Both
/// are removed on drop.
pub struct HookServer {
    dir: PathBuf,
    path: PathBuf,
}

impl HookServer {
    /// Bind the socket and start a thread that sends each line received
    /// to `tx` as `AppEvent::Hook`.
    #[cfg(unix)]
    pub fn start(tx: Sender<AppEvent>) -> io::Result<HookServer> {
        use std::os::unix::net::UnixDatagram;
        let dir = private_dir()?;
        let path = dir.join("hooks.sock");
        let server = HookServer { dir, path };
        let sock = UnixDatagram::bind(&server.path)?;
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            loop {
                match sock.recv(&mut buf) {
                    Ok(n) => {
                        let Some(ev) = std::str::from_utf8(&buf[..n]).ok().and_then(parse_line)
                        else {
                            continue;
                        };
                        if tx.send(AppEvent::Hook(ev)).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        Ok(server)
    }

    #[cfg(not(unix))]
    pub fn start(_tx: Sender<AppEvent>) -> io::Result<HookServer> {
        Err(io::Error::other("hooks need a Unix system"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for HookServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// A new directory only we can enter: `$TMPDIR/meat-proxy-<pid>-<nanos>`,
/// or under `/tmp` if the socket's path would be too long (macOS allows
/// 104 bytes). Directories left there by meat-proxy processes that have
/// gone are removed first.
#[cfg(unix)]
fn private_dir() -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::DirBuilderExt;
    let mut base = std::env::temp_dir();
    let longest = base.join(format!(
        "meat-proxy-{}-{}/hooks.sock",
        u32::MAX,
        999_999_999
    ));
    if longest.as_os_str().as_bytes().len() > 100 {
        base = PathBuf::from("/tmp");
    }
    sweep(&base);
    for _ in 0..100 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let dir = base.join(format!("meat-proxy-{}-{nanos}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no free directory for the hook socket"))
}

/// Remove the socket directories in `base` that belong to this user and
/// whose meat-proxy process is gone. Quitting removes its own, but closing
/// the terminal window kills the process first, leaving its directory
/// until the next start.
#[cfg(unix)]
fn sweep(base: &Path) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    // SAFETY: geteuid has no preconditions and can't fail.
    let uid = unsafe { libc::geteuid() };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(socket_dir_pid) else {
            continue;
        };
        let dir = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() || meta.uid() != uid || pid_alive(pid) {
            continue;
        }
        let _ = std::fs::remove_file(dir.join("hooks.sock"));
        let _ = std::fs::remove_dir(&dir);
    }
}

/// The pid in a socket directory's name, `meat-proxy-<pid>-<nanos>`.
fn socket_dir_pid(name: &str) -> Option<u32> {
    let (pid, nanos) = name.strip_prefix("meat-proxy-")?.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(pid) && digits(nanos))
        .then(|| pid.parse().ok())
        .flatten()
}

/// The process exists (even if it isn't ours to signal).
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    if pid <= 0 {
        return true;
    }
    // SAFETY: signal 0 sends nothing; it only checks the pid.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Parse a `MEAT_PROXY_HOOKS` value (case-insensitive): on (also empty or
/// unset, `1`) or off (also `0`, `none`). `Err` holds a note for the
/// status line; hooks stay on then.
pub fn hooks_enabled(value: Option<&str>) -> Result<bool, String> {
    match value.unwrap_or("").trim().to_lowercase().as_str() {
        "" | "on" | "1" => Ok(true),
        "off" | "0" | "none" => Ok(false),
        _ => Err(format!(
            "MEAT_PROXY_HOOKS={:?} isn't supported (use on or off); using on",
            value.unwrap_or("")
        )),
    }
}

/// `meat-proxy --hook <socket> <session id> <event>`, run by a Claude Code
/// hook with its JSON on stdin: send one line to the socket and exit 0,
/// printing nothing, within `CLIENT_DEADLINE` whatever happens.
pub fn run_client(args: &[String]) -> ! {
    std::thread::spawn(|| {
        std::thread::sleep(CLIENT_DEADLINE);
        std::process::exit(0);
    });
    let mut input = Vec::new();
    {
        use std::io::Read;
        let mut stdin = io::stdin().lock();
        let _ = (&mut stdin).take(INPUT_MAX).read_to_end(&mut input);
        // Read the rest too, so Claude's write never fails.
        let _ = io::copy(&mut stdin, &mut io::sink());
    }
    let input = String::from_utf8_lossy(&input);
    if let [sock, id, event] = args
        && let Ok(id) = id.parse::<SessionId>()
    {
        let event = event.as_str();
        // A subagent's end isn't the turn's end.
        let subagent = json_str_field(&input, "agent_id").is_some();
        if !(subagent && matches!(event, "Stop" | "StopFailure")) {
            let detail = match event {
                "StopFailure" => json_str_field(&input, "error"),
                "Notification" => json_str_field(&input, "notification_type"),
                "PermissionRequest" | "PreToolUse" => json_str_field(&input, "tool_name"),
                "SessionStart" => json_str_field(&input, "source"),
                _ => None,
            };
            send(Path::new(sock), &format_line(id, event, detail.as_deref()));
        }
    }
    std::process::exit(0)
}

#[cfg(unix)]
fn send(sock: &Path, line: &str) {
    use std::os::unix::net::UnixDatagram;
    if let Ok(s) = UnixDatagram::unbound() {
        let _ = s.set_nonblocking(true);
        let _ = s.send_to(line.as_bytes(), sock);
    }
}

#[cfg(not(unix))]
fn send(_sock: &Path, _line: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_roundtrip() {
        let line = format_line(7, "StopFailure", Some("rate_limit"));
        assert_eq!(line, "mp1\t7\tStopFailure\trate_limit\n");
        assert_eq!(
            parse_line(&line),
            Some(HookEvent {
                session: 7,
                kind: HookKind::StopFailure,
                detail: "rate_limit".into(),
            })
        );
        assert_eq!(
            parse_line(&format_line(3, "PermissionRequest", Some("Bash"))),
            Some(HookEvent {
                session: 3,
                kind: HookKind::Ask,
                detail: "Bash".into(),
            })
        );
        assert_eq!(
            parse_line(&format_line(3, "PreToolUse", Some("AskUserQuestion"))),
            Some(HookEvent {
                session: 3,
                kind: HookKind::Ask,
                detail: String::new(),
            }),
            "not a permission: no tool shown"
        );
    }

    #[test]
    fn parse_rejects() {
        assert_eq!(parse_line("mp2\t7\tStop\t\n"), None, "version");
        assert_eq!(parse_line("mp1\tx7\tStop\t\n"), None, "id");
        assert_eq!(parse_line("mp1\t-1\tStop\t\n"), None, "id");
        assert_eq!(parse_line("mp1\t7\tStop\n"), None, "missing detail");
        assert_eq!(parse_line("mp1\t7\n"), None, "missing fields");
        assert_eq!(parse_line(""), None);
        assert_eq!(parse_line("mp1\t7\tNotification\tidle_prompt\n"), None);
        assert_eq!(parse_line("mp1\t7\tPreToolUse\tBash\n"), None);
        assert_eq!(parse_line("mp1\t7\tPostToolUse\t\n"), None);
        assert!(parse_line("mp1\t7\tNotification\telicitation_dialog\n").is_some());
        assert!(parse_line("mp1\t7\tStop\t\n").is_some());
    }

    #[test]
    fn detail_sanitized() {
        let line = format_line(1, "StopFailure", Some("a\tb\nc\x1bd"));
        assert_eq!(line, "mp1\t1\tStopFailure\tabcd\n");
        let long = "é".repeat(150);
        let line = format_line(u64::MAX, &"E".repeat(100), Some(&long));
        let detail = line.trim_end().rsplit('\t').next().unwrap();
        assert!(
            detail.len() <= 128 && detail.len() >= 126,
            "{}",
            detail.len()
        );
        assert!(detail.chars().all(|c| c == 'é'), "cut on a boundary");
        assert!(line.len() < 256, "{}", line.len());
        assert_eq!(line.matches('\t').count(), 3);
    }

    #[test]
    fn json_str_field_cases() {
        let f = json_str_field;
        assert_eq!(f(r#"{"a":"x"}"#, "a").as_deref(), Some("x"));
        assert_eq!(f(r#"{"a" :  "x y"}"#, "a").as_deref(), Some("x y"));
        assert_eq!(f("{\"a\"\n:\t\"x\"}", "a").as_deref(), Some("x"));
        assert_eq!(
            f(r#"{"a":"say \"hi\" \\ ok"}"#, "a").as_deref(),
            Some(r#"say "hi" \ ok"#)
        );
        assert_eq!(f(r#"{"b":"x"}"#, "a"), None);
        assert_eq!(f(r#"{"a":"1","a":"2"}"#, "a").as_deref(), Some("1"));
        assert_eq!(f(r#"{"a":1}"#, "a"), None, "not a string");
        assert_eq!(
            f(r#"{"prompt":"what is \"agent_id\": \"x\"?"}"#, "agent_id"),
            None
        );
        assert_eq!(
            f(
                r#"{"session_id":"s","agent_id":"a1","prompt":"x"}"#,
                "agent_id"
            )
            .as_deref(),
            Some("a1")
        );
        let long = format!(r#"{{"a":"{}"}}"#, "x".repeat(300));
        assert_eq!(f(&long, "a").map(|s| s.len()), Some(128));
    }

    #[test]
    fn settings_json_exact() {
        let json =
            settings_json(Path::new("/a b/it's/meat-proxy"), Path::new("/t/s.sock"), 3).unwrap();
        let c = |e: &str| {
            format!(
                r#"'/a b/it'\\''s/meat-proxy' --hook '/t/s.sock' 3 {e} >/dev/null 2>&1 || true"#
            )
        };
        let h = |e: &str| format!(r#"{{"type":"command","command":"{}","timeout":5}}"#, c(e));
        let expected = format!(
            concat!(
                r#"{{"hooks":{{"#,
                r#""SessionStart":[{{"hooks":[{}]}}],"#,
                r#""UserPromptSubmit":[{{"hooks":[{}]}}],"#,
                r#""PermissionRequest":[{{"hooks":[{}]}}],"#,
                r#""PreToolUse":[{{"matcher":"AskUserQuestion","hooks":[{}]}}],"#,
                r#""Notification":[{{"matcher":"elicitation_dialog|elicitation_url_dialog","hooks":[{}]}}],"#,
                r#""Stop":[{{"hooks":[{}]}}],"#,
                r#""StopFailure":[{{"hooks":[{}]}}]"#,
                r#"}}}}"#
            ),
            h("SessionStart"),
            h("UserPromptSubmit"),
            h("PermissionRequest"),
            h("PreToolUse"),
            h("Notification"),
            h("Stop"),
            h("StopFailure"),
        );
        assert_eq!(json, expected);
        assert_eq!(json_string("a\"\\\x01"), r#""a\"\\\u0001""#);
    }

    #[cfg(unix)]
    #[test]
    fn settings_json_needs_utf8_paths() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let bad = Path::new(OsStr::from_bytes(b"/x\xff"));
        assert_eq!(settings_json(bad, Path::new("/s"), 1), None);
        assert_eq!(settings_json(Path::new("/e"), bad, 1), None);
    }

    #[cfg(unix)]
    #[test]
    fn hook_command_runs_under_sh() {
        use crate::testutil::TempDir;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let tmp = TempDir::new("hookcmd");
        let dir = tmp.path().join("it's dir");
        std::fs::create_dir(&dir).unwrap();
        let src = tmp.path().join("fake.src");
        std::fs::write(
            &src,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/args\"\necho out\necho err >&2\nexit 3\n",
        )
        .unwrap();
        // Copied by another process: a file this one wrote could still be
        // open in a child forked meanwhile, and fail to run (ETXTBSY).
        let exe = dir.join("fake");
        assert!(
            Command::new("cp")
                .arg(&src)
                .arg(&exe)
                .status()
                .unwrap()
                .success()
        );
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let run = |exe: &Path| {
            Command::new("sh")
                .arg("-c")
                .arg(hook_command(exe, Path::new("/t/s.sock"), 3, "Stop"))
                .output()
                .unwrap()
        };
        let out = run(&exe);
        assert!(out.status.success());
        assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(dir.join("args")).unwrap(),
            "--hook\n/t/s.sock\n3\nStop\n"
        );

        let out = run(&tmp.path().join("missing"));
        assert!(out.status.success());
        assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
    }

    #[test]
    fn hooks_enabled_values() {
        for v in [None, Some(""), Some("on"), Some("ON"), Some("1")] {
            assert_eq!(hooks_enabled(v), Ok(true), "{v:?}");
        }
        for v in ["off", "Off", "0", "none", " off "] {
            assert_eq!(hooks_enabled(Some(v)), Ok(false), "{v}");
        }
        let err = hooks_enabled(Some("nope")).unwrap_err();
        assert!(err.contains("MEAT_PROXY_HOOKS=\"nope\""), "{err}");
    }

    #[test]
    fn socket_dir_names() {
        assert_eq!(socket_dir_pid("meat-proxy-123-456"), Some(123));
        assert_eq!(socket_dir_pid("meat-proxy-test-x-1-2"), None);
        assert_eq!(socket_dir_pid("meat-proxy-+1-2"), None);
        assert_eq!(socket_dir_pid("meat-proxy-1-"), None);
        assert_eq!(socket_dir_pid("other-1-2"), None);
    }

    #[cfg(unix)]
    #[test]
    fn sweep_removes_dead_processes_dirs() {
        use crate::testutil::TempDir;
        let tmp = TempDir::new("sweep");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let make = |name: String| {
            let dir = tmp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("hooks.sock"), "").unwrap();
            dir
        };
        let gone = make(format!("meat-proxy-{dead}-1"));
        let live = make(format!("meat-proxy-{}-2", std::process::id()));
        let other = make("meat-proxy-test-3".into());
        sweep(tmp.path());
        assert!(!gone.exists(), "dead pid's directory removed");
        assert!(
            live.join("hooks.sock").exists(),
            "a live process keeps its own"
        );
        assert!(other.exists());
    }

    #[cfg(unix)]
    #[test]
    fn server_receives_datagram() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixDatagram;
        let (tx, rx) = std::sync::mpsc::channel();
        let server = HookServer::start(tx).unwrap();
        let dir = server.dir.clone();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        let client = UnixDatagram::unbound().unwrap();
        client.send_to(b"junk", server.path()).unwrap();
        client
            .send_to(format_line(5, "Stop", None).as_bytes(), server.path())
            .unwrap();
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(AppEvent::Hook(ev)) => assert_eq!(
                ev,
                HookEvent {
                    session: 5,
                    kind: HookKind::Stop,
                    detail: String::new(),
                }
            ),
            _ => panic!("no hook event"),
        }
        drop(server);
        assert!(!dir.exists());
    }
}

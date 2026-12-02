//! Desktop notifications through the outer terminal (OSC 777, OSC 9 or a
//! plain BEL), for sessions the user isn't looking at.
//!
//! Notes wait in a `Notifier` until they are due; the app then judges each
//! one against the session as it is by then, so a note that no longer
//! holds (the turn went on, the question was answered) is dropped.

use crate::pane::SessionId;
use std::time::{Duration, Instant};

/// How notifications reach the outer terminal (`MEAT_PROXY_NOTIFY`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Off,
    /// `OSC 777;notify;title;body` (Ghostty, and others).
    Osc777,
    /// `OSC 9;text` (iTerm2).
    Osc9,
    /// A plain BEL.
    Bell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Done,
    NeedsYou,
    Error,
}

/// A notification about one session.
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub session: SessionId,
    pub kind: Kind,
    /// The worktree's name.
    pub name: String,
    /// Its repository's name.
    pub repo: Option<String>,
    /// The tool asking permission (NeedsYou) or the error kind (Error).
    pub detail: Option<String>,
}

/// What to do with a due note.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Send,
    /// Look again after `HOLD`.
    Wait,
    Drop,
}

/// How long a "needs you" note waits before it's judged, and how long a
/// waiting note waits for another look. It must exceed `pane::ASK_GRACE`,
/// so a "needs you" that busy frames overrule is dropped before it's sent.
pub const HOLD: Duration = Duration::from_millis(400);

pub struct Notifier {
    pub method: Method,
    /// Notes not yet sent, each with when it's due; at most one per session.
    pending: Vec<(Note, Instant)>,
}

impl Notifier {
    pub fn new(method: Method) -> Self {
        Notifier {
            method,
            pending: vec![],
        }
    }

    /// Queue `note`, replacing the session's pending one.
    pub fn push(&mut self, note: Note, due: Instant) {
        if self.method == Method::Off {
            return;
        }
        self.cancel(note.session);
        self.pending.push((note, due));
    }

    pub fn cancel(&mut self, id: SessionId) {
        self.pending.retain(|(n, _)| n.session != id);
    }

    /// Due notes judged by `verdict`: Send → returned; Wait → due again
    /// at `now + HOLD`; Drop → removed. With `Method::Off` it clears
    /// everything and returns nothing.
    pub fn take(&mut self, now: Instant, mut verdict: impl FnMut(&Note) -> Verdict) -> Vec<Note> {
        if self.method == Method::Off {
            self.pending.clear();
            return vec![];
        }
        let mut out = vec![];
        let mut keep = vec![];
        for (note, due) in std::mem::take(&mut self.pending) {
            if due > now {
                keep.push((note, due));
                continue;
            }
            match verdict(&note) {
                Verdict::Send => out.push(note),
                Verdict::Wait => keep.push((note, now + HOLD)),
                Verdict::Drop => {}
            }
        }
        self.pending = keep;
        out
    }

    /// When the next pending note is due.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.iter().map(|&(_, due)| due).min()
    }
}

/// Parse a `MEAT_PROXY_NOTIFY` value (case-insensitive). `auto` (also
/// empty or unset) means OSC 9 in iTerm2 and OSC 777 elsewhere.
pub fn parse_method(value: Option<&str>, term_program: Option<&str>) -> Result<Method, String> {
    let lower = value.unwrap_or("").trim().to_lowercase();
    match lower.as_str() {
        "" | "auto" if term_program == Some("iTerm.app") => Ok(Method::Osc9),
        "" | "auto" => Ok(Method::Osc777),
        "off" | "0" | "none" => Ok(Method::Off),
        "osc777" => Ok(Method::Osc777),
        "osc9" => Ok(Method::Osc9),
        "bell" => Ok(Method::Bell),
        _ => Err(format!(
            "MEAT_PROXY_NOTIFY={:?} isn't supported (use off, osc777, osc9 or bell); using auto",
            value.unwrap_or("")
        )),
    }
}

/// The method from `MEAT_PROXY_NOTIFY`, with a note for the status line if
/// the value was invalid (auto is used then).
pub fn method_from_env() -> (Method, Option<String>) {
    let value = std::env::var("MEAT_PROXY_NOTIFY").ok();
    let term = std::env::var("TERM_PROGRAM").ok();
    match parse_method(value.as_deref(), term.as_deref()) {
        Ok(m) => (m, None),
        Err(e) => (
            parse_method(None, term.as_deref()).unwrap_or(Method::Osc777),
            Some(e),
        ),
    }
}

/// Text safe inside an OSC sequence: no C0, DEL or C1 controls (so no ESC
/// or BEL), and `;` made `,` (it separates OSC 777's fields, and `9;4;…`
/// would read as a progress report). Trimmed and cut to `max_chars`.
pub fn sanitize(s: &str, max_chars: usize) -> String {
    let clean: String = s
        .chars()
        .filter(|&c| !(c <= '\u{1f}' || ('\u{7f}'..='\u{9f}').contains(&c)))
        .map(|c| if c == ';' { ',' } else { c })
        .collect();
    let clean = clean.trim();
    if clean.chars().count() <= max_chars {
        return clean.to_string();
    }
    let mut out: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

const TITLE_MAX: usize = 60;
const BODY_MAX: usize = 200;

fn title(note: &Note) -> String {
    sanitize(&format!("Claude · {}", note.name), TITLE_MAX)
}

fn body(note: &Note) -> String {
    let mut body = match (note.kind, &note.detail) {
        (Kind::Done, _) => "Finished its turn".to_string(),
        (Kind::NeedsYou, Some(tool)) => format!("Needs you: permission for {tool}"),
        (Kind::NeedsYou, None) => "Needs you".to_string(),
        (Kind::Error, Some(kind)) => format!("Turn ended on an error ({})", kind.replace('_', " ")),
        (Kind::Error, None) => "Turn ended on an error".to_string(),
    };
    if let Some(repo) = &note.repo
        && *repo != note.name
    {
        body.push_str(" · ");
        body.push_str(repo);
    }
    sanitize(&body, BODY_MAX)
}

/// The bytes that show `note` in the outer terminal. BEL ends each OSC,
/// as for OSC 52.
pub fn encode(method: Method, note: &Note) -> Option<Vec<u8>> {
    match method {
        Method::Off => None,
        Method::Osc777 => {
            Some(format!("\x1b]777;notify;{};{}\x07", title(note), body(note)).into_bytes())
        }
        Method::Osc9 => Some(format!("\x1b]9;{}: {}\x07", title(note), body(note)).into_bytes()),
        Method::Bell => Some(b"\x07".to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(session: SessionId, kind: Kind) -> Note {
        Note {
            session,
            kind,
            name: "fix-login".into(),
            repo: Some("my-app".into()),
            detail: None,
        }
    }

    #[test]
    fn sanitize_strips_controls_and_semicolons() {
        assert_eq!(sanitize("a\x1b]9;x\x07b\u{9b}c;d\x7f", 60), "a]9,xbc,d");
        let long = sanitize(&"é".repeat(70), 60);
        assert_eq!(long.chars().count(), 60);
        assert!(long.ends_with('…'));
        assert!(long.starts_with("éé"));
        assert_eq!(sanitize("  ok  ", 60), "ok");
    }

    #[test]
    fn encode_exact_bytes() {
        let done = note(1, Kind::Done);
        assert_eq!(
            encode(Method::Osc777, &done).unwrap(),
            "\x1b]777;notify;Claude · fix-login;Finished its turn · my-app\x07".as_bytes()
        );
        assert_eq!(
            encode(Method::Osc9, &done).unwrap(),
            "\x1b]9;Claude · fix-login: Finished its turn · my-app\x07".as_bytes()
        );
        assert_eq!(encode(Method::Bell, &done).unwrap(), b"\x07");
        assert_eq!(encode(Method::Off, &done), None);

        let error = Note {
            repo: Some("fix-login".into()),
            detail: Some("rate_limit".into()),
            ..note(1, Kind::Error)
        };
        assert_eq!(
            encode(Method::Osc777, &error).unwrap(),
            "\x1b]777;notify;Claude · fix-login;Turn ended on an error (rate limit)\x07".as_bytes(),
            "same repo name left out"
        );
        let ask = Note {
            detail: Some("Bash".into()),
            ..note(1, Kind::NeedsYou)
        };
        assert_eq!(
            encode(Method::Osc9, &ask).unwrap(),
            "\x1b]9;Claude · fix-login: Needs you: permission for Bash · my-app\x07".as_bytes()
        );
    }

    #[test]
    fn parse_method_values() {
        for v in ["off", "0", "none"] {
            assert_eq!(parse_method(Some(v), None), Ok(Method::Off), "{v}");
        }
        assert_eq!(parse_method(Some("OSC9"), None), Ok(Method::Osc9));
        assert_eq!(parse_method(Some("osc777"), None), Ok(Method::Osc777));
        assert_eq!(parse_method(Some("bell"), None), Ok(Method::Bell));
        assert_eq!(
            parse_method(Some("auto"), Some("iTerm.app")),
            Ok(Method::Osc9)
        );
        assert_eq!(
            parse_method(Some("auto"), Some("ghostty")),
            Ok(Method::Osc777)
        );
        assert_eq!(parse_method(Some(""), Some("iTerm.app")), Ok(Method::Osc9));
        assert_eq!(parse_method(None, None), Ok(Method::Osc777));
        let err = parse_method(Some("xyz"), None).unwrap_err();
        assert!(err.contains("MEAT_PROXY_NOTIFY=\"xyz\""), "{err}");
    }

    #[test]
    fn push_replaces_same_session() {
        let mut n = Notifier::new(Method::Osc777);
        let t = Instant::now();
        n.push(note(1, Kind::NeedsYou), t + HOLD);
        n.push(note(2, Kind::Done), t + HOLD * 2);
        n.push(note(1, Kind::Done), t);
        assert_eq!(n.next_deadline(), Some(t));
        let sent = n.take(t + HOLD * 2, |_| Verdict::Send);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], note(2, Kind::Done));
        assert_eq!(sent[1], note(1, Kind::Done));
    }

    #[test]
    fn cancel_removes() {
        let mut n = Notifier::new(Method::Osc777);
        let t = Instant::now();
        n.push(note(1, Kind::Done), t);
        n.push(note(2, Kind::Done), t + HOLD);
        n.cancel(1);
        assert_eq!(n.next_deadline(), Some(t + HOLD));
        n.cancel(2);
        assert_eq!(n.next_deadline(), None);
        assert!(n.take(t + HOLD, |_| Verdict::Send).is_empty());
    }

    #[test]
    fn take_verdicts() {
        let mut n = Notifier::new(Method::Osc777);
        let t = Instant::now();
        n.push(note(1, Kind::Done), t + HOLD);
        assert!(
            n.take(t, |_| panic!("judged before due")).is_empty(),
            "not due yet"
        );
        assert_eq!(
            n.take(t + HOLD, |_| Verdict::Send),
            vec![note(1, Kind::Done)]
        );
        assert_eq!(n.next_deadline(), None);

        n.push(note(1, Kind::Done), t);
        assert!(n.take(t, |_| Verdict::Wait).is_empty());
        assert_eq!(n.next_deadline(), Some(t + HOLD), "kept");
        assert!(n.take(t + HOLD, |_| Verdict::Drop).is_empty());
        assert_eq!(n.next_deadline(), None, "dropped");
    }

    #[test]
    fn off_clears() {
        let mut n = Notifier::new(Method::Osc777);
        let t = Instant::now();
        n.push(note(1, Kind::Done), t);
        n.method = Method::Off;
        assert!(n.take(t, |_| Verdict::Send).is_empty());
        assert_eq!(n.next_deadline(), None);
        n.push(note(1, Kind::Done), t);
        assert_eq!(n.next_deadline(), None, "nothing queued while off");
    }

    #[test]
    fn hold_exceeds_ask_grace() {
        assert!(HOLD > crate::pane::ASK_GRACE);
    }
}

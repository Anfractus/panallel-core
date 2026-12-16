//! Program status: what the programs in a terminal say they are doing.
//!
//! A program writes `ESC ] 7501 ; key=value:key=value ESC \` (OSC 7501, the
//! Program Status Protocol). Each report replaces one record of its terminal.
//! Records have ids that form a tree (`build`, `build/test`); the record
//! without an id is the root. The server keeps the records and serves them
//! through the API, and never reads meaning into their text.
//!
//! Everything in a report is untrusted: a report that breaks a limit, does not
//! decode or carries control characters changes nothing.

use std::collections::BTreeMap;

use crate::protocol::{BlockedKind, ProgramState, ProgramStatus};

/// Longest report, from ESC to its terminator.
const MAX_SEQUENCE: usize = 4096;
const MAX_KEY: usize = 16;
const MAX_MSG_ENCODED: usize = 2732;
const MAX_MSG: usize = 2048;
const MAX_TITLE_ENCODED: usize = 256;
const MAX_TITLE: usize = 192;
const MAX_APP: usize = 32;
const MAX_ID: usize = 128;
const MAX_SEGMENT: usize = 32;
const MAX_DEPTH: usize = 8;
/// Records kept per terminal; the least recently updated one makes room.
pub const MAX_RECORDS: usize = 256;

#[derive(Debug, Default)]
pub struct StatusBook {
    /// Keyed by id; the root record has the empty id.
    records: BTreeMap<String, Record>,
    /// Counts updates, to find the least recently updated record.
    clock: u64,
}

#[derive(Debug, Clone)]
struct Record {
    /// `app` is the record's own; children inherit it when listed.
    status: ProgramStatus,
    updated: u64,
}

enum Report {
    Set { id: String, status: ProgramStatus },
    Clear { id: String },
}

impl StatusBook {
    /// Applies one report: the text after `7501;` and the length of the whole
    /// sequence. `now` is in milliseconds since the Unix epoch. Returns whether
    /// anything a client can see changed.
    pub fn apply(&mut self, body: &[u8], len: usize, now: u64) -> bool {
        match parse(body, len, now) {
            None => false,
            Some(Report::Clear { id }) => self.remove_tree(&id),
            Some(Report::Set { id, mut status }) => {
                self.clock += 1;
                let old = self.records.get(&id).map(|r| r.status.clone());
                if let Some(old) = &old
                    && old.state == status.state
                {
                    status.since = old.since;
                }
                if old.is_none() && self.records.len() >= MAX_RECORDS {
                    let oldest = self
                        .records
                        .iter()
                        .min_by_key(|(_, r)| r.updated)
                        .map(|(id, _)| id.clone());
                    if let Some(oldest) = oldest {
                        self.records.remove(&oldest);
                    }
                }
                let changed = old.as_ref() != Some(&status);
                self.records.insert(
                    id,
                    Record {
                        status,
                        updated: self.clock,
                    },
                );
                changed
            }
        }
    }

    /// The program ended, or the shell started a new prompt: whatever was
    /// still working or waiting on the user is over.
    pub fn end_activity(&mut self) -> bool {
        let before = self.records.len();
        self.records.retain(|_, r| {
            !matches!(
                r.status.state,
                ProgramState::Working | ProgramState::Blocked
            )
        });
        self.records.len() != before
    }

    /// A full reset of the terminal removes every record.
    pub fn reset(&mut self) -> bool {
        let changed = !self.records.is_empty();
        self.records.clear();
        changed
    }

    /// Every record, parents before their children, each with the `app` it
    /// has or inherits.
    pub fn list(&self) -> Vec<ProgramStatus> {
        self.records
            .iter()
            .map(|(id, record)| {
                let mut status = record.status.clone();
                if status.app.is_none() {
                    status.app = ancestors(id)
                        .find_map(|parent| self.records.get(parent)?.status.app.clone());
                }
                status
            })
            .collect()
    }

    /// Removes the record `id` and every record below it; the empty id
    /// removes them all.
    fn remove_tree(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return self.reset();
        }
        let before = self.records.len();
        self.records
            .retain(|key, _| key != id && !is_below(key, id));
        self.records.len() != before
    }
}

fn is_below(key: &str, parent: &str) -> bool {
    key.len() > parent.len() && key.starts_with(parent) && key.as_bytes()[parent.len()] == b'/'
}

/// The ids above `id`, nearest first, ending with the root's empty id.
fn ancestors(id: &str) -> impl Iterator<Item = &str> {
    let mut rest = (!id.is_empty()).then_some(id);
    std::iter::from_fn(move || {
        let current = rest?;
        let parent = current.rfind('/').map_or("", |at| &current[..at]);
        rest = (!parent.is_empty()).then_some(parent);
        Some(parent)
    })
}

fn parse(body: &[u8], len: usize, now: u64) -> Option<Report> {
    if len > MAX_SEQUENCE {
        return None;
    }
    // Malformed pairs are skipped; for a repeated key the last one counts.
    let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
    for pair in body.split(|&b| b == b':') {
        let Some((key, value)) = std::str::from_utf8(pair)
            .ok()
            .and_then(|p| p.split_once('='))
        else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_lowercase()) {
            continue;
        }
        if key.len() > MAX_KEY {
            return None;
        }
        if !value.bytes().all(is_value_byte) {
            continue;
        }
        fields.insert(key, value);
    }

    // Check every limit before deciding anything.
    let id = match fields.get("id") {
        None => String::new(),
        Some(id) if is_valid_id(id) => (*id).to_owned(),
        Some(_) => return None,
    };
    let msg = text(fields.get("msg"), MAX_MSG_ENCODED, MAX_MSG)?;
    let title = text(fields.get("title"), MAX_TITLE_ENCODED, MAX_TITLE)?;
    let app = match fields.get("app") {
        Some(app) if app.len() > MAX_APP => return None,
        Some(app) if !app.is_empty() && app.bytes().all(is_name_byte) => Some((*app).to_owned()),
        _ => None,
    };
    let state = match *fields.get("state")? {
        "idle" => ProgramState::Idle,
        "working" => ProgramState::Working,
        "done" => ProgramState::Done,
        "blocked" => ProgramState::Blocked,
        "error" => ProgramState::Error,
        "clear" => return Some(Report::Clear { id }),
        // A state from a later revision must not be taken for another one.
        _ => return None,
    };
    let kind = match (state, fields.get("kind").copied()) {
        (ProgramState::Blocked, Some("permission")) => Some(BlockedKind::Permission),
        (ProgramState::Blocked, Some("question")) => Some(BlockedKind::Question),
        (ProgramState::Blocked, Some("auth")) => Some(BlockedKind::Auth),
        _ => None,
    };
    let progress = match state {
        ProgramState::Working | ProgramState::Blocked => fields
            .get("progress")
            .filter(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|p| p.parse::<u8>().ok())
            .filter(|p| *p <= 100),
        _ => None,
    };
    Some(Report::Set {
        status: ProgramStatus {
            id: (!id.is_empty()).then(|| id.clone()),
            state,
            kind,
            progress,
            app,
            title,
            msg,
            since: now,
        },
        id,
    })
}

/// Decodes a base64 text field. `Some(None)` when absent; `None` when the
/// report must be dropped.
fn text(value: Option<&&str>, max_encoded: usize, max: usize) -> Option<Option<String>> {
    let Some(value) = value else {
        return Some(None);
    };
    if value.len() > max_encoded {
        return None;
    }
    let bytes = decode_base64(value)?;
    if bytes.len() > max {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    if text.chars().any(char::is_control) {
        return None;
    }
    Some(Some(text))
}

fn is_value_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-')
}

fn is_valid_id(id: &str) -> bool {
    id.len() <= MAX_ID
        && id.split('/').count() <= MAX_DEPTH
        && id
            .split('/')
            .all(|s| !s.is_empty() && s.len() <= MAX_SEGMENT && s.bytes().all(is_name_byte))
}

/// Standard base64. Padding may be left out; when present it must be right.
pub fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let data = text.trim_end_matches('=');
    let padding = text.len() - data.len();
    if padding > 2 || data.len() % 4 == 1 || (padding > 0 && !text.len().is_multiple_of(4)) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for b in data.bytes() {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(text: &str) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in text.as_bytes().chunks(3) {
            let n = chunk.iter().fold(0u32, |acc, &b| (acc << 8) | u32::from(b))
                << (8 * (3 - chunk.len()));
            for i in 0..=chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            }
        }
        out
    }

    fn apply(book: &mut StatusBook, body: &str) -> bool {
        book.apply(body.as_bytes(), body.len() + 9, 1000)
    }

    #[test]
    fn base64_decodes_with_or_without_padding() {
        assert_eq!(decode_base64("aGk").unwrap(), b"hi");
        assert_eq!(decode_base64("aGk=").unwrap(), b"hi");
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(
            decode_base64(&b64("ğüşİ 🙂")).unwrap(),
            "ğüşİ 🙂".as_bytes()
        );
        assert!(decode_base64("aGk==").is_none());
        assert!(decode_base64("a").is_none());
        assert!(decode_base64("a*b=").is_none());
    }

    #[test]
    fn a_report_becomes_the_root_record() {
        let mut book = StatusBook::default();
        let body = format!(
            "state=working:app=brew:progress=40:msg={}",
            b64("Installing updates")
        );
        assert!(apply(&mut book, &body));
        let list = book.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, None);
        assert_eq!(list[0].state, ProgramState::Working);
        assert_eq!(list[0].progress, Some(40));
        assert_eq!(list[0].app.as_deref(), Some("brew"));
        assert_eq!(list[0].msg.as_deref(), Some("Installing updates"));
        assert_eq!(list[0].since, 1000);
        // The same report again changes nothing.
        assert!(!apply(&mut book, &body));
        // Each report replaces the whole record.
        assert!(apply(&mut book, "state=done"));
        let list = book.list();
        assert_eq!(
            (list[0].state, list[0].app.as_ref()),
            (ProgramState::Done, None)
        );
    }

    #[test]
    fn fields_only_count_where_they_mean_something() {
        let mut book = StatusBook::default();
        apply(&mut book, "state=done:kind=auth:progress=5");
        let r = &book.list()[0];
        assert_eq!((r.kind, r.progress), (None, None));
        apply(&mut book, "state=blocked:kind=auth:progress=101");
        let r = &book.list()[0];
        assert_eq!((r.kind, r.progress), (Some(BlockedKind::Auth), None));
        apply(&mut book, "state=blocked:kind=later:progress=+5");
        let r = &book.list()[0];
        assert_eq!((r.kind, r.progress), (None, None));
    }

    #[test]
    fn bad_reports_change_nothing() {
        let mut book = StatusBook::default();
        apply(&mut book, "state=idle");
        for body in [
            "state=sleeping",
            "msg=aGk",
            "state=working:id=a//b",
            "state=working:id=",
            // Allowed characters, but not base64.
            "state=working:msg=a,bc",
            // A newline in the message.
            &format!("state=working:msg={}", b64("a\nb")),
            &format!("state=working:title={}", b64(&"x".repeat(MAX_TITLE + 1))),
            &format!("state=working:app={}", "a".repeat(MAX_APP + 1)),
            &format!("state=working:{}=x", "k".repeat(MAX_KEY + 1)),
        ] {
            assert!(!apply(&mut book, body), "{body}");
        }
        assert!(!book.apply(b"state=working", MAX_SEQUENCE + 1, 0));
        assert_eq!(book.list()[0].state, ProgramState::Idle);
    }

    #[test]
    fn malformed_pairs_are_skipped() {
        let mut book = StatusBook::default();
        assert!(apply(
            &mut book,
            " state = working :junk:Bad=1:x=a;b:app=bad!name:state=error"
        ));
        let r = &book.list()[0];
        assert_eq!((r.state, r.app.as_ref()), (ProgramState::Error, None));
    }

    #[test]
    fn records_form_a_tree() {
        let mut book = StatusBook::default();
        apply(&mut book, "state=working:app=deploy");
        apply(&mut book, "state=working:id=us-east:progress=40");
        apply(&mut book, "state=blocked:id=eu-west:kind=permission");
        apply(&mut book, "state=working:id=eu-west/db:app=psql");
        let list = book.list();
        let ids: Vec<_> = list.iter().map(|r| r.id.as_deref()).collect();
        assert_eq!(
            ids,
            [None, Some("eu-west"), Some("eu-west/db"), Some("us-east")]
        );
        let apps: Vec<_> = list.iter().map(|r| r.app.as_deref()).collect();
        assert_eq!(
            apps,
            [Some("deploy"), Some("deploy"), Some("psql"), Some("deploy")]
        );
        // Clearing a record clears what is below it.
        assert!(apply(&mut book, "state=clear:id=eu-west"));
        assert_eq!(book.list().len(), 2);
        // `eu` is not a parent of `eu-west`.
        apply(&mut book, "state=done:id=eu-west");
        assert!(!apply(&mut book, "state=clear:id=eu"));
        // Clearing without an id clears everything.
        assert!(apply(&mut book, "state=clear"));
        assert!(book.list().is_empty());
    }

    #[test]
    fn activity_ends_with_the_program_or_the_prompt() {
        let mut book = StatusBook::default();
        apply(&mut book, "state=working");
        apply(&mut book, "state=blocked:id=a");
        apply(&mut book, "state=done:id=b");
        apply(&mut book, "state=error:id=c");
        apply(&mut book, "state=idle:id=d");
        assert!(book.end_activity());
        let ids: Vec<_> = book.list().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, [Some("b".into()), Some("c".into()), Some("d".into())]);
        assert!(!book.end_activity());
        assert!(book.reset());
        assert!(book.list().is_empty());
    }

    #[test]
    fn since_stays_while_the_state_does() {
        let mut book = StatusBook::default();
        book.apply(b"state=working:progress=10", 30, 1000);
        book.apply(b"state=working:progress=20", 30, 2000);
        assert_eq!(book.list()[0].since, 1000);
        book.apply(b"state=done", 20, 3000);
        assert_eq!(book.list()[0].since, 3000);
    }

    #[test]
    fn the_oldest_record_makes_room() {
        let mut book = StatusBook::default();
        for i in 0..MAX_RECORDS {
            apply(&mut book, &format!("state=working:id=r{i}"));
        }
        apply(&mut book, "state=done:id=r0");
        apply(&mut book, "state=working:id=new");
        let list = book.list();
        assert_eq!(list.len(), MAX_RECORDS);
        assert!(list.iter().any(|r| r.id.as_deref() == Some("r0")));
        assert!(!list.iter().any(|r| r.id.as_deref() == Some("r1")));
    }
}

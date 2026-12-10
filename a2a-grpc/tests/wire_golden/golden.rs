// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Golden files: normalise volatile values, compare, and print a line diff.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::PathBuf;

use serde_json::Value;

/// Set to rewrite the snapshots instead of comparing against them.
const UPDATE_VAR: &str = "A2A_UPDATE_GOLDEN";

/// Timestamps in this year come from the fixtures and are kept verbatim.
const FIXTURE_YEAR: &str = "2001";

/// The snapshots of one transport. Shared by `&` so flow helpers can hold it.
pub struct Golden {
    transport: &'static str,
    seen: RefCell<BTreeSet<String>>,
    problems: RefCell<Vec<String>>,
}

impl Golden {
    pub fn new(transport: &'static str) -> Self {
        Golden {
            transport,
            seen: RefCell::default(),
            problems: RefCell::default(),
        }
    }

    fn dir(&self) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("wire_golden")
            .join("snapshots")
            .join(self.transport)
    }

    pub fn check(&self, name: &str, exchange: &str) {
        let new = self.seen.borrow_mut().insert(name.to_owned());
        assert!(new, "duplicate snapshot {name}");
        let actual = normalise(exchange);
        let path = self.dir().join(format!("{name}.txt"));
        // Tolerate a CRLF checkout; the files are written with LF.
        let expected = fs::read_to_string(&path)
            .ok()
            .map(|s| s.replace("\r\n", "\n"));
        if expected.as_deref() == Some(actual.as_str()) {
            return;
        }
        if std::env::var_os(UPDATE_VAR).is_some() {
            fs::create_dir_all(self.dir()).unwrap();
            fs::write(&path, &actual).unwrap();
            return;
        }
        self.problems.borrow_mut().push(match expected {
            None => format!("{}: no snapshot", path.display()),
            Some(expected) => format!("{}:\n{}", path.display(), diff(&expected, &actual)),
        });
    }

    /// Fails on any mismatch, and on snapshot files no flow produced.
    pub fn finish(self) {
        let update = std::env::var_os(UPDATE_VAR).is_some();
        let seen = self.seen.borrow();
        let mut problems = self.problems.borrow_mut();
        for entry in fs::read_dir(self.dir()).into_iter().flatten().flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            match file.strip_suffix(".txt") {
                Some(name) if !seen.contains(name) && update => {
                    fs::remove_file(entry.path()).unwrap()
                }
                Some(name) if !seen.contains(name) => {
                    problems.push(format!("{}: stale snapshot", entry.path().display()))
                }
                _ => {}
            }
        }
        assert!(
            problems.is_empty(),
            "{} {} wire snapshot(s) differ from the 1.0 golden corpus. \
             If the change is intended, rerun with {UPDATE_VAR}=1 and commit the files.\n\n{}",
            problems.len(),
            self.transport,
            problems.join("\n\n")
        );
    }
}

/// Replaces server-generated UUIDs with `<uuid-N>`, in order of first
/// appearance, and server clock readings with `<timestamp>`.
pub fn normalise(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut ids: HashMap<&str, usize> = HashMap::new();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(len) = uuid_at(bytes, i) {
            let next = ids.len() + 1;
            let n = *ids.entry(&text[i..i + len]).or_insert(next);
            out.push_str(&format!("<uuid-{n}>"));
            i += len;
        } else if let Some(len) = timestamp_at(bytes, i) {
            if text[i..].starts_with(FIXTURE_YEAR) {
                out.push_str(&text[i..i + len]);
            } else {
                out.push_str("<timestamp>");
            }
            i += len;
        } else {
            let c = text[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

fn uuid_at(b: &[u8], i: usize) -> Option<usize> {
    const LEN: usize = 36;
    if (i > 0 && b[i - 1].is_ascii_alphanumeric()) || b.len() < i + LEN {
        return None;
    }
    let ok = b[i..i + LEN].iter().enumerate().all(|(k, c)| match k {
        8 | 13 | 18 | 23 => *c == b'-',
        _ => c.is_ascii_hexdigit(),
    });
    let ends = b.get(i + LEN).is_none_or(|c| !c.is_ascii_alphanumeric());
    (ok && ends).then_some(LEN)
}

/// An RFC 3339 timestamp: `YYYY-MM-DDTHH:MM:SS`, optional fraction, then `Z`
/// or an offset.
fn timestamp_at(b: &[u8], i: usize) -> Option<usize> {
    let shape = b"0000-00-00T00:00:00";
    let head = b.get(i..i + shape.len())?;
    let digit = |c: &u8, s: &u8| {
        if *s == b'0' {
            c.is_ascii_digit()
        } else {
            c == s
        }
    };
    if (i > 0 && b[i - 1].is_ascii_digit()) || !head.iter().zip(shape).all(|(c, s)| digit(c, s)) {
        return None;
    }
    let mut j = i + shape.len();
    if b.get(j) == Some(&b'.') {
        j += 1;
        while b.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
    }
    match b.get(j) {
        Some(b'Z') => Some(j + 1 - i),
        Some(b'+' | b'-') if b.len() >= j + 6 => Some(j + 6 - i),
        _ => None,
    }
}

/// A line diff of `expected` against `actual`, with two lines of context.
fn diff(expected: &str, actual: &str) -> String {
    let a: Vec<&str> = expected.lines().collect();
    let b: Vec<&str> = actual.lines().collect();
    let mut lcs = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut lines = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            lines.push((' ', a[i]));
            (i, j) = (i + 1, j + 1);
        } else if i < a.len() && (j == b.len() || lcs[i + 1][j] >= lcs[i][j + 1]) {
            lines.push(('-', a[i]));
            i += 1;
        } else {
            lines.push(('+', b[j]));
            j += 1;
        }
    }
    let changed: Vec<usize> = (0..lines.len()).filter(|&k| lines[k].0 != ' ').collect();
    let near = |k: usize| changed.iter().any(|&c| c.abs_diff(k) <= 2);
    let mut out = String::from("--- expected\n+++ actual\n");
    let mut skipped = false;
    for (k, (mark, line)) in lines.iter().enumerate() {
        if near(k) {
            out.push_str(&format!("{mark} {line}\n"));
            skipped = false;
        } else if !skipped {
            out.push_str("  ...\n");
            skipped = true;
        }
    }
    out
}

/// Pretty-prints JSON with its keys sorted; other text is returned as is.
/// Field order is not part of JSON, and typed error details serialize from a
/// `HashMap`, so the server's own order is not stable between runs.
pub fn pretty(text: &str) -> String {
    fn sorted(value: Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut fields: Vec<_> = map.into_iter().collect();
                fields.sort_by(|a, b| a.0.cmp(&b.0));
                Value::Object(fields.into_iter().map(|(k, v)| (k, sorted(v))).collect())
            }
            Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
            other => other,
        }
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value) => serde_json::to_string_pretty(&sorted(value)).unwrap(),
        Err(_) => text.to_owned(),
    }
}

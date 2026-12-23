//! Secret redaction, applied by the daemon to everything an agent or person
//! sends into a room (transcripts, tool output, diffs, chat, inbox messages,
//! notes, cards) before it is encrypted and leaves the device. Members are
//! trusted, but transcripts are kept, replayed and shown to spectators, so a
//! leaked key should not live there.
//!
//! The rules follow gitleaks' default rule set (a subset of its highest-value
//! rules, with its generic "key = value" rule gated by entropy).

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};

struct Rule {
    id: &'static str,
    re: Regex,
    /// Capture group holding the secret (0 = the whole match).
    group: usize,
    /// Minimum Shannon entropy (bits per char) of the secret, 0 = none.
    entropy: f64,
}

fn rule(id: &'static str, pattern: &str, group: usize, entropy: f64) -> Option<Rule> {
    // Patterns are constants covered by tests; a bad one is skipped, not fatal.
    Regex::new(pattern).ok().map(|re| Rule { id, re, group, entropy })
}

static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    [
        rule(
            "private-key",
            r"-----BEGIN[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----(?s:.*?)(?:-----END[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----|\z)",
            0,
            0.0,
        ),
        rule("aws-access-key", r"\b(?:A3T[A-Z0-9]|AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16}\b", 0, 0.0),
        rule(
            "aws-secret-key",
            r#"(?i)aws.{0,20}?(?:secret|private)?.{0,20}?key.{0,20}?['"]?\s*[:=]\s*['"]?([A-Za-z0-9/+=]{40})\b"#,
            1,
            3.0,
        ),
        rule("github-token", r"\bgh[pousr]_[A-Za-z0-9]{36,255}\b", 0, 0.0),
        rule("github-fine-grained-token", r"\bgithub_pat_[A-Za-z0-9_]{60,255}\b", 0, 0.0),
        rule("gitlab-token", r"\bglpat-[A-Za-z0-9_-]{20,}\b", 0, 0.0),
        rule("slack-token", r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b", 0, 0.0),
        rule("slack-webhook", r"https://hooks\.slack\.com/services/[A-Za-z0-9+/]{20,}", 0, 0.0),
        rule("stripe-key", r"\b(?:sk|rk)_(?:test|live|prod)_[A-Za-z0-9]{10,99}\b", 0, 0.0),
        rule("anthropic-key", r"\bsk-ant-[A-Za-z0-9_-]{20,}", 0, 0.0),
        rule("openai-key", r"\bsk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,}", 0, 3.0),
        rule("gcp-api-key", r"\bAIza[0-9A-Za-z_-]{35}\b", 0, 0.0),
        rule("npm-token", r"\bnpm_[A-Za-z0-9]{36}\b", 0, 0.0),
        rule("pypi-token", r"\bpypi-AgEIcHlwaS5vcmc[A-Za-z0-9_-]{50,}", 0, 0.0),
        rule("jwt", r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}", 0, 0.0),
        rule("url-password", r"\b[a-zA-Z][a-zA-Z0-9+.-]{1,20}://[^/\s:@]{1,100}:([^/\s:@]{3,200})@", 1, 0.0),
        rule(
            "generic-secret",
            r#"(?i)\b(?:[a-z0-9_.-]*?)(?:api[_.-]?key|secret|token|passw(?:or)?d|pwd|client[_.-]?secret|access[_.-]?key|auth)\b["']?\s*(?:[:=]|:=|=>)\s*["'`]?([^\s"'`,;]{8,200})"#,
            1,
            3.5,
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
});

/// Rules precise enough to keep a whole file back for. The others also match
/// ordinary code (`password = compute()`), sample tokens and CSS classes.
const FILE_RULES: &[&str] = &[
    "aws-access-key",
    "aws-secret-key",
    "github-token",
    "github-fine-grained-token",
    "gitlab-token",
    "slack-token",
    "stripe-key",
    "anthropic-key",
    "gcp-api-key",
    "npm-token",
    "pypi-token",
];

/// A private key with its content, not only the words that start one.
static KEY_BODY: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----(?s:.{0,300}?)[A-Za-z0-9+/]{40}").ok()
});

/// Whether a file with this text holds a private key or an access token.
pub fn holds_secret(s: &str) -> bool {
    KEY_BODY.as_ref().is_some_and(|r| r.is_match(s))
        || RULES.iter().filter(|r| FILE_RULES.contains(&r.id)).any(|r| {
            r.re.captures_iter(s).any(|c| {
                c.get(r.group).is_some_and(|m| {
                    let v = m.as_str();
                    !looks_harmless(v) && entropy(v) >= r.entropy.max(2.5)
                })
            })
        })
}

fn entropy(s: &str) -> f64 {
    let mut counts = [0u32; 256];
    let bytes = s.as_bytes();
    for b in bytes {
        counts[*b as usize] += 1;
    }
    let n = bytes.len() as f64;
    counts
        .iter()
        .filter(|c| **c > 0)
        .map(|c| {
            let p = *c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// Values that look like placeholders, references or code rather than secrets.
fn looks_harmless(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    v.starts_with('$')
        || v.starts_with('<')
        || v.starts_with('{')
        || v.contains("${")
        || v.contains("process.env")
        || v.contains("os.environ")
        || v.contains("env::var")
        || v.contains('(')
        || ["example", "placeholder", "changeme", "your", "xxxx", "redacted", "dummy", "****"]
            .iter()
            .any(|w| l.contains(w))
}

/// Replaces secrets in `s` with `[REDACTED:<rule>]`.
pub fn redact(s: &str) -> Cow<'_, str> {
    let mut out: Cow<'_, str> = Cow::Borrowed(s);
    for r in RULES.iter() {
        if !r.re.is_match(&out) {
            continue;
        }
        let replaced = r.re.replace_all(&out, |c: &Captures<'_>| {
            let whole = c.get(0).map(|m| m.as_str()).unwrap_or_default();
            let Some(secret) = c.get(r.group) else { return whole.to_string() };
            let v = secret.as_str();
            if v.starts_with("[REDACTED") || (r.entropy > 0.0 && (entropy(v) < r.entropy || looks_harmless(v))) {
                return whole.to_string();
            }
            let start = secret.start() - c.get(0).map(|m| m.start()).unwrap_or(0);
            format!("{}[REDACTED:{}]{}", &whole[..start], r.id, &whole[start + v.len()..])
        });
        if let Cow::Owned(s) = replaced
            && s != *out
        {
            out = Cow::Owned(s);
        }
    }
    out
}

/// Redacts a stream (a terminal's output) that arrives in pieces: a secret is
/// found when it follows its name in an earlier piece, when color codes or
/// bytes that are not UTF-8 surround it, and a private key is hidden until it
/// ends however many pieces it takes.
#[derive(Debug, Default)]
pub struct StreamRedactor {
    /// The current line as far as it was handed out already.
    line: Vec<u8>,
    /// The current line started inside a private key.
    in_key: bool,
}

/// Longest part of an unfinished line that is remembered.
const LINE_MAX: usize = 4096;

static KEY_BEGIN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"-----BEGIN[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----").ok());
static KEY_END: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"-----END[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----").ok());
/// A line that can be part of a key: base64 or a header such as `Proc-Type:`,
/// perhaps after a line number, a diff sign or a quote mark. Also the start of
/// the line that ends the key, while the rest of it is on its way.
static KEY_LINE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[\s\d+|>:-]*(?:[A-Za-z0-9+/=]*|[A-Za-z][A-Za-z0-9-]{2,30}: .*|END?[ A-Z0-9_-]*)\s*$").ok()
});

/// The text of `raw` without terminal control sequences, and for each byte of
/// it the position in `raw` it came from. Bytes that are not UTF-8 become
/// U+FFFD.
fn plain_text(raw: &[u8]) -> (String, Vec<usize>) {
    let mut text = String::with_capacity(raw.len());
    let mut from = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == 0x1b {
            i = match raw.get(i + 1) {
                // CSI: parameters, then one final byte.
                Some(b'[') => {
                    raw[i + 2..].iter().position(|b| (0x40..=0x7e).contains(b)).map_or(raw.len(), |n| i + n + 3)
                }
                // OSC and other strings: until BEL or ESC. A string without
                // an end on its line is text, so it hides nothing.
                Some(b']' | b'P' | b'_' | b'^') => {
                    match raw[i + 2..].iter().position(|b| matches!(b, 0x07 | 0x1b | b'\n')) {
                        Some(n) if raw[i + 2 + n] == 0x07 => i + n + 3,
                        Some(n) if raw[i + 2 + n] == 0x1b => i + n + 2,
                        _ => i + 2,
                    }
                }
                Some(_) => i + 2,
                None => i + 1,
            };
            continue;
        }
        let width = match raw[i] {
            0..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            _ => 4,
        };
        match raw.get(i..i + width).and_then(|b| std::str::from_utf8(b).ok()) {
            Some(c) => {
                text.push_str(c);
                from.extend(i..i + width);
                i += width;
            }
            None => {
                text.push('\u{fffd}');
                from.extend([i; 3]);
                i += 1;
            }
        }
    }
    (text, from)
}

impl StreamRedactor {
    /// The next piece, redacted. Empty when all of it is inside a key.
    pub fn push(&mut self, data: &[u8]) -> Vec<u8> {
        let sent = self.line.len();
        let mut raw = std::mem::take(&mut self.line);
        raw.extend_from_slice(data);
        let (text, from) = plain_text(&raw);
        let mut spans: Vec<(usize, usize, &str)> = vec![];
        // Private keys, line by line.
        let began_in_key = self.in_key;
        let mut in_key = began_in_key;
        let mut at = 0;
        for line in text.split_inclusive(['\n', '\r']) {
            let end = at + line.len();
            // The state the unfinished last line started in.
            if !line.ends_with(['\n', '\r']) {
                self.in_key = in_key;
            }
            let mut pos = 0;
            loop {
                if in_key {
                    if let Some(m) = KEY_END.as_ref().and_then(|r| r.find_at(line, pos)) {
                        spans.push((at + pos, at + m.end(), "private-key"));
                        in_key = false;
                        pos = m.end();
                        continue;
                    }
                    // A line that began a key is hidden to its end.
                    if pos > 0 || KEY_LINE.as_ref().is_some_and(|r| r.is_match(line)) {
                        spans.push((at + pos, end, "private-key"));
                        break;
                    }
                    in_key = false;
                }
                match KEY_BEGIN.as_ref().and_then(|r| r.find_at(line, pos)) {
                    Some(m) => {
                        spans.push((at + m.start(), at + m.end(), "private-key"));
                        in_key = true;
                        pos = m.end();
                    }
                    None => break,
                }
            }
            at = end;
        }
        if text.is_empty() || text.ends_with(['\n', '\r']) {
            self.in_key = in_key;
        }
        for r in RULES.iter().filter(|r| r.id != "private-key") {
            for c in r.re.captures_iter(&text) {
                if let Some(m) = c.get(r.group)
                    && !m.is_empty()
                    && !(r.entropy > 0.0 && (entropy(m.as_str()) < r.entropy || looks_harmless(m.as_str())))
                {
                    spans.push((m.start(), m.end(), r.id));
                }
            }
        }
        spans.sort_unstable_by_key(|s| (s.0, std::cmp::Reverse(s.1)));
        // Copy what lies between the spans, from `sent` on.
        let mut out = Vec::with_capacity(data.len());
        let mut done = sent;
        // A key that began in an earlier piece was announced there.
        let mut last_end = began_in_key.then_some(0);
        for (ta, tb, id) in spans.into_iter().filter(|s| s.0 < s.1) {
            let (Some(a), Some(b)) = (from.get(ta).copied(), from.get(tb - 1).map(|x| x + 1)) else { continue };
            let continues = last_end.is_some_and(|e| ta <= e);
            last_end = Some(last_end.map_or(tb, |e: usize| e.max(tb)));
            if b <= done {
                continue;
            }
            if a >= done {
                out.extend_from_slice(&raw[done..a]);
                // Once per secret: its later pieces add nothing.
                if !continues {
                    out.extend_from_slice(format!("[REDACTED:{id}]").as_bytes());
                }
            }
            done = b;
        }
        out.extend_from_slice(raw.get(done..).unwrap_or_default());
        // Remember the unfinished line.
        let start = raw.iter().rposition(|b| matches!(b, b'\n' | b'\r')).map_or(0, |i| i + 1);
        self.line = raw.split_off(start.max(raw.len().saturating_sub(LINE_MAX)));
        out
    }
}

/// Redacts in place; returns true if anything changed.
pub fn redact_in_place(s: &mut String) -> bool {
    match redact(s) {
        Cow::Owned(r) => {
            *s = r;
            true
        }
        Cow::Borrowed(_) => false,
    }
}

/// Redacts every text field of an agent transcript event.
pub fn redact_event(kind: &mut polyph_proto::messages::AgentEventKind) {
    use polyph_proto::messages::AgentEventKind as K;
    let opt = |o: &mut Option<String>| {
        if let Some(s) = o {
            redact_in_place(s);
        }
    };
    match kind {
        K::Prompt { text, .. } | K::Message { text } | K::Thought { text } => {
            redact_in_place(text);
        }
        K::Diff { unified, .. } => {
            redact_in_place(unified);
        }
        K::State { detail, .. } => opt(detail),
        K::Stopped { reason } => {
            redact_in_place(reason);
        }
        K::Tool(t) => {
            redact_in_place(&mut t.title);
            opt(&mut t.command);
            opt(&mut t.query);
            opt(&mut t.diff);
            opt(&mut t.output);
        }
        K::Started { .. } | K::Usage(_) | K::Cursor { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn known_token_shapes() {
        // Fixtures are fake and built from pieces, so no token-shaped
        // literal sits in the source for secret scanners to flag.
        let t = |parts: &[&str]| parts.concat();
        let cases = [
            (t(&["key AK", "IAIOSFODNN7ABCDEFQ in env"]), "aws-access-key"),
            (t(&["aws_secret_access_key = ", "wJalrXUtnFEMI/K7MDENG", "/bPxRfiCYzQ8r2LmTbk"]), "aws-secret-key"),
            (t(&["GH gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"]), "github-token"),
            (t(&["SLACK=xo", "xb-123456789012-abcdefghijkl"]), "slack-token"),
            (t(&["stripe sk", "_live_", "4eC39HqLyjWDarjtT1zdp7dc"]), "stripe-key"),
            (t(&["ANTHROPIC_API_KEY=sk-", "ant-api03-AbCdEf123456_ghIJKlmnOPq"]), "anthropic-key"),
            (t(&["OPENAI sk-", "proj-Ab3dEf5hIj7lMn9pQr2tUv4xYz"]), "openai-key"),
            (t(&["maps AI", "zaSyA1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q"]), "gcp-api-key"),
            (
                t(&[
                    "eyJhbGciOiJIUzI1NiJ9.",
                    "eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
                    "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
                ]),
                "jwt",
            ),
            (t(&["postgres://app:", "s3cr3tP4ss@db.internal:5432/app"]), "url-password"),
            (t(&["db_password = \"", "Zx9!kQ2#vL7pR4tW\""]), "generic-secret"),
        ];
        for (input, id) in cases {
            let input = input.as_str();
            let out = redact(input);
            assert!(out.contains(&format!("[REDACTED:{id}]")), "{input} -> {out}");
        }
        let url = redact("postgres://app:s3cr3tP4ss@db.internal:5432/app");
        assert_eq!(url, "postgres://app:[REDACTED:url-password]@db.internal:5432/app");
    }

    #[test]
    fn private_key_blocks() {
        let k = "before\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAA\n-----END OPENSSH PRIVATE KEY-----\nafter";
        assert_eq!(redact(k), "before\n[REDACTED:private-key]\nafter");
        // Cut off output still hides the rest.
        assert_eq!(redact("x -----BEGIN RSA PRIVATE KEY-----\nMIIEow"), "x [REDACTED:private-key]");
    }

    #[test]
    fn ordinary_text_is_untouched() {
        for s in [
            "fn login(token: &str) -> bool { verify(token) }",
            "let password = std::env::var(\"DB_PASSWORD\")?;",
            "api_key = ${API_KEY}",
            "secret = \"your-secret-here\"",
            "token: aaaaaaaaaaaa",
            "3 passed; 0 failed",
            "https://github.com/ProjectDEV-git/Polyph",
            "sk-learn is a library",
        ] {
            assert!(matches!(redact(s), Cow::Borrowed(_)), "changed: {s} -> {}", redact(s));
        }
    }

    #[test]
    fn files_are_kept_back_only_for_real_secrets() {
        let token = ["gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"].concat();
        assert!(holds_secret(&format!("const T: &str = \"{token}\";")));
        let key = format!("-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\n{}\n", "MIIEow0b".repeat(8));
        assert!(holds_secret(&key));
        for s in [
            "if text.contains(\"-----BEGIN PRIVATE KEY-----\") { return true; }",
            "db_password = \"Zx9!kQ2#vL7pR4tW\"",
            ".sk-loading-indicator-wrapper { color: red }",
            &["gh", "p_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"].concat(),
        ] {
            assert!(!holds_secret(s), "{s}");
        }
    }

    fn stream(pieces: &[&[u8]]) -> String {
        let mut r = StreamRedactor::default();
        let out: Vec<u8> = pieces.iter().flat_map(|p| r.push(p)).collect();
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn a_stream_passes_ordinary_output_through() {
        let raw: &[u8] = b"\x1b[1mok\x1b[0m caf\xc3\xa9 \xff\r\n\x1b]0;title\x07$ ls\n";
        for cut in 0..raw.len() {
            let mut r = StreamRedactor::default();
            assert_eq!([r.push(&raw[..cut]), r.push(&raw[cut..])].concat(), raw, "cut at {cut}");
        }
    }

    #[test]
    fn a_stream_hides_secrets_next_to_colors_and_stray_bytes() {
        let token = ["gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"].concat();
        let out = stream(&[format!("\u{1b}[32m{token}\u{1b}[0m\n").as_bytes()]);
        assert_eq!(out, "\u{1b}[32m[REDACTED:github-token]\u{1b}[0m\n");
        let mut raw = b"\xff\xfe ".to_vec();
        raw.extend(token.as_bytes());
        assert!(!stream(&[&raw]).contains(&token));
    }

    #[test]
    fn a_stream_remembers_what_a_value_belongs_to() {
        let out = stream(&[b"db_password = ", b"Zx9!kQ2#vL7pR4tW", b"\nnext\n"]);
        assert_eq!(out, "db_password = [REDACTED:generic-secret]\nnext\n");
    }

    #[test]
    fn a_stream_hides_a_key_until_it_ends() {
        let body = "b3BlbnNzaC1rZXktdjEAAAA".repeat(3);
        let key = format!("-----BEGIN OPENSSH PRIVATE KEY-----\n{body}\n{body}\n-----END OPENSSH PRIVATE KEY-----");
        let whole = format!("before\n{key}\nafter\n");
        for cut in "before\n-----BEGIN OPENSSH PRIVATE KEY-----".len()..whole.len() {
            let out = stream(&[&whole.as_bytes()[..cut], &whole.as_bytes()[cut..]]);
            assert_eq!(out, "before\n[REDACTED:private-key]\nafter\n", "cut at {cut}");
        }
        // Naming the marker does not swallow the output after it.
        let out = stream(&[b"$ grep 'BEGIN PRIVATE KEY' a.rs\n\"-----BEGIN PRIVATE KEY-----\"\n$ echo hi; ls\nhi\n"]);
        assert!(out.ends_with("$ echo hi; ls\nhi\n"), "{out}");
    }

    #[test]
    fn idempotent() {
        let once = redact(&["gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"].concat()).into_owned();
        assert_eq!(redact(&once), once);
    }
}

//! Files that are never shared (SEC-19): a built-in list of names that hold
//! credentials, plus the project's `.polyphignore`. Hosted mode does not
//! mirror them, and their contents are cut from diffs and tool output.
//!
//! `.polyphignore` uses gitignore's rules: one pattern per line, `#` starts a
//! comment, a trailing `/` matches folders only, a pattern with a `/` in it is
//! relative to the project root, and the last match wins. `!pattern` shares
//! something an earlier pattern (or the built-in list) keeps private.

use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};

/// The project file with extra patterns.
pub const FILE: &str = ".polyphignore";

/// Always private unless `.polyphignore` lifts them.
pub const DEFAULTS: &[&str] =
    &[".env*", "*.pem", "*.key", "id_rsa*", "id_dsa*", "id_ecdsa*", "id_ed25519*", ".aws/", ".ssh/"];

/// Stands in for the contents of a private file.
pub const PLACEHOLDER: &str = "[REDACTED:private-file]";

#[derive(Debug, Clone)]
struct Rule {
    /// The line as written, to tell new patterns from known ones.
    line: String,
    glob: GlobMatcher,
    /// `!pattern`: share what it matches.
    share: bool,
    dir_only: bool,
    /// Matched against the whole path rather than one name.
    anchored: bool,
}

fn parse(line: &str) -> Option<Result<Rule, String>> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (share, rest) = match line.strip_prefix('!') {
        Some(r) => (true, r),
        None => (false, line),
    };
    let rest = rest.strip_prefix('\\').filter(|r| r.starts_with(['#', '!'])).unwrap_or(rest);
    let (dir_only, rest) = match rest.strip_suffix('/') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let anchored = rest.contains('/');
    let glob = GlobBuilder::new(rest.trim_start_matches('/'))
        .literal_separator(true)
        // `.ENV` holds the same secrets as `.env`.
        .case_insensitive(true)
        .build();
    Some(match glob {
        Ok(g) if !rest.is_empty() => {
            Ok(Rule { line: line.to_string(), glob: g.compile_matcher(), share, dir_only, anchored })
        }
        _ => Err(line.to_string()),
    })
}

/// Which paths of a project are private.
#[derive(Debug, Clone)]
pub struct Private {
    rules: Vec<Rule>,
    /// Lines of `.polyphignore` that are not valid patterns.
    pub invalid: Vec<String>,
}

impl Default for Private {
    fn default() -> Self {
        Self::new("")
    }
}

impl Private {
    /// The built-in list and the patterns in `text`.
    pub fn new(text: &str) -> Self {
        let mut p = Self { rules: vec![], invalid: vec![] };
        for r in DEFAULTS.iter().copied().chain(text.lines()).filter_map(parse) {
            match r {
                Ok(r) => p.rules.push(r),
                Err(l) => p.invalid.push(l),
            }
        }
        p
    }

    /// The rules for the project at `root` (without links, see SEC-16).
    pub fn load(root: &Path) -> Self {
        Self::new(&polyph_plugins::read_text_under(root, Path::new(FILE)).unwrap_or_default())
    }

    /// Adds the patterns in `text` that keep more private. Nothing here is
    /// lifted: agents and members can edit the file while it is in use.
    pub fn tighten(&mut self, text: &str) {
        for r in text.lines().filter_map(parse).flatten() {
            if !r.share && !self.rules.iter().any(|k| k.line == r.line) {
                self.rules.push(r);
            }
        }
    }

    /// The last rule that matches `path` or a folder it is in; a private
    /// folder keeps everything in it private, as in gitignore.
    fn verdict(&self, path: &str) -> Option<bool> {
        let path = path.replace('\\', "/");
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
        let mut last = None;
        for n in 1..=segs.len() {
            let (whole, name, dir) = (segs[..n].join("/"), segs[n - 1], n < segs.len());
            let hit = self
                .rules
                .iter()
                .rev()
                .filter(|r| dir || !r.dir_only)
                .find(|r| r.glob.is_match(if r.anchored { whole.as_str() } else { name }));
            match hit {
                Some(r) if !r.share => return Some(true),
                Some(_) => last = Some(false),
                None => {}
            }
        }
        last
    }

    /// Whether `path` (relative to the project root) is never shared.
    pub fn is_private(&self, path: &str) -> bool {
        self.verdict(path) == Some(true)
    }

    /// Whether `.polyphignore` says outright that `path` is shared.
    pub fn is_shared(&self, path: &str) -> bool {
        self.verdict(path) == Some(false)
    }

    /// Cuts what a tool call shows of private files. `root` is the agent's
    /// worktree, which tool calls name absolute paths in.
    pub fn redact_event(&self, root: &Path, kind: &mut polyph_proto::messages::AgentEventKind) {
        use polyph_proto::messages::AgentEventKind as K;
        let private = |p: &String| {
            let rel = Path::new(p).strip_prefix(root).unwrap_or(Path::new(p));
            self.is_private(&rel.to_string_lossy())
        };
        match kind {
            K::Diff { path, unified } if private(path) => *unified = PLACEHOLDER.into(),
            K::Tool(t) if t.paths.iter().any(private) => {
                for s in [&mut t.diff, &mut t.output].into_iter().flatten() {
                    *s = PLACEHOLDER.into();
                }
            }
            _ => {}
        }
    }

    /// `diff` (as `git diff` prints it) without the changes to private files.
    pub fn redact_diff(&self, diff: &str) -> String {
        let mut out = String::with_capacity(diff.len());
        let mut cut = false;
        let mut in_hunk = false;
        for line in diff.split_inclusive('\n') {
            let l = line.trim_end();
            if let Some(names) = l.strip_prefix("diff --git ") {
                in_hunk = false;
                // `a/x b/x`; a renamed file counts under both names.
                cut = names
                    .split(" b/")
                    .chain(names.split(" \"b/"))
                    .any(|n| self.is_private(n.trim_matches('"').trim_start_matches("a/")));
                out.push_str(line);
                if cut {
                    out.push_str(PLACEHOLDER);
                    out.push('\n');
                }
                continue;
            }
            in_hunk |= l.starts_with("@@");
            if !cut || (!in_hunk && (l.starts_with("rename ") || l.starts_with("deleted ") || l.starts_with("new "))) {
                out.push_str(line);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use polyph_proto::messages::{AgentEventKind, ToolCall, ToolKind, ToolStatus};

    #[test]
    fn credentials_are_private_by_default() {
        let p = Private::default();
        for s in [".env", ".env.local", "api/.env", ".ENV", "deploy.pem", "tls/server.key", "id_ed25519", ".ssh/config"]
        {
            assert!(p.is_private(s), "{s}");
        }
        for s in ["src/env.rs", "src/id_map.rs", "keys.rs", "README.md", ".aws", "environment/a.txt"] {
            assert!(!p.is_private(s), "{s}");
        }
    }

    #[test]
    fn the_project_file_follows_gitignore() {
        let p = Private::new("# notes\n\nsecrets/\n/top.txt\ndocs/*.md\n!.env.example\n\\#odd\n[\n");
        for s in ["secrets/a", "x/secrets/b/c", "top.txt", "docs/a.md", "#odd", ".env"] {
            assert!(p.is_private(s), "{s}");
        }
        for s in ["secrets", "x/top.txt", "docs/b/a.md", "x/docs/a.md", ".env.example"] {
            assert!(!p.is_private(s), "{s}");
        }
        assert!(p.is_shared(".env.example") && !p.is_shared("README.md"));
        assert_eq!(p.invalid, ["["]);
    }

    #[test]
    fn tightening_never_shares_more() {
        let mut p = Private::new("*.txt\n!ok.txt\n");
        p.tighten("*.txt\n!.env\n!ok.txt\n*.db\n");
        assert!(p.is_private(".env"), "an edit cannot lift the built-in list");
        assert!(p.is_private("a.db"), "a new pattern applies");
        assert!(!p.is_private("ok.txt"), "a known pattern does not override what was shared at the start");
    }

    #[test]
    fn private_files_are_cut_from_diffs() {
        let d = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n\
                 diff --git a/.env b/.env\nnew file mode 100644\n--- /dev/null\n+++ b/.env\n@@ -0,0 +1 @@\n+PIN=1234\n+new x\n\
                 diff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n@@ -1 +1 @@\n-c\n+d\n";
        let out = Private::default().redact_diff(d);
        assert!(!out.contains("1234") && out.contains(PLACEHOLDER), "{out}");
        assert!(out.contains("+b\n") && out.contains("+d\n") && out.contains("new file mode"), "{out}");
        let renamed =
            "diff --git a/.env b/notes.txt\nrename from .env\nrename to notes.txt\n@@ -1 +1 @@\n-PIN=1234\n+x\n";
        assert!(!Private::default().redact_diff(renamed).contains("1234"));
    }

    #[test]
    fn private_files_are_cut_from_tool_calls() {
        let root = Path::new("/w/repo");
        let call = |path: &str| {
            AgentEventKind::Tool(Box::new(ToolCall {
                id: "1".into(),
                kind: ToolKind::Read,
                title: "Read".into(),
                status: ToolStatus::Completed,
                paths: vec![path.into()],
                command: None,
                query: None,
                lines_added: None,
                lines_removed: None,
                matches: None,
                tests_passed: None,
                tests_failed: None,
                exit_code: None,
                diff: Some("+PIN=1234".into()),
                output: Some("PIN=1234".into()),
            }))
        };
        for (path, cut) in [("/w/repo/.env", true), (".env", true), ("/w/repo/src/a.rs", false)] {
            let mut k = call(path);
            Private::default().redact_event(root, &mut k);
            assert_eq!(!format!("{k:?}").contains("1234"), cut, "{path}");
        }
    }
}

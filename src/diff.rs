//! Real git diff mechanics: hunk parsing, scope filtering, LOC accounting, hunk hashing.

use crate::model::Finding;
use sha2::{Digest, Sha256};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct Hunk {
    pub file: String,
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    /// Added lines on the head side, without the leading '+'.
    pub added: Vec<String>,
    /// Removed lines from the base side, without the leading '-'.
    pub removed: Vec<String>,
}

impl Hunk {
    /// Inclusive head-side line range touched by this hunk.
    /// A pure deletion (new_count == 0) touches the lines adjacent to the deletion point.
    pub fn head_range(&self) -> (u32, u32) {
        if self.new_count == 0 {
            (self.new_start.max(1), self.new_start + 1)
        } else {
            (self.new_start, self.new_start + self.new_count - 1)
        }
    }

    /// Stable key across rounds: the base-side start line, which does not move
    /// when later rounds edit the PR, because every round diffs against the same base.
    pub fn hunk_key(&self) -> String {
        format!("{}@{}", self.file, self.old_start)
    }

    /// Hash of normalized hunk content (whitespace collapsed, blank lines dropped).
    pub fn content_hash(&self) -> String {
        let norm = |lines: &Vec<String>| -> Vec<String> {
            lines
                .iter()
                .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|l| !l.is_empty())
                .collect()
        };
        let body = format!("+{}\n-{}", norm(&self.added).join("\n"), norm(&self.removed).join("\n"));
        let mut h = Sha256::new();
        h.update(body.as_bytes());
        format!("{:x}", h.finalize())[..16].to_string()
    }
}

pub fn git(repo: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub fn rev_parse(repo: &str, rev: &str) -> Result<String, String> {
    Ok(git(repo, &["rev-parse", "--verify", &format!("{rev}^{{commit}}")])?
        .trim()
        .to_string())
}

fn strip_prefix_path(p: &str) -> String {
    let p = p.trim_end_matches('\t').trim();
    let p = p.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(p);
    if p == "/dev/null" {
        return p.to_string();
    }
    p.strip_prefix("a/")
        .or_else(|| p.strip_prefix("b/"))
        .unwrap_or(p)
        .to_string()
}

fn parse_range(s: &str) -> Option<(u32, u32)> {
    let mut it = s.splitn(2, ',');
    let start: u32 = it.next()?.parse().ok()?;
    let count: u32 = match it.next() {
        Some(c) => c.parse().ok()?,
        None => 1,
    };
    Some((start, count))
}

/// Parse `git diff --unified=0` output into hunks.
pub fn parse_unified0(diff: &str) -> Vec<Hunk> {
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut old_file = String::new();
    let mut new_file = String::new();
    let mut cur: Option<Hunk> = None;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            if let Some(h) = cur.take() {
                hunks.push(h);
            }
            old_file.clear();
            new_file.clear();
            continue;
        }
        if cur.is_none() && line.starts_with("--- ") {
            old_file = strip_prefix_path(&line[4..]);
            continue;
        }
        if cur.is_none() && line.starts_with("+++ ") {
            new_file = strip_prefix_path(&line[4..]);
            continue;
        }
        if line.starts_with("@@ ") {
            if let Some(h) = cur.take() {
                hunks.push(h);
            }
            // @@ -a,b +c,d @@
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                let old = parse_range(parts[1].trim_start_matches('-')).unwrap_or((0, 0));
                let new = parse_range(parts[2].trim_start_matches('+')).unwrap_or((0, 0));
                let file = if new_file == "/dev/null" || new_file.is_empty() {
                    old_file.clone()
                } else {
                    new_file.clone()
                };
                cur = Some(Hunk {
                    file,
                    old_start: old.0,
                    old_count: old.1,
                    new_start: new.0,
                    new_count: new.1,
                    added: vec![],
                    removed: vec![],
                });
            }
            continue;
        }
        if let Some(h) = cur.as_mut() {
            if let Some(rest) = line.strip_prefix('+') {
                h.added.push(rest.to_string());
            } else if let Some(rest) = line.strip_prefix('-') {
                h.removed.push(rest.to_string());
            } else if line.starts_with("\\ No newline") {
                // ignore
            } else if line.starts_with("diff ") {
                // unreachable
            }
        }
    }
    if let Some(h) = cur.take() {
        hunks.push(h);
    }
    hunks
}

pub fn diff_hunks(repo: &str, base: &str, head: &str) -> Result<Vec<Hunk>, String> {
    let out = git(
        repo,
        &[
            "diff",
            "--unified=0",
            "--no-color",
            "--no-ext-diff",
            "--find-renames",
            &format!("{base}..{head}"),
        ],
    )?;
    Ok(parse_unified0(&out))
}

fn norm_path(p: &str) -> String {
    let p = p.strip_prefix("./").unwrap_or(p);
    p.strip_prefix("b/").unwrap_or(p).to_string()
}

/// Split findings into (in_scope, quarantined). A finding is in scope when its
/// head-side line range intersects a PR-added or modified range in the same file.
pub fn scope_filter(findings: &[Finding], hunks: &[Hunk], scope_mode: &str) -> (Vec<Finding>, Vec<Finding>) {
    if scope_mode == "all" {
        return (findings.to_vec(), vec![]);
    }
    let mut in_scope = vec![];
    let mut quarantined = vec![];
    for f in findings {
        let ff = norm_path(&f.file);
        let (s, e) = (f.start_line.min(f.end_line), f.start_line.max(f.end_line));
        let hit = hunks.iter().filter(|h| h.file == ff).any(|h| {
            let (hs, he) = h.head_range();
            s <= he && hs <= e
        });
        if hit {
            in_scope.push(f.clone());
        } else {
            quarantined.push(f.clone());
        }
    }
    (in_scope, quarantined)
}

pub fn is_test_path(p: &str) -> bool {
    let p = p.to_ascii_lowercase();
    let name = p.rsplit('/').next().unwrap_or(&p);
    p.starts_with("tests/")
        || p.starts_with("test/")
        || p.contains("/tests/")
        || p.contains("/test/")
        || p.contains("/__tests__/")
        || name.starts_with("test_")
        || name.contains("_test.")
        || name.contains(".test.")
        || name.contains("_spec.")
        || name.contains(".spec.")
}

/// Net added LOC (added minus deleted, floored at zero) per file from `git diff --numstat`,
/// summed separately for prod and test files.
pub fn loc_added(repo: &str, base: &str, head: &str) -> Result<(i64, i64), String> {
    let out = git(
        repo,
        &["diff", "--numstat", "--no-color", "--no-ext-diff", &format!("{base}..{head}")],
    )?;
    let (mut prod, mut test) = (0i64, 0i64);
    for line in out.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 3 {
            continue;
        }
        let added: i64 = cols[0].parse().unwrap_or(0); // "-" for binary parses as 0
        let deleted: i64 = cols[1].parse().unwrap_or(0);
        let mut path = cols[2].to_string();
        // Rename form "old => new" or "pre/{a => b}/post": use the new path.
        if let (Some(o), Some(c)) = (path.find('{'), path.find(" => ")) {
            if let Some(close) = path[o..].find('}') {
                let inner_new = path[o + c - o + 4..o + close].to_string();
                path = format!("{}{}{}", &path[..o], inner_new, &path[o + close + 1..]);
            }
        } else if let Some(i) = path.find(" => ") {
            path = path[i + 4..].to_string();
        }
        let net = (added - deleted).max(0);
        if is_test_path(&path) {
            test += net;
        } else {
            prod += net;
        }
    }
    Ok((prod, test))
}

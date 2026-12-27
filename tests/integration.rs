//! Integration tests against real temporary git repositories and real SQLite WAL files.

use reviewbrake::diff::{diff_hunks, loc_added, parse_unified0, scope_filter};
use reviewbrake::engine::{best_checkpoint, load_policy, record_round, trip_actions, RecordInput, BEST_REF};
use reviewbrake::model::{Finding, LoopPolicy};
use reviewbrake::store::Store;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn sh(dir: &Path, cmd: &str, args: &[&str]) -> String {
    let out = Command::new(cmd).current_dir(dir).args(args).output().expect("spawn");
    assert!(
        out.status.success(),
        "{cmd} {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn tmpdir(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("reviewbrake-test-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write(dir: &Path, rel: &str, content: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn commit(dir: &Path, msg: &str) -> String {
    sh(dir, "git", &["add", "-A"]);
    sh(dir, "git", &["commit", "-q", "-m", msg]);
    sh(dir, "git", &["rev-parse", "HEAD"])
}

const LEGACY: &str = "def legacy_parse(s):\n    return s.split(',')\n\n\ndef legacy_total(xs):\n    t = 0\n    for x in xs:\n        t += x\n    return t\n\n\ndef legacy_format(x):\n    return str(x)\n";

/// Creates a repo: main has legacy code; branch pr has three commits (rounds 1..3).
/// Returns (dir, base_sha, [r1, r2, r3]).
fn fixture(name: &str) -> (PathBuf, String, Vec<String>) {
    let d = tmpdir(name);
    sh(&d, "git", &["init", "-q", "-b", "main"]);
    sh(&d, "git", &["config", "user.email", "test@example.com"]);
    sh(&d, "git", &["config", "user.name", "Test"]);
    write(&d, "src/legacy.py", LEGACY);
    let base = commit(&d, "legacy");
    sh(&d, "git", &["checkout", "-q", "-b", "pr"]);

    // Round 1: add feature with a bug (state A).
    let a = format!("{LEGACY}\n\ndef feature_total(xs):\n    t = 0\n    for x in xs:\n        t += x\n    return t + 1  # bug\n");
    write(&d, "src/legacy.py", &a);
    let r1 = commit(&d, "round 1");

    // Round 2: fix the bug (state B).
    let b = format!("{LEGACY}\n\ndef feature_total(xs):\n    return sum(xs)\n");
    write(&d, "src/legacy.py", &b);
    let r2 = commit(&d, "round 2");

    // Round 3: revert to state A and add a bloated test file.
    write(&d, "src/legacy.py", &a);
    let mut t = String::from("from src.legacy import feature_total\n");
    for i in 0..40 {
        t.push_str(&format!("def test_case_{i}():\n    assert feature_total([{i}]) == {i}\n"));
    }
    write(&d, "tests/test_feature.py", &t);
    let r3 = commit(&d, "round 3");
    (d, base, vec![r1, r2, r3])
}

fn finding(id: &str, file: &str, s: u32, e: u32, sev: &str) -> Finding {
    Finding {
        id: id.into(),
        file: file.into(),
        start_line: s,
        end_line: e,
        severity: sev.into(),
        message: String::new(),
        rule: String::new(),
    }
}

fn line_of(dir: &Path, rev: &str, file: &str, needle: &str) -> u32 {
    let text = sh(dir, "git", &["show", &format!("{rev}:{file}")]);
    (text.lines().position(|l| l.contains(needle)).expect("needle") + 1) as u32
}

fn rec(
    store: &mut Store,
    policy: &LoopPolicy,
    d: &Path,
    base: &str,
    sha: &str,
    findings: Vec<Finding>,
    ci: bool,
    unguarded: bool,
) -> reviewbrake::model::RoundRecord {
    record_round(
        store,
        policy,
        RecordInput {
            repo: d.to_str().unwrap(),
            base,
            commit: sha,
            findings,
            ci_passed: ci,
            unguarded,
        },
    )
    .unwrap()
}

#[test]
fn parses_unified0_hunks_and_ranges() {
    let diff = "diff --git a/x.py b/x.py\n--- a/x.py\n+++ b/x.py\n@@ -3,0 +4,2 @@\n+a\n+b\n@@ -10,2 +12 @@\n-old\n-old2\n+new\n@@ -20,1 +21,0 @@\n-gone\n";
    let h = parse_unified0(diff);
    assert_eq!(h.len(), 3);
    assert_eq!(h[0].file, "x.py");
    assert_eq!(h[0].head_range(), (4, 5));
    assert_eq!(h[1].head_range(), (12, 12));
    assert_eq!(h[1].removed.len(), 2);
    // Pure deletion touches the adjacent lines.
    assert_eq!(h[2].head_range(), (21, 22));
}

#[test]
fn quarantines_findings_on_untouched_legacy_lines() {
    let (d, base, r) = fixture("scope");
    let hunks = diff_hunks(d.to_str().unwrap(), &base, &r[0]).unwrap();
    assert!(!hunks.is_empty());
    let bug = line_of(&d, &r[0], "src/legacy.py", "# bug");
    let legacy = line_of(&d, &r[0], "src/legacy.py", "def legacy_total");
    let findings = vec![
        finding("F1", "src/legacy.py", bug, bug, "high"),
        finding("F2", "src/legacy.py", legacy, legacy + 2, "medium"),
        finding("F3", "src/legacy.py", 1, 1, "low"),
    ];
    let (in_scope, quarantined) = scope_filter(&findings, &hunks, "diff");
    assert_eq!(in_scope.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), vec!["F1"]);
    assert_eq!(quarantined.len(), 2);
    let (all, none) = scope_filter(&findings, &hunks, "all");
    assert_eq!(all.len(), 3);
    assert!(none.is_empty());
}

#[test]
fn loc_accounting_separates_prod_and_test() {
    let (d, base, r) = fixture("loc");
    let (p1, t1) = loc_added(d.to_str().unwrap(), &base, &r[0]).unwrap();
    assert!(p1 > 0, "round 1 adds prod lines");
    assert_eq!(t1, 0);
    let (_, t3) = loc_added(d.to_str().unwrap(), &base, &r[2]).unwrap();
    assert!(t3 >= 80, "round 3 adds a large test file, got {t3}");
}

#[test]
fn diff_bloat_tripwire_fires_on_test_bloat() {
    let (d, base, r) = fixture("bloat");
    let db = d.join("ledger.db");
    let mut s = Store::open(db.to_str().unwrap()).unwrap();
    let p = LoopPolicy::default();
    let a = rec(&mut s, &p, &d, &base, &r[0], vec![], true, false);
    assert_eq!(a.verdict, "CONVERGED");
    let b = rec(&mut s, &p, &d, &base, &r[1], vec![], true, false);
    assert!(b.trip_reasons.is_empty());
    let c = rec(&mut s, &p, &d, &base, &r[2], vec![], true, false);
    assert_eq!(c.verdict, "TRIPPED");
    assert!(c.trip_reasons.contains(&"DIFF_BLOAT".to_string()), "{:?}", c.trip_reasons);
    assert!(c.test_loc_added as f64 / c.prod_loc_added.max(1) as f64 > 4.0);
}

#[test]
fn detects_a_b_a_hunk_oscillation() {
    let (d, base, r) = fixture("osc");
    let db = d.join("ledger.db");
    let mut s = Store::open(db.to_str().unwrap()).unwrap();
    // Disable the bloat tripwire so only oscillation can trip.
    let p = LoopPolicy { max_test_to_prod_ratio: 1e9, max_diff_growth_ratio: 1e9, max_hunk_revisits: 100, ..Default::default() };
    rec(&mut s, &p, &d, &base, &r[0], vec![], true, false);
    rec(&mut s, &p, &d, &base, &r[1], vec![], true, false);
    let c = rec(&mut s, &p, &d, &base, &r[2], vec![], true, false);
    assert_eq!(c.trip_reasons, vec!["HUNK_OSCILLATION".to_string()]);
    let out = d.join("out");
    let dossier = trip_actions(&s, &p, d.to_str().unwrap(), out.to_str().unwrap()).unwrap();
    assert!(dossier.oscillating_hunks.iter().any(|h| h.reason.contains("A->B->A")));
}

#[test]
fn detects_repeated_revisits_without_severity_decrease() {
    let (d, base, r) = fixture("revisit");
    let db = d.join("ledger.db");
    let mut s = Store::open(db.to_str().unwrap()).unwrap();
    let p = LoopPolicy { max_test_to_prod_ratio: 1e9, max_diff_growth_ratio: 1e9, max_hunk_revisits: 2, ..Default::default() };
    let bug1 = line_of(&d, &r[0], "src/legacy.py", "# bug");
    // Same finding persists with no severity decrease across three edits of the hunk.
    rec(&mut s, &p, &d, &base, &r[0], vec![finding("F1", "src/legacy.py", bug1, bug1, "high")], true, false);
    let bug2 = line_of(&d, &r[1], "src/legacy.py", "return sum(xs)");
    let b = rec(&mut s, &p, &d, &base, &r[1], vec![finding("F1", "src/legacy.py", bug2, bug2, "high")], true, false);
    assert!(b.trip_reasons.is_empty(), "{:?}", b.trip_reasons);
    let c = rec(&mut s, &p, &d, &base, &r[2], vec![finding("F1", "src/legacy.py", bug1, bug1, "high")], true, false);
    assert!(c.trip_reasons.contains(&"HUNK_OSCILLATION".to_string()));
}

#[test]
fn best_checkpoint_and_real_git_rollback() {
    let (d, base, r) = fixture("best");
    let db = d.join("ledger.db");
    let mut s = Store::open(db.to_str().unwrap()).unwrap();
    let p = LoopPolicy::default();
    let bug = line_of(&d, &r[0], "src/legacy.py", "# bug");
    rec(&mut s, &p, &d, &base, &r[0], vec![finding("F1", "src/legacy.py", bug, bug, "high")], true, false);
    rec(&mut s, &p, &d, &base, &r[1], vec![], true, false);
    let c = rec(&mut s, &p, &d, &base, &r[2], vec![finding("F1", "src/legacy.py", bug, bug, "high")], true, false);
    assert_eq!(c.verdict, "TRIPPED");
    let rounds = s.rounds().unwrap();
    let best = best_checkpoint(&rounds).unwrap();
    assert_eq!(best.commit_sha, r[1]);
    assert_eq!(best.round_id, 2);
    let out = d.join("out");
    trip_actions(&s, &p, d.to_str().unwrap(), out.to_str().unwrap()).unwrap();
    let ref_sha = sh(&d, "git", &["rev-parse", BEST_REF]);
    assert_eq!(ref_sha, r[1]);
    assert!(out.join("dossier.json").exists());
    assert!(out.join("dossier.md").exists());
    let dj: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(out.join("dossier.json")).unwrap()).unwrap();
    assert_eq!(dj["best_sha"], r[1]);
    assert_eq!(dj["best_round"], 2);
    // Recording after a trip is refused.
    let err = record_round(&mut s, &p, RecordInput { repo: d.to_str().unwrap(), base: &base, commit: &r[2], findings: vec![], ci_passed: true, unguarded: false });
    assert!(err.is_err());
}

#[test]
fn ci_red_rounds_are_never_best() {
    let (d, base, r) = fixture("red");
    let db = d.join("ledger.db");
    let mut s = Store::open(db.to_str().unwrap()).unwrap();
    let p = LoopPolicy::default();
    rec(&mut s, &p, &d, &base, &r[0], vec![], true, false);
    // Round 2 has zero findings but CI failed, so round 1 stays best.
    rec(&mut s, &p, &d, &base, &r[1], vec![], false, false);
    assert_eq!(s.get_meta("best_sha").unwrap().unwrap(), r[0]);
}

#[test]
fn crash_restart_durability_across_rounds() {
    let (d, base, r) = fixture("crash");
    let db = d.join("ledger.db");
    let p = LoopPolicy::default();
    let bug = line_of(&d, &r[0], "src/legacy.py", "# bug");
    {
        let mut s = Store::open(db.to_str().unwrap()).unwrap();
        assert_eq!(s.journal_mode().unwrap().to_lowercase(), "wal");
        rec(&mut s, &p, &d, &base, &r[0], vec![finding("F1", "src/legacy.py", bug, bug, "high")], true, false);
        rec(&mut s, &p, &d, &base, &r[1], vec![], true, false);
    } // handle dropped: simulated process exit between rounds
    assert!(db.exists());
    let mut s = Store::open(db.to_str().unwrap()).unwrap();
    let before = s.rounds().unwrap();
    assert_eq!(before.len(), 2);
    assert_eq!(before[0].commit_sha, r[0]);
    assert_eq!(before[1].commit_sha, r[1]);
    assert_eq!(s.get_meta("best_sha").unwrap().unwrap(), r[1]);
    let c = rec(&mut s, &p, &d, &base, &r[2], vec![finding("F1", "src/legacy.py", bug, bug, "high")], true, false);
    assert_eq!(c.round_id, 3);
    assert_eq!(c.verdict, "TRIPPED");
    assert!(c.trip_reasons.contains(&"HUNK_OSCILLATION".to_string()), "oscillation needs rounds 1 and 2 from before the restart: {:?}", c.trip_reasons);
    assert!(c.trip_reasons.contains(&"DIFF_BLOAT".to_string()));
    drop(s);
    let s = Store::open(db.to_str().unwrap()).unwrap();
    let after = s.rounds().unwrap();
    assert_eq!(after.len(), 3);
    assert_eq!(best_checkpoint(&after).unwrap().commit_sha, r[1]);
    assert_eq!(s.get_meta("best_round").unwrap().unwrap(), "2");
}

#[test]
fn unguarded_mode_passes_legacy_findings_and_never_trips() {
    let (d, base, r) = fixture("unguarded");
    let db = d.join("ledger.db");
    let mut s = Store::open(db.to_str().unwrap()).unwrap();
    let p = LoopPolicy::default();
    let legacy = line_of(&d, &r[0], "src/legacy.py", "def legacy_total");
    let a = rec(&mut s, &p, &d, &base, &r[0], vec![finding("F2", "src/legacy.py", legacy, legacy, "medium")], true, true);
    assert_eq!(a.in_scope_findings.len(), 1);
    assert!(a.quarantined_findings.is_empty());
    rec(&mut s, &p, &d, &base, &r[1], vec![], true, true);
    let c = rec(&mut s, &p, &d, &base, &r[2], vec![], true, true);
    assert_ne!(c.verdict, "TRIPPED");
}

#[test]
fn policy_loads_from_toml_with_defaults() {
    let d = tmpdir("policy");
    write(&d, "p.toml", "max_rounds = 3\nmax_test_to_prod_ratio = 2.5\n");
    let p = load_policy(Some(d.join("p.toml").to_str().unwrap())).unwrap();
    assert_eq!(p.max_rounds, 3);
    assert_eq!(p.max_test_to_prod_ratio, 2.5);
    assert_eq!(p.max_hunk_revisits, 2);
    assert_eq!(p.scope_mode, "diff");
}

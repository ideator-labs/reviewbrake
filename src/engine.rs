//! Round evaluation: scope filter, bloat tripwire, oscillation detector, best checkpoint, rollback, dossier.

use crate::diff::{diff_hunks, git, loc_added, rev_parse, scope_filter};
use crate::model::*;
use crate::store::Store;
use std::path::Path;

pub const BEST_REF: &str = "reviewbrake/best";

pub struct RecordInput<'a> {
    pub repo: &'a str,
    pub base: &'a str,
    pub commit: &'a str,
    pub findings: Vec<Finding>,
    pub ci_passed: bool,
    /// Unguarded mode: disables the scope filter and every tripwire.
    pub unguarded: bool,
}

pub fn load_policy(path: Option<&str>) -> Result<LoopPolicy, String> {
    match path {
        None => Ok(LoopPolicy::default()),
        Some(p) => {
            let text = std::fs::read_to_string(p).map_err(|e| format!("read policy {p}: {e}"))?;
            toml::from_str(&text).map_err(|e| format!("parse policy {p}: {e}"))
        }
    }
}

pub fn load_findings(path: &str) -> Result<Vec<Finding>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read findings {path}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("parse findings {path}: {e}"))
}

/// Number of rounds in which the hunk content changed, counting the round that
/// introduced it. Rounds where the hunk is present in the diff but unchanged
/// since the previous round are not edits.
pub fn edit_count(obs: &[HunkObservation]) -> usize {
    if obs.is_empty() {
        return 0;
    }
    1 + obs.windows(2).filter(|w| w[0].content_hash != w[1].content_hash).count()
}

/// A->B->A: the current content hash equals an earlier observation, and some
/// observation between them differs from it.
pub fn is_reversion(obs: &[HunkObservation]) -> bool {
    if obs.len() < 3 {
        return false;
    }
    let cur = &obs[obs.len() - 1].content_hash;
    if &obs[obs.len() - 2].content_hash == cur {
        return false;
    }
    let earlier: Vec<usize> = (0..obs.len() - 1)
        .filter(|&i| &obs[i].content_hash == cur)
        .collect();
    match earlier.last() {
        Some(&i) => (i + 1..obs.len() - 1).any(|j| &obs[j].content_hash != cur),
        None => false,
    }
}

/// Best checkpoint: lowest in-scope severity score among CI-green rounds recorded
/// before any trip. Ties go to the later round.
pub fn best_checkpoint(rounds: &[RoundRecord]) -> Option<&RoundRecord> {
    let mut best: Option<&RoundRecord> = None;
    for r in rounds {
        if r.verdict == "TRIPPED" {
            break;
        }
        if !r.ci_passed {
            continue;
        }
        match best {
            Some(b) if b.severity_score < r.severity_score => {}
            _ => best = Some(r),
        }
    }
    best
}

pub fn record_round(store: &mut Store, policy: &LoopPolicy, input: RecordInput) -> Result<RoundRecord, String> {
    if let Some(prev) = store.rounds()?.last() {
        if prev.verdict == "TRIPPED" && !input.unguarded {
            return Err(format!(
                "loop already tripped at round {} ({}); refusing to record more rounds",
                prev.round_id, prev.commit_sha
            ));
        }
    }
    let base_sha = rev_parse(input.repo, input.base)?;
    let commit_sha = rev_parse(input.repo, input.commit)?;
    match store.get_meta("base_sha")? {
        Some(b) if b != base_sha => {
            return Err(format!("base changed: ledger was started against {b}, got {base_sha}"));
        }
        None => store.set_meta("base_sha", &base_sha)?,
        _ => {}
    }

    let round_id = store.next_round_id()?;
    let hunks = diff_hunks(input.repo, &base_sha, &commit_sha)?;
    let scope_mode = if input.unguarded { "all" } else { policy.scope_mode.as_str() };
    let (in_scope, quarantined) = scope_filter(&input.findings, &hunks, scope_mode);
    let severity_score: i64 = in_scope.iter().map(|f| severity_weight(&f.severity)).sum();
    let (prod_loc_added, test_loc_added) = loc_added(input.repo, &base_sha, &commit_sha)?;

    let obs: Vec<(String, String, String)> = hunks
        .iter()
        .map(|h| (h.file.clone(), h.hunk_key(), h.content_hash()))
        .collect();

    let history = store.rounds()?;
    let mut reasons: Vec<String> = vec![];
    if !input.unguarded {
        if round_id as u32 > policy.max_rounds {
            reasons.push("MAX_ROUNDS".into());
        }
        if let Some(first) = history.first() {
            let baseline = first.prod_loc_added.max(1) as f64;
            if prod_loc_added as f64 > baseline * policy.max_diff_growth_ratio {
                reasons.push("DIFF_BLOAT".into());
            }
        }
        let denom = prod_loc_added.max(1) as f64;
        if test_loc_added > 0 && (test_loc_added as f64) / denom > policy.max_test_to_prod_ratio {
            reasons.push("DIFF_BLOAT".into());
        }
        reasons.dedup();

        // Oscillation uses persisted history plus this round's observations.
        let prev_severity = history.last().map(|r| r.severity_score);
        let mut histories = store.hunk_histories()?;
        for (file, key, hash) in &obs {
            let o = HunkObservation { round_id, content_hash: hash.clone() };
            match histories.iter_mut().find(|(_, k, _)| k == key) {
                Some((_, _, v)) => v.push(o),
                None => histories.push((file.clone(), key.clone(), vec![o])),
            }
        }
        let current_keys: Vec<&String> = obs.iter().map(|(_, k, _)| k).collect();
        for (_, key, v) in &histories {
            if !current_keys.contains(&key) {
                continue;
            }
            if is_reversion(v) {
                reasons.push("HUNK_OSCILLATION".into());
                break;
            }
            let no_strict_decrease = prev_severity.map(|p| severity_score >= p).unwrap_or(true);
            if edit_count(v) as u32 > policy.max_hunk_revisits && round_id > 1 && no_strict_decrease {
                reasons.push("HUNK_OSCILLATION".into());
                break;
            }
        }
    }

    let verdict = if !reasons.is_empty() {
        "TRIPPED"
    } else if in_scope.is_empty() && input.ci_passed {
        "CONVERGED"
    } else {
        "CONTINUE"
    };

    let rec = RoundRecord {
        round_id,
        commit_sha,
        ci_passed: input.ci_passed,
        prod_loc_added,
        test_loc_added,
        touched_hunks: obs.iter().map(|(_, k, h)| format!("{k}#{h}")).collect(),
        in_scope_findings: in_scope,
        quarantined_findings: quarantined,
        severity_score,
        verdict: verdict.into(),
        trip_reasons: reasons,
    };
    store.insert_round(&rec, &obs)?;

    let mut all = history;
    all.push(rec.clone());
    if let Some(b) = best_checkpoint(&all) {
        store.set_meta("best_sha", &b.commit_sha)?;
        store.set_meta("best_round", &b.round_id.to_string())?;
    }
    Ok(rec)
}

pub fn build_dossier(store: &Store, policy: &LoopPolicy) -> Result<NonConvergenceDossier, String> {
    let rounds = store.rounds()?;
    let tripped = rounds
        .iter()
        .find(|r| r.verdict == "TRIPPED")
        .ok_or("no tripped round in ledger")?;
    let best = best_checkpoint(&rounds);
    let histories = store.hunk_histories()?;
    let mut oscillating = vec![];
    for (file, key, v) in histories {
        let upto: Vec<HunkObservation> = v.iter().cloned().filter(|o| o.round_id <= tripped.round_id).collect();
        let edit_count_len = edit_count(&upto);
        if is_reversion(&upto) {
            oscillating.push(HunkHistory {
                file,
                hunk_key: key,
                observations: upto,
                reason: "A->B->A content reversion".into(),
            });
        } else if edit_count(&upto) as u32 > policy.max_hunk_revisits {
            oscillating.push(HunkHistory {
                file,
                hunk_key: key,
                observations: upto,
                reason: format!("edited in {} rounds (> max_hunk_revisits {})", edit_count_len, policy.max_hunk_revisits),
            });
        }
    }
    Ok(NonConvergenceDossier {
        tripped_round: tripped.round_id,
        tripped_sha: tripped.commit_sha.clone(),
        trip_reasons: tripped.trip_reasons.clone(),
        best_sha: best.map(|b| b.commit_sha.clone()),
        best_round: best.map(|b| b.round_id),
        best_severity_score: best.map(|b| b.severity_score),
        best_ref: best.map(|_| BEST_REF.to_string()),
        policy: policy.clone(),
        quarantined_total: rounds.iter().map(|r| r.quarantined_findings.len()).sum(),
        rounds,
        oscillating_hunks: oscillating,
        notes: vec![
            "Findings, reviewer output, and fixer commits in the demo are a synthetic fixture.".into(),
            "Git diffs, LOC counts, SQLite WAL ledger, and the best-ref rollback are real.".into(),
        ],
    })
}

pub fn dossier_markdown(d: &NonConvergenceDossier) -> String {
    let mut s = String::new();
    s.push_str("# ReviewBrake non-convergence dossier\n\n");
    s.push_str(&format!(
        "The review-fix loop tripped at round {} (commit {}).\n\n",
        d.tripped_round,
        &d.tripped_sha[..d.tripped_sha.len().min(12)]
    ));
    s.push_str(&format!("Trip reasons: {}\n\n", d.trip_reasons.join(", ")));
    match (&d.best_sha, d.best_round) {
        (Some(sha), Some(r)) => s.push_str(&format!(
            "Best checkpoint: round {} (commit {}), in-scope severity score {}, ref {}.\n\n",
            r,
            &sha[..sha.len().min(12)],
            d.best_severity_score.unwrap_or(0),
            d.best_ref.clone().unwrap_or_default()
        )),
        _ => s.push_str("Best checkpoint: none. No CI-green round was recorded before the trip.\n\n"),
    }
    s.push_str("## Rounds\n\n| Round | Commit | CI | Prod LOC | Test LOC | In scope | Quarantined | Severity | Verdict | Reasons |\n");
    s.push_str("|---|---|---|---|---|---|---|---|---|---|\n");
    for r in &d.rounds {
        s.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            r.round_id,
            &r.commit_sha[..r.commit_sha.len().min(8)],
            if r.ci_passed { "pass" } else { "fail" },
            r.prod_loc_added,
            r.test_loc_added,
            r.in_scope_findings.len(),
            r.quarantined_findings.len(),
            r.severity_score,
            r.verdict,
            r.trip_reasons.join(", ")
        ));
    }
    s.push_str("\n## Oscillating hunks\n\n");
    if d.oscillating_hunks.is_empty() {
        s.push_str("None recorded.\n");
    }
    for h in &d.oscillating_hunks {
        let seq: Vec<String> = h
            .observations
            .iter()
            .map(|o| format!("r{}:{}", o.round_id, o.content_hash))
            .collect();
        s.push_str(&format!("- {} ({}): {}\n", h.hunk_key, h.reason, seq.join(" -> ")));
    }
    s.push_str("\n## Quarantined findings\n\n");
    for r in &d.rounds {
        for f in &r.quarantined_findings {
            s.push_str(&format!(
                "- Round {}: {} {}:{}-{} [{}] {}\n",
                r.round_id, f.id, f.file, f.start_line, f.end_line, f.severity, f.message
            ));
        }
    }
    s.push_str("\n## Notes\n\n");
    for n in &d.notes {
        s.push_str(&format!("- {n}\n"));
    }
    s
}

/// On trip: point the clean ref reviewbrake/best at best_sha and write the dossier files.
pub fn trip_actions(store: &Store, policy: &LoopPolicy, repo: &str, out_dir: &str) -> Result<NonConvergenceDossier, String> {
    let d = build_dossier(store, policy)?;
    if let Some(best) = &d.best_sha {
        git(repo, &["branch", "--force", BEST_REF, best])?;
    }
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let json = serde_json::to_string_pretty(&d).map_err(|e| e.to_string())?;
    std::fs::write(Path::new(out_dir).join("dossier.json"), json).map_err(|e| e.to_string())?;
    std::fs::write(Path::new(out_dir).join("dossier.md"), dossier_markdown(&d)).map_err(|e| e.to_string())?;
    Ok(d)
}

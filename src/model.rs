//! Core data shapes for ReviewBrake. Named first, before any logic.

use serde::{Deserialize, Serialize};

/// LoopPolicy: TOML config that bounds a review-fix loop.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LoopPolicy {
    /// Trip when the recorded round number exceeds this.
    pub max_rounds: u32,
    /// Trip when net prod LOC added vs base exceeds round 1's net prod LOC added times this ratio.
    pub max_diff_growth_ratio: f64,
    /// Trip when net test LOC added divided by net prod LOC added exceeds this ratio.
    pub max_test_to_prod_ratio: f64,
    /// Trip when one hunk is edited in more than this many rounds without a strict severity decrease.
    pub max_hunk_revisits: u32,
    /// "diff" keeps only findings on PR-added or modified lines. "all" lets every finding through.
    pub scope_mode: String,
}

impl Default for LoopPolicy {
    fn default() -> Self {
        LoopPolicy {
            max_rounds: 5,
            max_diff_growth_ratio: 3.0,
            max_test_to_prod_ratio: 4.0,
            max_hunk_revisits: 2,
            scope_mode: "diff".to_string(),
        }
    }
}

/// Finding: one review comment, with a line range in the head commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Finding {
    pub id: String,
    pub file: String,
    pub start_line: u32,
    pub end_line: u32,
    pub severity: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub rule: String,
}

pub fn severity_weight(sev: &str) -> i64 {
    match sev.to_ascii_lowercase().as_str() {
        "critical" => 8,
        "high" => 4,
        "medium" => 2,
        "low" => 1,
        _ => 1,
    }
}

/// RoundRecord: one persisted row in the SQLite WAL ledger.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoundRecord {
    pub round_id: i64,
    pub commit_sha: String,
    pub ci_passed: bool,
    pub prod_loc_added: i64,
    pub test_loc_added: i64,
    pub touched_hunks: Vec<String>,
    pub in_scope_findings: Vec<Finding>,
    pub quarantined_findings: Vec<Finding>,
    pub severity_score: i64,
    pub verdict: String,
    pub trip_reasons: Vec<String>,
}

/// NonConvergenceDossier: written as dossier.json and dossier.md when the loop trips.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NonConvergenceDossier {
    pub tripped_round: i64,
    pub tripped_sha: String,
    pub trip_reasons: Vec<String>,
    pub best_sha: Option<String>,
    pub best_round: Option<i64>,
    pub best_severity_score: Option<i64>,
    pub best_ref: Option<String>,
    pub policy: LoopPolicy,
    pub rounds: Vec<RoundRecord>,
    pub oscillating_hunks: Vec<HunkHistory>,
    pub quarantined_total: usize,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HunkHistory {
    pub file: String,
    pub hunk_key: String,
    pub observations: Vec<HunkObservation>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HunkObservation {
    pub round_id: i64,
    pub content_hash: String,
}

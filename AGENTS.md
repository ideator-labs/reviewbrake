# AGENTS.md

## Goal and claim

**ReviewBrake** is a local, deterministic governor for coding-agent review-fix loops. A coding agent opens a PR, an AI reviewer posts findings, the agent fixes them, and the reviewer runs again. These loops can fail to converge: later rounds flag pre-existing code the PR never touched, fixers pile on tests or churn, and hunks flip back to earlier content.

**Claim proven by this POC:**

1. Findings whose head-side line range does not intersect any line the PR added or modified (from real `git diff --unified=0 <base>..<head>`) are quarantined and excluded from the in-scope severity score.
2. A round trips with `DIFF_BLOAT` when net prod LOC added vs base exceeds round 1's net prod LOC added times `max_diff_growth_ratio`, or when net test LOC added divided by net prod LOC added exceeds `max_test_to_prod_ratio`.
3. A round trips with `HUNK_OSCILLATION` when a hunk's normalized content returns to an earlier state after changing (A->B->A), or when a hunk is edited in more than `max_hunk_revisits` rounds without a strict decrease in in-scope severity score.
4. The best checkpoint is the CI-green round with the lowest in-scope severity score (ties go to the later round). On trip, the branch `reviewbrake/best` is created or moved to that commit, and `dossier.json` plus `dossier.md` are written.
5. Round history, hunk hashes, and `best_sha` live in SQLite WAL and survive closing and reopening the database between rounds.

## Real vs stubbed status

- **Real:** git diff parsing, line-range intersection, numstat LOC accounting, SHA-256 hunk content hashing, SQLite WAL persistence, git branch creation for rollback, TOML policy loading, and the demo's Python test command.
- **Synthetic:** the demo's review-fix loop. Reviewer findings and fixer commits are a scripted fixture. No LLM, reviewer, or coding agent is called anywhere.
- **Not implemented:** adapters that read findings from real review bots (GitHub review comments, SARIF), automatic CI execution, and hooks that stop an agent loop directly.

## Data shape

Defined in `src/model.rs`:

- `LoopPolicy` (TOML): `max_rounds`, `max_diff_growth_ratio`, `max_test_to_prod_ratio`, `max_hunk_revisits`, `scope_mode` (`diff` or `all`). Missing keys use defaults 5, 3.0, 4.0, 2, `diff`.
- `Finding`: `id`, `file`, `start_line`, `end_line`, `severity` (`critical` 8, `high` 4, `medium` 2, `low` 1), `message`, `rule`.
- `RoundRecord` (SQLite table `rounds`): `round_id`, `commit_sha`, `ci_passed`, `prod_loc_added`, `test_loc_added`, `touched_hunks` (list of `file@old_start#hash`), `in_scope_findings`, `quarantined_findings`, `severity_score`, `verdict` (`CONTINUE`, `CONVERGED`, `TRIPPED`), `trip_reasons` (`MAX_ROUNDS`, `DIFF_BLOAT`, `HUNK_OSCILLATION`).
- `NonConvergenceDossier` (`dossier.json` and `dossier.md`): tripped round and sha, trip reasons, best sha, round, score and ref, policy, all rounds, oscillating hunk histories, quarantined total, notes.
- Supporting tables: `hunk_obs` (`round_id`, `file`, `hunk_key`, `content_hash`) and `meta` (`base_sha`, `best_sha`, `best_round`).

## Repo map

- `Cargo.toml`, `Cargo.lock`: Rust 2021 package. Dependencies: `rusqlite` (bundled SQLite), `serde`, `serde_json`, `toml`, `sha2`.
- `src/model.rs`: the data shapes above and severity weights.
- `src/diff.rs`: git wrappers, `git diff --unified=0` hunk parser, scope filter, test-path classifier, numstat LOC accounting, hunk keys and content hashes.
- `src/store.rs`: SQLite WAL ledger.
- `src/engine.rs`: round evaluation, tripwires, oscillation detection, best checkpoint, dossier rendering, rollback ref.
- `src/lib.rs`: module exports. `src/main.rs`: CLI (`record`, `history`, `best`).
- `tests/integration.rs`: 11 integration tests on real temporary git repos.
- `demo.sh`: synthetic 3-round demo with `--break` unguarded mode.

## Fresh-clone setup, run, and verify

```bash
git clone https://github.com/ideator-labs/reviewbrake.git && cd reviewbrake
cargo test            # expect 11 passed
./demo.sh             # expect exit 0 and RESULT: all checks passed (mode: guarded)
./demo.sh --break     # expect exit 1 and RESULT: 9 check(s) failed (mode: unguarded)
```

The first `cargo build` downloads crates from crates.io and compiles bundled SQLite, which needs a C compiler.

## Design decisions

1. **Scope by diff hunks, not blame.** Intersecting finding ranges with `unified=0` head-side hunk ranges is deterministic and needs no history walk. A pure deletion touches the lines adjacent to the deletion point.
2. **Hunk identity by base-side start line.** Every round diffs against the same base, so the base-side start line stays stable while the PR changes. Content is normalized by collapsing whitespace and dropping blank lines before hashing.
3. **Edits, not appearances.** A hunk that is present in the diff but unchanged since the previous round is not counted as a revisit. Only rounds where its content changed count.
4. **Best checkpoint only from CI-green rounds before a trip.** A tripped round never becomes best.
5. **Rollback by ref, not reset.** ReviewBrake moves `reviewbrake/best` and leaves the PR branch and working tree alone.
6. **One process per round.** Each `record` call opens the ledger, appends one round in a transaction, and exits, so durability across restarts is the normal case.
7. **Unguarded mode for contrast.** `--unguarded` treats every finding as in scope and disables all tripwires, which is what `./demo.sh --break` uses.

## Known limits

- Findings need head-side line numbers in the recorded commit.
- Insertions in the base after the ledger starts are rejected only if the base sha changes; hunk keys assume a fixed base.
- Renames are followed with `--find-renames`, but findings must name the new path.
- Test file detection is path based.
- `MAX_ROUNDS` trips when the round number exceeds `max_rounds`; it is covered by code but not by a dedicated test.
- No integration with real reviewers, CI systems, or agent harnesses yet.

## Prioritized next steps

1. **SARIF and GitHub review comment adapters.** Convert SARIF results and PR review comments into `Finding` JSON.
   - Done when: a test converts a sample SARIF file into findings and `record` quarantines the ones outside the diff.
2. **Run CI automatically.** Add `--ci-cmd` so `record` runs the test command at the commit in a detached worktree.
   - Done when: a test records a round without `--ci` and the stored `ci_passed` matches the command result.
3. **Stable hunk keys under base drift.** Key hunks by a hash of surrounding base context instead of the base line number, and allow an explicit base update.
   - Done when: a test inserts lines into the base between rounds and oscillation detection still matches the same hunk.
4. **Harness hook.** Provide a wrapper that runs a fixer command per round and stops it when `record` exits 3.
   - Done when: an integration test drives a scripted fixer through the wrapper and the wrapper exits after the trip with `reviewbrake/best` at the best checkpoint.
5. **Dedicated `MAX_ROUNDS` test.**
   - Done when: a test with `max_rounds = 2` trips on round 3 with only `MAX_ROUNDS`.

## Working rules

- Keep decisions deterministic. No network calls and no model calls.
- Keep git and SQLite behavior real in tests; use temporary repositories.
- Label any scripted reviewer or fixer fixture as synthetic in docs and output.
- Do not rewrite the user's PR branch; rollback only moves `reviewbrake/best`.

## Sources

- How the Claude Code team does code review (Oct 15, 2026): https://claude.dev/blog/solving-code-review-at-anthropic/ (one CLI PR went through more than fifty review-fix rounds overnight; about 59% of what the reviewer kept flagging was code present since the first pass; the team added a round cap, diff-only re-review, and no repeated findings).
- How to Make an Agentic Loop Converge in AI Code Review (DEV, Oct 19, 2026): https://dev.to/uss/how-to-make-an-agentic-loop-converge-in-ai-code-review-4i1c
- How to Stop a Coding Agent and an AI Reviewer From Looping on One Pull Request (The AI Commit, Oct 20, 2026): https://theaicommit.com/2026-10-20-ho
- Qodo Agentic Toolbox (Sep 9, 2026): https://www.qodo.ai/blog/introducing-qodos-agentic-toolbox

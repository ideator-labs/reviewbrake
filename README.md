# ReviewBrake

ReviewBrake is a local, deterministic governor for coding-agent review-fix loops. It keeps review findings scoped to the lines a pull request actually changed, watches each fix round for diff bloat and hunk oscillation, and when the loop stops converging it halts and points a clean `reviewbrake/best` branch at the best CI-green checkpoint.

It runs locally with no paid APIs and no LLM calls. It shells out to `git` and stores its round ledger in SQLite (WAL mode, bundled).

See [AGENTS.md](./AGENTS.md) for the agent handoff: data shapes, repo map, design decisions, limits, and next steps.

## Quick start

Requirements: Rust (`cargo`, stable), `git`, `bash`, and `python3` (python3 is used only by the demo fixture and its test command).

```bash
cargo test
./demo.sh
./demo.sh --break
```

- `cargo test` runs 11 integration tests against real temporary git repositories and real SQLite files, including a crash/restart durability test.
- `./demo.sh` exits `0`. It replays a synthetic 3-round review-fix loop: round 1 quarantines 2 findings on untouched legacy lines, round 2 becomes the best checkpoint, and round 3 trips on `DIFF_BLOAT` and `HUNK_OSCILLATION`, after which `reviewbrake/best` points at round 2 and its tests pass.
- `./demo.sh --break` exits `1`. It runs the same scenario with the scope filter and governor disabled (`--unguarded`), so legacy findings pass through, the fixer edits pre-existing legacy code, the bloated oscillating round 3 is accepted, and the convergence checks fail.

## Using it on your own loop

```bash
reviewbrake record --repo . --db .reviewbrake/ledger.db --policy reviewbrake.toml \
  --base main --commit HEAD --findings findings.json --ci pass --out .reviewbrake
reviewbrake history --db .reviewbrake/ledger.db
```

`findings.json` is a JSON array of findings: `id`, `file`, `start_line`, `end_line`, `severity`, `message`, `rule`. Line numbers refer to the commit being recorded. `record` exits `0` for `CONTINUE` or `CONVERGED`, `3` when the loop trips, and `1` on error. On a trip it writes `dossier.json` and `dossier.md` to `--out` and moves the branch `reviewbrake/best` to the best checkpoint.

Policy (`reviewbrake.toml`):

```toml
max_rounds = 5
max_diff_growth_ratio = 3.0
max_test_to_prod_ratio = 4.0
max_hunk_revisits = 2
scope_mode = "diff"
```

## What is real and what is synthetic

Real:

- Parsing of real `git diff --unified=0 <base>..<head>` hunks and intersection of finding line ranges with PR-added or modified lines.
- Net added prod and test LOC from real `git diff --numstat`.
- Hunk content hashes stored per round in a real SQLite WAL database, which persists across process restarts.
- Creation of the real git branch `reviewbrake/best` at the best checkpoint.
- The demo's test command, which really runs the Python tests at each commit.

Synthetic:

- The demo's 3-round review-fix loop. The reviewer findings and the fixer commits are a scripted fixture written to show each behavior. No reviewer or coding agent runs.

## Limits

- Findings must carry head-side line numbers. Findings reported against base-side lines or moved code can be misclassified.
- A hunk is identified by its file and base-side start line. Large insertions above a hunk in the base, or rebases of the base, can change that key. The ledger refuses a changed base.
- Test files are recognized by path conventions (`tests/`, `test_*.py`, `*_test.go`, `*.test.ts`, `*.spec.*`).
- ReviewBrake does not run the reviewer, the fixer, or CI. The caller supplies findings and the CI result for each round.
- Rollback creates or moves the `reviewbrake/best` branch. It does not rewrite or reset the PR branch.

## License

MIT

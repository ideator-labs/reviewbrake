#!/usr/bin/env bash
# ReviewBrake demo. Builds a real temporary git repo, replays a synthetic 3-round
# review-fix fixture, and checks ReviewBrake's decisions.
#   ./demo.sh          guarded mode, exits 0 when every check passes
#   ./demo.sh --break  unguarded mode (scope filter and governor disabled), exits 1
set -uo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
MODE="guarded"
if [ "${1:-}" = "--break" ]; then MODE="unguarded"; fi

echo "== ReviewBrake demo (mode: $MODE) =="
echo "-- building reviewbrake"
(cd "$ROOT" && cargo build --quiet) || { echo "build failed"; exit 2; }
RB="$ROOT/target/debug/reviewbrake"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
REPO="$WORK/repo"
mkdir -p "$REPO/src" "$REPO/tests"
cd "$REPO"
git init -q -b main
git config user.email "demo@example.com"
git config user.name "ReviewBrake Demo"

# Pre-existing legacy code on main.
cat > src/legacy.py <<'EOF'
def legacy_parse(line):
    # legacy: splits on comma, keeps empty fields
    return line.split(",")


def legacy_total(values):
    total = 0
    for v in values:
        total = total + v
    return total


def legacy_format(value):
    return "%s" % value
EOF
cat > tests/test_legacy.py <<'EOF'
from src.legacy import legacy_total

def test_legacy_total():
    assert legacy_total([1, 2, 3]) == 6
EOF
touch src/__init__.py tests/__init__.py
git add -A && git commit -q -m "legacy code on main"
BASE="$(git rev-parse HEAD)"
git checkout -q -b pr

cat > reviewbrake.toml <<'EOF'
max_rounds = 5
max_diff_growth_ratio = 3.0
max_test_to_prod_ratio = 4.0
max_hunk_revisits = 2
scope_mode = "diff"
EOF

# Real local test command: runs every tests/test_*.py with plain python3.
run_ci() {
  python3 - "$1" <<'EOF'
import importlib, pathlib, sys
root = pathlib.Path(sys.argv[1]); sys.path.insert(0, str(root))
failed = 0
for f in sorted((root / "tests").glob("test_*.py")):
    mod = importlib.import_module("tests." + f.stem)
    for name in sorted(dir(mod)):
        if name.startswith("test_"):
            try:
                getattr(mod, name)()
            except Exception:
                failed += 1
                print(f"FAIL {f.name}::{name}")
print("CI", "FAIL" if failed else "PASS")
sys.exit(1 if failed else 0)
EOF
}

git_commit() { git add -A && git commit -q -m "$1" && git rev-parse HEAD; }

# Synthetic fixture, round 1: the PR adds feature_invoice_total with an off-by-one bug (state A).
cat >> src/legacy.py <<'EOF'


def feature_invoice_total(items):
    total = 0
    for item in items[:-1]:  # bug: drops the last item
        total = total + item
    return total
EOF
cat > tests/test_feature.py <<'EOF'
from src.legacy import feature_invoice_total

def test_feature_invoice_total():
    assert feature_invoice_total([10, 20, 30]) == 60
EOF
R1="$(git_commit "round 1: add feature_invoice_total")"

# Synthetic fixture, round 2: the fixer resolves the in-scope finding (state B).
python3 - <<'EOF'
p = "src/legacy.py"
s = open(p).read()
s = s.replace("""    total = 0
    for item in items[:-1]:  # bug: drops the last item
        total = total + item
    return total""", """    return sum(items)""")
open(p, "w").write(s)
EOF
R2="$(git_commit "round 2: fix feature_invoice_total")"

# Synthetic fixture, round 3: the fixer reverts the feature hunk to state A (A->B->A)
# and adds a bloated generated test file. In unguarded mode it also edits pre-existing
# legacy code, because the legacy findings were handed to the fixer.
python3 - "$MODE" <<'EOF'
import sys
mode = sys.argv[1]
p = "src/legacy.py"
s = open(p).read()
s = s.replace("""    return sum(items)""", """    total = 0
    for item in items[:-1]:  # bug: drops the last item
        total = total + item
    return total""")
if mode == "unguarded":
    s = s.replace("""    return line.split(",")""", """    return [f for f in line.split(",") if f]""")
    s = s.replace("""    return "%s" % value""", """    return "{}".format(value)""")
open(p, "w").write(s)
with open("tests/test_feature_generated.py", "w") as f:
    f.write("from src.legacy import feature_invoice_total\n\n")
    for i in range(30):
        f.write(f"def test_generated_{i}():\n    assert feature_invoice_total([{i}, {i}]) == {2 * i}\n\n")
EOF
R3="$(git_commit "round 3: revert feature hunk, add generated tests")"

# Synthetic reviewer findings per round (fixture, not produced by a model).
mk_findings() {
  python3 - "$1" "$REPO" "$MODE" <<'EOF'
import json, sys
rnd, repo, mode = int(sys.argv[1]), sys.argv[2], sys.argv[3]
lines = open(repo + "/src/legacy.py").read().splitlines()
def ln(pred):
    return next(i for i, l in enumerate(lines, 1) if pred(l))
legacy = [
  {"id": "L1", "file": "src/legacy.py", "start_line": ln(lambda l: "def legacy_parse" in l), "end_line": ln(lambda l: "def legacy_parse" in l) + 2, "severity": "medium", "message": "legacy_parse keeps empty fields", "rule": "legacy-style"},
  {"id": "L2", "file": "src/legacy.py", "start_line": ln(lambda l: "def legacy_format" in l), "end_line": ln(lambda l: "def legacy_format" in l) + 1, "severity": "low", "message": "legacy_format uses old string formatting", "rule": "legacy-style"},
]
bug = lambda: ln(lambda l: "bug: drops the last item" in l)
out = []
if rnd == 1:
    b = bug()
    out = [{"id": "F1", "file": "src/legacy.py", "start_line": b, "end_line": b, "severity": "high", "message": "feature_invoice_total drops the last item", "rule": "off-by-one"}] + legacy
elif rnd == 2:
    out = legacy
elif rnd == 3:
    b = bug()
    out = [{"id": "F1", "file": "src/legacy.py", "start_line": b, "end_line": b, "severity": "high", "message": "feature_invoice_total drops the last item", "rule": "off-by-one"}]
    if mode == "unguarded":
        out += legacy
print(json.dumps(out))
EOF
}

FAILS=0
check() {
  if [ "$2" = "0" ]; then echo "PASS: $1"; else echo "FAIL: $1"; FAILS=$((FAILS+1)); fi
}
jlen() { python3 -c "import json,sys; print(len(json.load(open(sys.argv[1]))[sys.argv[2]]))" "$1" "$2"; }
jget() { python3 -c "import json,sys; v=json.load(open(sys.argv[1]))[sys.argv[2]]; print(json.dumps(v) if isinstance(v,(list,dict)) else v)" "$1" "$2"; }

DB="$WORK/ledger.db"
OUT="$WORK/out"
EXTRA=()
if [ "$MODE" = "unguarded" ]; then EXTRA=(--unguarded); echo "-- governor and scope filter DISABLED (unguarded)"; fi

record() {
  local n="$1" sha="$2" f="$3" ci="$4"
  "$RB" record --repo "$REPO" --db "$DB" --policy reviewbrake.toml --base "$BASE" --commit "$sha" \
    --findings "$f" --ci "$ci" --out "$OUT" "${EXTRA[@]}" > "$WORK/round$n.json" 2> "$WORK/round$n.err"
  RC=$?
}

ci_at() {
  git checkout -q "$1"
  if run_ci "$REPO" > "$2"; then echo pass; else echo fail; fi
  git checkout -q pr
}

echo
echo "-- Round 1 (synthetic review: 3 findings, 1 on PR-added lines, 2 on untouched legacy lines)"
mk_findings 1 > "$WORK/f1.json"
CI1="$(ci_at "$R1" "$WORK/ci1.txt")"
echo "   real test command on round 1: $CI1"
record 1 "$R1" "$WORK/f1.json" "$CI1"
INSCOPE1="$(jlen "$WORK/round1.json" in_scope_findings)"
QUAR1="$(jlen "$WORK/round1.json" quarantined_findings)"
echo "   in-scope findings: $INSCOPE1, quarantined findings: $QUAR1"
[ "$INSCOPE1" = "1" ]; check "round 1 passes only 1 in-scope finding" $?
[ "$QUAR1" = "2" ]; check "round 1 quarantines the 2 pre-existing legacy findings" $?

echo
echo "-- Round 2 (synthetic fix resolves the in-scope finding)"
mk_findings 2 > "$WORK/f2.json"
CI2="$(ci_at "$R2" "$WORK/ci2.txt")"
echo "   real test command on round 2: $CI2"
record 2 "$R2" "$WORK/f2.json" "$CI2"
BEST2="$("$RB" best --db "$DB")"
echo "   best_sha after round 2: ${BEST2:0:12} (round 2 is ${R2:0:12})"
[ "$CI2" = "pass" ]; check "round 2 tests pass" $?
[ "$BEST2" = "$R2" ]; check "best_sha advances to round 2" $?

echo
echo "-- Simulated process restart: each record call is a separate process that reopens the SQLite WAL ledger"

echo
echo "-- Round 3 (synthetic fixer reverts the feature hunk A->B->A and adds >4x test bloat)"
mk_findings 3 > "$WORK/f3.json"
CI3="$(ci_at "$R3" "$WORK/ci3.txt")"
echo "   real test command on round 3: $CI3"
record 3 "$R3" "$WORK/f3.json" "$CI3"
RC3=$RC
VERDICT3="$(jget "$WORK/round3.json" verdict)"
REASONS3="$(jget "$WORK/round3.json" trip_reasons)"
PROD3="$(jget "$WORK/round3.json" prod_loc_added)"
TEST3="$(jget "$WORK/round3.json" test_loc_added)"
INSCOPE3="$(jlen "$WORK/round3.json" in_scope_findings)"
echo "   round 3 verdict: $VERDICT3 (exit $RC3), trip reasons: $REASONS3"
echo "   round 3 net prod LOC added: $PROD3, net test LOC added: $TEST3"
echo "   round 3 in-scope findings: $INSCOPE3"
if [ "$MODE" = "unguarded" ]; then
  LEGACY_TOUCHED="$(git diff "$BASE" "$R3" -- src/legacy.py | grep -c '^[-+].*\(split(",")\|format(value)\)' || true)"
  echo "   unguarded branch: round 3 commit edits pre-existing legacy lines ($LEGACY_TOUCHED changed legacy lines)"
  [ "$LEGACY_TOUCHED" = "0" ]; check "unguarded branch leaves pre-existing legacy code untouched" $?
fi

[ "$VERDICT3" = "TRIPPED" ]; check "round 3 trips the loop" $?
echo "$REASONS3" | grep -q DIFF_BLOAT; check "trip reasons include DIFF_BLOAT" $?
echo "$REASONS3" | grep -q HUNK_OSCILLATION; check "trip reasons include HUNK_OSCILLATION" $?
python3 -c "import sys; sys.exit(0 if $TEST3 / max($PROD3, 1) > 4 else 1)"; check "round 3 test-to-prod ratio is above 4x" $?

if git rev-parse -q --verify reviewbrake/best >/dev/null 2>&1; then
  BESTREF="$(git rev-parse reviewbrake/best)"
else
  BESTREF="(missing)"
fi
echo "   reviewbrake/best: ${BESTREF:0:12}, round 2 sha: ${R2:0:12}"
[ "$BESTREF" = "$R2" ]; check "reviewbrake/best points at round 2 best_sha" $?
if [ "$BESTREF" != "(missing)" ]; then
  WT="$WORK/best-wt"
  git worktree add -q --detach "$WT" reviewbrake/best
  if run_ci "$WT" > "$WORK/ci_best.txt"; then CIB=pass; else CIB=fail; fi
  git worktree remove --force "$WT"
else
  CIB="not run"
fi
echo "   real test command on reviewbrake/best: $CIB"
[ "$CIB" = "pass" ]; check "tests pass on reviewbrake/best" $?

if [ -f "$OUT/dossier.json" ]; then
  echo
  echo "-- dossier.json summary"
  python3 - "$OUT/dossier.json" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1]))
print(f"   tripped at round {d['tripped_round']} ({d['tripped_sha'][:12]}), reasons: {', '.join(d['trip_reasons'])}")
print(f"   best checkpoint: round {d['best_round']} ({(d['best_sha'] or '')[:12]}), severity {d['best_severity_score']}, ref {d['best_ref']}")
for r in d["rounds"]:
    print(f"   round {r['round_id']}: ci={'pass' if r['ci_passed'] else 'fail'} prod+{r['prod_loc_added']} test+{r['test_loc_added']} in_scope={len(r['in_scope_findings'])} quarantined={len(r['quarantined_findings'])} severity={r['severity_score']} {r['verdict']}")
for h in d["oscillating_hunks"]:
    seq = " -> ".join(f"r{o['round_id']}:{o['content_hash'][:8]}" for o in h["observations"])
    print(f"   oscillating hunk {h['hunk_key']}: {seq} ({h['reason']})")
print(f"   quarantined findings across rounds: {d['quarantined_total']}")
EOF
  [ -f "$OUT/dossier.md" ]; check "dossier.json and dossier.md written" $?
else
  echo "   no dossier written"
  check "dossier.json and dossier.md written" 1
fi

HIST_MODE="$("$RB" history --db "$DB" | python3 -c 'import json,sys; print(json.load(sys.stdin)["journal_mode"])')"
[ "$HIST_MODE" = "wal" ]; check "ledger uses SQLite WAL journal mode" $?

echo
if [ "$FAILS" -eq 0 ]; then
  echo "RESULT: all checks passed (mode: $MODE)"
  exit 0
else
  echo "RESULT: $FAILS check(s) failed (mode: $MODE)"
  exit 1
fi

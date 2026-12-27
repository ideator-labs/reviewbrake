use reviewbrake::engine;
use reviewbrake::store;

use engine::{load_findings, load_policy, record_round, trip_actions, RecordInput, BEST_REF};
use store::Store;

const USAGE: &str = "reviewbrake: deterministic governor for coding-agent review-fix loops

USAGE:
  reviewbrake record --repo <dir> --db <file> --base <rev> --commit <rev> --findings <json> --ci <pass|fail> [--policy <toml>] [--out <dir>] [--unguarded]
  reviewbrake history --db <file>
  reviewbrake best --db <file>

record exit codes: 0 = CONTINUE or CONVERGED, 3 = TRIPPED (dossier written, reviewbrake/best moved to best_sha), 1 = error.
";

struct Args {
    flags: std::collections::HashMap<String, String>,
    switches: Vec<String>,
}

fn parse_args(rest: &[String]) -> Result<Args, String> {
    let mut flags = std::collections::HashMap::new();
    let mut switches = vec![];
    let mut i = 0;
    while i < rest.len() {
        let a = &rest[i];
        if let Some(name) = a.strip_prefix("--") {
            if name == "unguarded" {
                switches.push(name.to_string());
                i += 1;
                continue;
            }
            let v = rest.get(i + 1).ok_or(format!("missing value for --{name}"))?;
            flags.insert(name.to_string(), v.clone());
            i += 2;
        } else {
            return Err(format!("unexpected argument {a}"));
        }
    }
    Ok(Args { flags, switches })
}

fn need<'a>(a: &'a Args, k: &str) -> Result<&'a str, String> {
    a.flags.get(k).map(|s| s.as_str()).ok_or(format!("missing --{k}"))
}

fn run() -> Result<i32, String> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let cmd = argv.first().map(|s| s.as_str()).unwrap_or("help");
    let args = parse_args(&argv[1.min(argv.len())..])?;
    match cmd {
        "record" => {
            let repo = need(&args, "repo")?;
            let db = need(&args, "db")?;
            let policy = load_policy(args.flags.get("policy").map(|s| s.as_str()))?;
            let findings = load_findings(need(&args, "findings")?)?;
            let ci = match need(&args, "ci")? {
                "pass" | "true" => true,
                "fail" | "false" => false,
                other => return Err(format!("--ci must be pass or fail, got {other}")),
            };
            let unguarded = args.switches.iter().any(|s| s == "unguarded");
            if let Some(parent) = std::path::Path::new(db).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
            }
            let mut store = Store::open(db)?;
            let rec = record_round(
                &mut store,
                &policy,
                RecordInput {
                    repo,
                    base: need(&args, "base")?,
                    commit: need(&args, "commit")?,
                    findings,
                    ci_passed: ci,
                    unguarded,
                },
            )?;
            let mut out = serde_json::to_value(&rec).unwrap();
            if rec.verdict == "TRIPPED" {
                let out_dir = args.flags.get("out").cloned().unwrap_or_else(|| ".".to_string());
                let d = trip_actions(&store, &policy, repo, &out_dir)?;
                out["best_sha"] = serde_json::json!(d.best_sha);
                out["best_round"] = serde_json::json!(d.best_round);
                out["best_ref"] = serde_json::json!(d.best_ref);
                out["dossier"] = serde_json::json!(std::path::Path::new(&out_dir).join("dossier.json").to_string_lossy());
            } else {
                out["best_sha"] = serde_json::json!(store.get_meta("best_sha")?);
            }
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            Ok(if rec.verdict == "TRIPPED" { 3 } else { 0 })
        }
        "history" => {
            let store = Store::open(need(&args, "db")?)?;
            let rounds = store.rounds()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "journal_mode": store.journal_mode()?,
                    "best_sha": store.get_meta("best_sha")?,
                    "best_round": store.get_meta("best_round")?,
                    "rounds": rounds,
                }))
                .unwrap()
            );
            Ok(0)
        }
        "best" => {
            let store = Store::open(need(&args, "db")?)?;
            match store.get_meta("best_sha")? {
                Some(s) => {
                    println!("{s}");
                    Ok(0)
                }
                None => Err(format!("no best checkpoint recorded ({BEST_REF} not set)")),
            }
        }
        _ => {
            print!("{USAGE}");
            Ok(if cmd == "help" || cmd == "--help" { 0 } else { 1 })
        }
    }
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("reviewbrake error: {e}");
            std::process::exit(1);
        }
    }
}

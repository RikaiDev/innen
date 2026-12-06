use super::util::is_human;
use std::path::PathBuf;

#[derive(clap::Args)]
pub(super) struct UnfinishedArgs {
    /// Discover unfinished candidates across all projects (portfolio discovery).
    #[arg(long, conflicts_with = "project")]
    all_projects: bool,
    /// Project root directory. Defaults to current working directory.
    #[arg(long)]
    project: Option<PathBuf>,
    /// Source store directory (or OpenCode database file). Requires --source.
    #[arg(long)]
    source_root: Option<PathBuf>,
    /// Tool to filter (auto, agy, codex, ...).
    #[arg(long, default_value = "auto", value_parser = ["auto", "agy", "antigravity", "claude", "codex", "copilot", "cursor", "freebuff", "gemini", "grok", "kilo", "kiro", "mcode", "opencode", "qwen", "vscode"])]
    source: String,
    /// Time cutoff (default yesterday+today; YYYY-MM-DD, RFC3339, 2d, 48h, today, yesterday).
    #[arg(long)]
    since: Option<String>,
}

pub(super) fn cmd_unfinished(format: &str, args: &UnfinishedArgs) -> i32 {
    let source_filter = if args.source == "auto" {
        None
    } else {
        match innen_core::conversation::Source::parse(&args.source) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        }
    };

    if args.all_projects {
        match innen_core::conversation::unfinished::find_all_unfinished_candidates(
            source_filter,
            args.source_root.as_deref(),
            args.since.as_deref(),
        ) {
            Ok(candidates) => {
                if is_human(format) {
                    print_coverage_summary(&source_filter);
                    if candidates.is_empty() {
                        println!("No unfinished candidate sessions found across all projects.");
                    } else {
                        println!("Unfinished candidate sessions across all projects:");
                        for c in &candidates {
                            println!(
                                "  - {} ({}, project: {}, modified: {}, confidence: {:?})",
                                c.id,
                                c.source.as_str(),
                                c.project,
                                c.modified.as_deref().unwrap_or("unknown"),
                                c.confidence
                            );
                            for r in &c.reasons {
                                println!("      * {}: {}", r.code, r.detail);
                            }
                            if let Some(ref cp) = c.checkpoint {
                                println!(
                                    "      Objective: {} [{}]",
                                    cp.objective,
                                    cp.status.as_str()
                                );
                            }
                            println!("      Resume with: innen resume {}", c.id);
                        }
                    }
                } else {
                    let coverage = store_coverage_lines(&source_filter);
                    let out = serde_json::json!({
                        "status": "ok",
                        "all_projects": true,
                        "since": args.since,
                        "count": candidates.len(),
                        "candidates": candidates,
                        "coverage": coverage
                    });
                    println!("{}", serde_json::to_string(&out).unwrap());
                }
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        }
    } else {
        let project_dir = match &args.project {
            Some(p) => p.clone(),
            None => match std::env::current_dir() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("error: failed to determine current working directory: {e}");
                    return 1;
                }
            },
        };

        match innen_core::conversation::unfinished::find_unfinished_candidates(
            &project_dir,
            source_filter,
            args.source_root.as_deref(),
            args.since.as_deref(),
        ) {
            Ok(candidates) => {
                if is_human(format) {
                    // The injected layer rides on this command: the idle sweep
                    // curates it, every session start reads it (the seamless
                    // handover contract, #1).
                    if let Some(injected) =
                        innen_core::session_retention::read_injected_context(&project_dir)
                    {
                        println!("{injected}");
                        println!();
                    }
                    print_coverage_summary(&source_filter);
                    if candidates.is_empty() {
                        println!(
                            "No unfinished candidate sessions found for project {}.",
                            project_dir.display()
                        );
                    } else {
                        println!(
                            "Unfinished candidate sessions for project {}:",
                            project_dir.display()
                        );
                        for c in &candidates {
                            println!(
                                "  - {} ({}, modified: {}, confidence: {:?})",
                                c.id,
                                c.source.as_str(),
                                c.modified.as_deref().unwrap_or("unknown"),
                                c.confidence
                            );
                            for r in &c.reasons {
                                println!("      * {}: {}", r.code, r.detail);
                            }
                            if let Some(ref cp) = c.checkpoint {
                                println!(
                                    "      Objective: {} [{}]",
                                    cp.objective,
                                    cp.status.as_str()
                                );
                            }
                            println!("      Resume with: innen resume {}", c.id);
                        }
                    }
                } else {
                    let coverage = store_coverage_lines(&source_filter);
                    let out = serde_json::json!({
                        "status": "ok",
                        "project": project_dir,
                        "since": args.since,
                        "count": candidates.len(),
                        "candidates": candidates,
                        "coverage": coverage
                    });
                    println!("{}", serde_json::to_string(&out).unwrap());
                }
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        }
    }
}

/// Coverage rows for the JSON output (same source list as the human summary).
fn store_coverage_lines(
    filter: &Option<innen_core::conversation::Source>,
) -> Vec<innen_core::conversation::unfinished::StoreCoverage> {
    innen_core::conversation::unfinished::store_coverage_report(*filter)
}

fn print_coverage_summary(filter: &Option<innen_core::conversation::Source>) {
    let coverage = innen_core::conversation::unfinished::store_coverage_report(*filter);
    let mut scanned: Vec<&str> = Vec::new();
    let mut missing = 0usize;
    let mut unsupported = 0usize;
    let mut skipped = 0usize;
    for row in &coverage {
        match row.status.as_str() {
            "scanned" => scanned.push(row.source.as_str()),
            "missing" => missing += 1,
            "not-supported" => unsupported += 1,
            _ => skipped += 1,
        }
    }
    println!(
        "Store coverage: scanned {} [{}] missing {} not-supported {} skipped {}",
        scanned.len(),
        scanned.join(", "),
        missing,
        unsupported,
        skipped
    );
}

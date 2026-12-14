#[derive(clap::Args)]
pub(super) struct HarvestArgs {
    /// Dry-run flag (accepted for compat; harvest is always a dry-run check).
    #[arg(long, default_value_t = false)]
    pub(super) check: bool,
    /// Also inventory native coding-tool sessions and their extraction gates.
    #[arg(long)]
    pub(super) coding_sessions: bool,
    /// Emit every coding-session assessment instead of a bounded summary.
    #[arg(long, requires = "coding_sessions")]
    pub(super) coding_session_details: bool,
    /// Restrict native session inventory to one source.
    #[arg(long, default_value = "auto", value_parser = ["auto", "agy", "antigravity", "claude", "codex", "copilot", "freebuff", "grok", "kilo", "kiro", "mcode", "opencode", "qwen"])]
    pub(super) source: String,
    /// Override the native store root; requires a concrete --source.
    #[arg(long, requires = "source")]
    pub(super) source_root: Option<std::path::PathBuf>,
    /// Inspect one native session for final-answer document links, including moved-file candidates.
    #[arg(long)]
    pub(super) session: Option<String>,
    /// Re-journal capped bodies for Artifact nodes whose journaled body
    /// exceeds the cap (the journal stays append-only; the derived index
    /// slims on the next `innen index rebuild`).
    #[arg(long)]
    pub(super) slim_bodies: bool,
    /// Journal one exchange node per user intent from the compact pages:
    /// the recall bridge from an agent's question to the archived
    /// conversation (intent verbatim + conclusion + page pointer).
    #[arg(long)]
    pub(super) backfill_exchanges: bool,
}

use super::util::{escape_tsv_field, is_human};
use innen_core::config::CliOverrides;

pub(super) fn cmd_ingest(
    root: &std::path::Path,
    format: &str,
    cli: &CliOverrides,
    dry_run: bool,
    budget: usize,
) -> i32 {
    // Thin call: appends + watermark advance live in
    // innen-core::harvest::ingest::run. Credential hits are reported, never
    // appended.
    let (config, warnings) = innen_core::config::load(root, cli);
    for w in &warnings {
        eprintln!("{w}");
    }
    let report = innen_core::harvest::ingest::run(root, &config);
    if is_human(format) {
        println!("added\t{}", report.added);
        if !report.skipped.is_empty() {
            println!("path\tpattern\tpreview");
            for s in &report.skipped {
                println!(
                    "{}\t{}\t{}",
                    escape_tsv_field(&s.path),
                    escape_tsv_field(&s.pattern),
                    escape_tsv_field(&s.preview)
                );
            }
        }
    } else {
        println!(
            "{}",
            serde_json::to_string(&report).expect("ingest report serializes")
        );
    }

    // Ingest and harvest are one motion: the journal just accepted the
    // session-end snapshots, so the native conversations they describe are
    // due for the evidence-gated sweep right away. The compact transcript
    // plus knowledge nodes preserve what a raw conversation meant, which is
    // why nothing but the in-progress sessions stays behind.
    let budget = (budget > 0).then_some(budget);
    let sweep_receipt = innen_core::session_retention::sweep(root, None, None, !dry_run, budget)
        .map_err(|error| error.to_string());
    match sweep_receipt {
        Ok(receipt) => {
            if is_human(format) {
                println!(
                    "sweep\ttotal {}\teligible {}\tcompacted {}\tremoved {}\tin progress {}\talready cleaned {}",
                    receipt.total,
                    receipt.eligible,
                    receipt.compactable,
                    receipt.removed,
                    receipt.in_progress,
                    receipt.already_cleaned
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string(&receipt).expect("sweep receipt serializes")
                );
            }
        }
        Err(error) => {
            eprintln!("error: {error}");
            return 1;
        }
    }
    0
}

pub(super) fn cmd_harvest(
    root: &std::path::Path,
    format: &str,
    args: &HarvestArgs,
    cli: &CliOverrides,
) -> i32 {
    if args.backfill_exchanges {
        return match innen_core::harvest::exchanges::backfill(root) {
            Ok(report) => {
                if is_human(format) {
                    println!(
                        "sessions\t{}\nexchanges\t{}\nedges\t{}\nskipped_pages\t{}",
                        report.sessions_scanned,
                        report.exchanges_journaled,
                        report.edges_journaled,
                        report.skipped_pages
                    );
                } else {
                    println!(
                        "{}",
                        serde_json::to_string(&report).expect("exchange report serializes")
                    );
                }
                0
            }
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        };
    }
    if args.slim_bodies {
        return match innen_core::harvest::ingest::slim_artifact_bodies(root) {
            Ok(report) => {
                if is_human(format) {
                    println!(
                        "slimmed\t{}\tpayload_before\t{}\tpayload_after\t{}",
                        report.slimmed, report.payload_bytes_before, report.payload_bytes_after
                    );
                } else {
                    println!(
                        "{}",
                        serde_json::to_string(&report).expect("slim report serializes")
                    );
                }
                0
            }
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        };
    }
    if let Some(session) = &args.session {
        if args.source == "auto" {
            eprintln!("error: --session requires a concrete --source");
            return 1;
        }
        return match super::delivery::inspect(args.source_root.as_deref(), &args.source, session) {
            Ok(result) => {
                if is_human(format) {
                    println!("session\t{}", session);
                    for candidate in result["delivery_candidates"]
                        .as_array()
                        .into_iter()
                        .flatten()
                    {
                        println!(
                            "candidate\t{}",
                            candidate["mentioned_path"].as_str().unwrap_or("")
                        );
                    }
                } else {
                    println!("{result}");
                }
                0
            }
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        };
    }
    // Thin call: dry-run report lives in innen-core::harvest (never appends,
    // never advances the watermark). Core structs serialize in field order,
    // which is the JSON wire order.
    let (config, warnings) = innen_core::config::load(root, cli);
    for w in &warnings {
        eprintln!("{w}");
    }
    let report = innen_core::harvest::check(root, &config);
    if args.coding_sessions {
        if args.source_root.is_some() && args.source == "auto" {
            eprintln!("error: --source-root requires a concrete --source");
            return 1;
        }
        let source = if args.source == "auto" {
            None
        } else {
            match innen_core::conversation::Source::parse(&args.source) {
                Ok(source) => Some(source),
                Err(error) => {
                    eprintln!("error: {error}");
                    return 1;
                }
            }
        };
        match innen_core::session_retention::inventory(root, source, args.source_root.as_deref()) {
            Ok(sessions) => {
                if args.coding_session_details && is_human(format) {
                    println!("source\tsession\tmodified\teligible\tbytes\tblockers");
                    for session in sessions {
                        println!(
                            "{}\t{}\t{}\t{}\t{}\t{}",
                            escape_tsv_field(&session.source),
                            escape_tsv_field(&session.session_id),
                            escape_tsv_field(session.modified.as_deref().unwrap_or("unknown")),
                            session.eligible,
                            session.source_bytes,
                            escape_tsv_field(&session.blockers.join("; ")),
                        );
                    }
                } else if args.coding_session_details {
                    println!(
                        "{}",
                        serde_json::to_string(&serde_json::json!({
                            "inbox": report,
                            "coding_sessions": sessions,
                        }))
                        .expect("harvest session report serializes")
                    );
                } else {
                    let summary = innen_core::session_retention::summarize_inventory(&sessions);
                    if is_human(format) {
                        println!(
                            "coding sessions\t{}\neligible\t{}\neligible bytes\t{}",
                            summary.total, summary.eligible, summary.eligible_bytes
                        );
                        for (source, counts) in summary.by_source {
                            println!(
                                "source\t{}\t{}\t{}",
                                escape_tsv_field(&source),
                                counts.total,
                                counts.eligible
                            );
                        }
                        for (code, count) in summary.blocker_codes {
                            println!("blocker\t{}\t{}", escape_tsv_field(&code), count);
                        }
                    } else {
                        println!(
                            "{}",
                            serde_json::to_string(&serde_json::json!({
                                "inbox": report,
                                "coding_sessions": summary,
                            }))
                            .expect("harvest session summary serializes")
                        );
                    }
                }
                return 0;
            }
            Err(error) => {
                eprintln!("error: {error}");
                return 1;
            }
        }
    }
    if is_human(format) {
        println!("id\tstatus\tpath");
        for tap in &report.taps {
            for f in &tap.new_files {
                println!(
                    "{}\tnew\t{}",
                    escape_tsv_field(&tap.id),
                    escape_tsv_field(f)
                );
            }
            for s in &tap.skipped {
                println!(
                    "{}\tskipped\t{}",
                    escape_tsv_field(&tap.id),
                    escape_tsv_field(s)
                );
            }
        }
    } else {
        println!(
            "{}",
            serde_json::to_string(&report).expect("harvest report serializes")
        );
    }
    0
}

// P2 `harvest --check`: dry-run only (no appends, no watermark advance).

use super::{
    artifact::ArtifactOp,
    checkpoint::CheckpointArgs,
    compress::CompressArgs,
    config::ConfigOp,
    constraint::ConstraintOp,
    conversation::ConversationArgs,
    graph::GraphOp,
    harvest::HarvestArgs,
    hook::HookArgs,
    index::IndexOp,
    middleware::MiddlewareArgs,
    navigation::{ProjectArgs, TimelineArgs},
    pickup::PickupArgs,
    query::QueryArgs,
    resume::ResumeArgs,
    retention::RetentionArgs,
    trace::TraceArgs,
    unfinished::UnfinishedArgs,
};

#[derive(clap::Subcommand)]
pub(super) enum Commands {
    /// Read a local conversation by UUID without ingesting it.
    #[command(visible_alias = "read")]
    Conversation(ConversationArgs),
    /// Resume a conversation into working context with compact factoring.
    Resume(ResumeArgs),
    /// Record, show, or list progress checkpoints in append-only storage outside Git.
    Checkpoint(CheckpointArgs),
    /// Compress a conversation transcript into semantic representation for RAG and handoff.
    Compress(CompressArgs),
    /// Discover recent unfinished candidate conversations across coding agents.
    Unfinished(UnfinishedArgs),
    /// Pick up an unambiguous unfinished conversation with exact continuation instructions.
    Pickup(PickupArgs),
    /// Ranked query over the journal (replay + FTS + graph BFS).
    Query(QueryArgs),
    /// Typed graph writes (journal appends).
    Graph {
        #[command(subcommand)]
        op: GraphOp,
    },
    /// Record the user's binding requirements so a later task sees them.
    Constraint {
        #[command(subcommand)]
        op: ConstraintOp,
    },
    /// Derived index maintenance.
    Index {
        #[command(subcommand)]
        op: IndexOp,
    },
    /// Report-only health checks (exit 0/1/2).
    Doctor,
    /// Persisted config get/set (machine.json layer).
    Config {
        #[command(subcommand)]
        op: ConfigOp,
    },
    /// Print shell completions to stdout.
    Completions {
        /// Shell to generate completions for.
        #[arg(value_parser = ["bash", "zsh", "fish", "powershell"])]
        shell: String,
    },
    /// Short navigation text.
    Guide,
    /// Journal counts.
    Status,
    /// Journal history in order.
    Timeline(TimelineArgs),
    /// What remains across projects, or in one project; expand evidence on demand.
    Project(ProjectArgs),
    /// Profile page render from profile/profile.toml.
    Profile,
    /// Content-addressed artifact writes.
    Artifact {
        #[command(subcommand)]
        op: ArtifactOp,
    },
    /// Dry-run harvest check over `00-inbox/harvest`.
    Harvest(HarvestArgs),
    /// Agent stop hooks: install config, snapshot on stop, list pending.
    Hook(HookArgs),
    /// Ingest new inbox files into the journal, then run the retention sweep:
    /// every closed session is compacted, attested and purged; sessions still
    /// in progress are kept.
    Ingest {
        /// Import and triage only: report what the sweep would compact and
        /// purge without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Process at most this many sessions this invocation (0 = all).
        /// Bounded slices keep the background sweep below thermal and I/O
        /// limits while the machine is doing other work.
        #[arg(long, default_value_t = 40)]
        budget: usize,
    },
    /// Inventory, attest, and evidence-gate native coding-session retention.
    Retention(RetentionArgs),
    /// Prepare a bounded offline context packet from caller-selected JSON.
    Middleware(MiddlewareArgs),
    /// Trace knowledge clues through graph provenance to source records.
    Trace(TraceArgs),
    /// Synchronize wiki pages and their explicit source relationships.
    Wiki {
        #[command(subcommand)]
        op: WikiOp,
    },
}

#[derive(clap::Subcommand)]
pub(super) enum WikiOp {
    /// Append changed wiki metadata and managed source edges to the graph.
    Sync {
        /// Also process markdown files in 03-output/projects/ with wiki-like frontmatter.
        #[arg(long)]
        include_outputs: bool,
    },
    /// Audit all source references in wiki pages and 03-output markdown for existence and drift.
    Verify {
        /// Also check markdown files in 03-output/projects/ with wiki-like frontmatter.
        #[arg(long)]
        include_outputs: bool,
        /// Report drift when source file hash differs from artifact/wiki content hash.
        #[arg(long)]
        check_drift: bool,
    },
}

//! Shared tantivy schema + CJK tokenizer.
//!
//! [`schema`] defines the `body` TEXT field indexed with the [`INNEN_CJK`]
//! tokenizer and the `id` STORED field. [`ensure_tokenizer`] registers the
//! analyzer on an [`tantivy::Index`]'s tokenizer manager; call it once at
//! index build before indexing — the same `Index` then serves searching
//! (registration is idempotent, manager is shared).
//! tantivy 0.24 ships no jieba tokenizer, so [`JiebaTokenizer`] bridges
//! `jieba-rs` (`cut_for_search`, HMM on) into a [`tantivy::tokenizer`]
//! [`Tokenizer`](tantivy::tokenizer::Tokenizer) with jieba char offsets
//! mapped back to byte offsets.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tantivy::schema::{Schema, TextFieldIndexing, TextOptions, STORED};
use tantivy::tokenizer::{LowerCaser, TextAnalyzer, Token, TokenStream, Tokenizer};
use tantivy::{doc, Index};

use crate::graph::{replay_with_log, Fields};
use crate::journal::Journal;

/// Tokenizer name referenced by the `body` field's indexing options.
pub const INNEN_CJK: &str = "innen-cjk-lower";
/// The analyzer of indexes built before case was folded. Such an index names
/// it in its own schema and stays readable until the next build replaces it.
const INNEN_CJK_CASED: &str = "innen-cjk";

/// jieba-backed tantivy tokenizer behind the [`INNEN_CJK`] analyzer.
///
/// `Clone` is cheap (shared `Arc` over the loaded dict); `tokenize` uses
/// [`jieba_rs::TokenizeMode::Search`] so CJK queries match sub-word grams
/// the same way at index and query time.
#[derive(Clone, Debug, Default)]
pub struct JiebaTokenizer {
    jieba: Arc<jieba_rs::Jieba>,
}

impl JiebaTokenizer {
    /// Load the embedded jieba dict (no network, no files).
    pub fn new() -> Self {
        Self {
            jieba: Arc::new(jieba_rs::Jieba::new()),
        }
    }
}

/// Pre-tokenized stream produced by [`JiebaTokenizer`].
#[derive(Clone, Debug, Default)]
pub struct JiebaTokenStream {
    tokens: Vec<Token>,
    next_idx: usize,
    current: Token,
}

impl Tokenizer for JiebaTokenizer {
    type TokenStream<'a> = JiebaTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> JiebaTokenStream {
        // jieba reports char offsets; tantivy wants byte offsets.
        let mut byte_of_char: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
        byte_of_char.push(text.len());
        let mut tokens = Vec::new();
        for (position, jt) in self
            .jieba
            .tokenize(text, jieba_rs::TokenizeMode::Search, true)
            .iter()
            .enumerate()
        {
            if jt.word.is_empty() {
                continue;
            }
            // Skip out-of-range or degenerate zero-width offsets instead of
            // clamping: emitting a zero-width token would pollute the index.
            let (Some(offset_from), Some(offset_to)) = (
                byte_of_char.get(jt.start).copied(),
                byte_of_char.get(jt.end).copied(),
            ) else {
                continue;
            };
            if offset_from >= offset_to {
                continue;
            }
            tokens.push(Token {
                offset_from,
                offset_to,
                position,
                text: jt.word.to_string(),
                position_length: 1,
            });
        }
        JiebaTokenStream {
            tokens,
            next_idx: 0,
            current: Token::default(),
        }
    }
}

impl TokenStream for JiebaTokenStream {
    fn advance(&mut self) -> bool {
        let Some(next) = self.tokens.get(self.next_idx) else {
            return false;
        };
        self.current = next.clone();
        self.next_idx += 1;
        true
    }

    fn token(&self) -> &Token {
        &self.current
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.current
    }
}

/// Shared schema: `body` TEXT indexed with [`INNEN_CJK`], `id` STORED
/// (retrieved from hits, never queried directly; id lookup is the
/// substring seed in [`crate::query`]).
pub fn schema() -> Schema {
    let mut builder = Schema::builder();
    let body_options = TextOptions::default()
        .set_indexing_options(TextFieldIndexing::default().set_tokenizer(INNEN_CJK));
    builder.add_text_field("body", body_options);
    builder.add_text_field("id", STORED);
    builder.build()
}

/// Register (idempotent) the [`INNEN_CJK`] analyzer on `index`.
/// Call once at index build before indexing; searching reuses the same manager.
pub fn ensure_tokenizer(index: &tantivy::Index) {
    let jieba = JiebaTokenizer::new();
    let folded = TextAnalyzer::builder(jieba.clone())
        .filter(LowerCaser)
        .build();
    index.tokenizers().register(INNEN_CJK, folded);
    index
        .tokenizers()
        .register(INNEN_CJK_CASED, TextAnalyzer::from(jieba));
}

/// Derived index layout under `<root>/.innen/`:
///
/// - `index.redb` — redb with `events(id → raw entry JSON)`,
///   `nodes(id → node JSON)`, `edges((type, from) → JSON list of edge rows)`.
///   Edge keys join the canonical edge name and from-id with `\0`; each row
///   keeps `from`/`type`/`to`/`weight`/`valid_from`/`valid_until`/`retracted`/
///   `observed_utc` (retracted rows retained, validity unfiltered — readers
///   filter per query).
/// - `fts/` — on-disk tantivy index over materialized nodes with [`schema`]
///   + [`ensure_tokenizer`] (same contract as query's throwaway in-RAM
///     index: text is `label`, or `label + " " + body`; docs added in sorted
///     id order).
const NODES: redb::TableDefinition<&str, &str> = redb::TableDefinition::new("nodes");
const EDGES: redb::TableDefinition<&str, &str> = redb::TableDefinition::new("edges");

/// Derived-index build failure: journal I/O, filesystem I/O, tantivy, redb.
/// Corrupt `index.redb`/`fts` bytes surface here; recover via [`rebuild`].
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("journal: {0}")]
    Journal(#[from] crate::journal::JournalError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("tantivy: {0}")]
    Tantivy(#[from] tantivy::TantivyError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("redb: {0}")]
    Redb(#[from] redb::Error),
}

// redb method errors convert into `redb::Error` (one step the `#[from]`
// above cannot chain through `?` on its own); forward them so every redb
// call site keeps plain `?` while the enum stays four variants.
macro_rules! forward_redb {
    ($($ty:ty),*) => {
        $(
            impl From<$ty> for IndexError {
                fn from(e: $ty) -> Self {
                    Self::Redb(e.into())
                }
            }
        )*
    };
}

forward_redb!(
    redb::CommitError,
    redb::DatabaseError,
    redb::StorageError,
    redb::TableError,
    redb::TransactionError
);

fn redb_path(root: &Path) -> PathBuf {
    root.join(".innen").join("index.redb")
}

fn fts_path(root: &Path) -> PathBuf {
    root.join(".innen").join("fts")
}

fn nodes_identity_path(root: &Path) -> PathBuf {
    root.join(".innen").join("nodes.identity.tsv")
}

fn edges_path(root: &Path) -> PathBuf {
    root.join(".innen").join("edges.tsv")
}

fn meta_path(root: &Path) -> PathBuf {
    root.join(".innen").join("index.meta.json")
}

/// THE identity-text contract: the fields a literal seed match may hit,
/// space-joined — the exact string the replay path's admission gates read
/// after `to_lowercase()`. Lives beside [`node_searchable_text`] so the
/// sidecar and the replay path share one definition.
pub fn node_identity_text(node: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    for key in [
        "label",
        "name",
        "aliases",
        "alias",
        "path",
        "document_id",
        "revision_id",
    ] {
        match node.get(key) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => parts.push(s.clone()),
            Some(serde_json::Value::Array(values)) => parts.extend(
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            ),
            _ => {}
        }
    }
    parts.join(" ")
}

/// THE anchor-text contract: the named-entity fields (label, name, aliases,
/// alias) space-joined — what `has_entity_anchor` matches against.
pub fn node_anchor_text(node: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    for key in ["label", "name", "aliases", "alias"] {
        match node.get(key) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => parts.push(s.clone()),
            Some(serde_json::Value::Array(values)) => parts.extend(
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            ),
            _ => {}
        }
    }
    parts.join(" ")
}

/// THE searchable-text contract: the exact node fields the FTS index covers,
/// used by BOTH the `build` indexer and the query-time admission gates. It
/// lived as two drifting copies (build indexed label+body only; the replay
/// path indexed label, name, body, intent, summary, aliases, path, ids) —
/// a node findable on one path was invisible on the other. One owner now.
pub fn node_searchable_text(node: &serde_json::Value) -> String {
    let field = |key: &str| node.get(key).and_then(|v| v.as_str()).unwrap_or("");
    let mut parts: Vec<&str> = Vec::new();
    for key in [
        "label",
        "name",
        "body",
        "intent",
        "path",
        "document_id",
        "revision_id",
    ] {
        let value = field(key);
        if !value.is_empty() {
            parts.push(value);
        }
    }
    for key in ["summary", "aliases", "alias"] {
        match node.get(key) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => parts.push(s),
            Some(serde_json::Value::Array(values)) => {
                for v in values {
                    if let Some(s) = v.as_str() {
                        if !s.is_empty() {
                            parts.push(s);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    parts.join(" ")
}

/// Full replay over the journal into the derived index, published atomically.
///
/// Every artifact is built under a temporary name and renamed into place, so
/// a reader never observes a half-built index and `index.redb` is COMPACT on
/// every publication. The previous build opened the existing file and
/// overwrote keys in place: the file never shrank, its freed tree grew with
/// every rebuild, and `Database::open` itself cost 125 s on a 2.87 GB file
/// (measured 2026-12-07) before a single row was read.
///
/// The journal's raw entries are no longer copied into redb. The journal IS
/// the event store — one source of truth — and the events copy existed to
/// answer one question (is the index fresh?) that `meta.json`'s
/// `journal_len` answers from 100 bytes; the doctor's freshness check
/// walked every duplicated row on both sides to ask it.
///
/// Two sidecars carry what the query path used to parse out of 47k node
/// JSONs (59 s measured): `nodes.identity.tsv` — the per-node identity and
/// search text fields, pre-lowercased, control-char delimited — feeds the
/// literal seed scan as a plain-text stream, and `edges.tsv` (sorted by
/// from) parses in milliseconds. Field values are sanitized: \x1f (field),
/// \x1e (element) and line breaks become spaces, so a value containing
/// control characters is match-joined where the replay path would see them
/// verbatim — a boundary noted here rather than encoded around.
///
/// Replay is unfiltered (`as_of = None`, `include_expired = true`): history
/// and retracted rows are preserved in the derived files; per-query
/// filtering stays with the reader.
pub fn build(root: &Path) -> Result<(), IndexError> {
    std::fs::create_dir_all(root.join(".innen"))?;

    // Opening quarantines corrupt lines, so the build covers a clean journal.
    Journal::open(root)?;
    // Edges are held; nodes are read back one at a time as they are written.
    let (graph, nodes) = replay_with_log(root, Fields::Only(&[]), None, true)?;
    let ids = nodes.ids();
    let read_node = |id: &str| -> std::io::Result<serde_json::Value> {
        Ok(nodes.node(id)?.unwrap_or_default())
    };

    // --- redb (nodes + edges only), written to a temp file and renamed.
    let redb_tmp = root.join(".innen").join("index.redb.tmp");
    let _ = std::fs::remove_file(&redb_tmp);
    let db = redb::Builder::new()
        .set_cache_size(QUERY_CACHE_BYTES)
        .create(&redb_tmp)?;
    {
        let txn = db.begin_write()?;
        {
            let mut table = txn.open_table(NODES)?;
            for id in &ids {
                let raw = read_node(id)?.to_string();
                table.insert(*id, raw.as_str())?;
            }
        }
        {
            let mut grouped: BTreeMap<(String, String), Vec<serde_json::Value>> = BTreeMap::new();
            for edge in &graph.edges {
                grouped
                    .entry((edge.edge.to_string(), edge.from.clone()))
                    .or_default()
                    .push(serde_json::json!({
                        "from": edge.from,
                        "type": edge.edge.to_string(),
                        "to": edge.to,
                        "weight": edge.weight,
                        "valid_from": edge.valid_from,
                        "valid_until": edge.valid_until,
                        "retracted": edge.retracted,
                        "observed_utc": edge.observed_utc,
                        "provenance": edge.provenance,
                    }));
            }
            let mut table = txn.open_table(EDGES)?;
            for ((ty, from), list) in &grouped {
                let key = format!("{ty}\0{from}");
                let raw = serde_json::to_string(list).expect("edge list serializes");
                table.insert(key.as_str(), raw.as_str())?;
            }
        }
        txn.commit()?;
    }
    drop(db);
    std::fs::rename(&redb_tmp, redb_path(root))?;

    // --- identity sidecar: one line per node, fields in fixed order, all
    // --- pre-lowercased — and STREAMED: every column's text flows through
    // --- lowercase+sanitize in bounded windows straight into the writer, so
    // --- a giant node's body (the 438 MB rescue session) never materializes
    // --- as a second full-size string. The small-field whole-string path and
    // --- the windowed path produce identical bytes (per-char transforms;
    // --- the one known seam is Greek final-sigma context at a window edge,
    // --- documented here rather than encoded around).
    let identity_tmp = root.join(".innen").join("nodes.identity.tsv.tmp");
    {
        use std::io::Write as _;
        const WINDOW: usize = 4 * 1024 * 1024;

        /// One node field as its string parts (a string field is one part;
        /// an array field is one part per non-empty element) — the same
        /// part rules the replay path's text contracts apply.
        fn field_parts<'a>(node: &'a serde_json::Value, key: &str) -> Vec<&'a str> {
            match node.get(key) {
                Some(serde_json::Value::String(s)) if !s.is_empty() => vec![s.as_str()],
                Some(serde_json::Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .collect(),
                _ => Vec::new(),
            }
        }

        /// Stream one text through lowercase+sanitize in bounded windows.
        fn write_streamed(out: &mut dyn std::io::Write, text: &str) -> std::io::Result<()> {
            let mut start = 0usize;
            while start < text.len() {
                let mut end = (start + WINDOW).min(text.len());
                while end < text.len() && !text.is_char_boundary(end) {
                    end -= 1;
                }
                if end == start {
                    end = text
                        .get(start..)
                        .and_then(|slice| {
                            slice
                                .char_indices()
                                .nth(1)
                                .map(|(offset, _)| start + offset)
                        })
                        .unwrap_or(text.len());
                }
                let lowered = text[start..end].to_lowercase();
                let sanitized = lowered.replace(['\x1f', '\x1e', '\n', '\r'], " ");
                out.write_all(sanitized.as_bytes())?;
                start = end;
            }
            Ok(())
        }

        /// One column: the parts joined by `sep`, every part streamed. The
        /// separator lands only BETWEEN non-empty parts — `join` semantics.
        fn write_column(
            out: &mut dyn std::io::Write,
            parts: Vec<&str>,
            sep: &str,
        ) -> std::io::Result<()> {
            let mut first = true;
            for part in parts {
                if part.is_empty() {
                    continue;
                }
                if first {
                    first = false;
                } else {
                    out.write_all(sep.as_bytes())?;
                }
                write_streamed(out, part)?;
            }
            Ok(())
        }

        fn field_sep(out: &mut dyn std::io::Write) -> std::io::Result<()> {
            out.write_all(b"\x1f")
        }

        let mut out = std::io::BufWriter::new(std::fs::File::create(&identity_tmp)?);
        for id in &ids {
            let node = &read_node(id)?;
            let identity_parts: Vec<&str> = [
                "label",
                "name",
                "aliases",
                "alias",
                "path",
                "document_id",
                "revision_id",
            ]
            .iter()
            .flat_map(|key| field_parts(node, key))
            .collect();
            let anchor_parts: Vec<&str> = ["label", "name", "aliases", "alias"]
                .iter()
                .flat_map(|key| field_parts(node, key))
                .collect();
            // The searchable text (body included) is deliberately NOT a
            // column: it is the payload mass, and the scan only needs it for
            // the few nodes a query already matched — those point-read redb.
            // Carrying it here made every query stream the whole body mass.

            // The id keeps its ORIGINAL case and bypasses the streaming
            // lowercase: it is the redb lookup key the scan's candidates
            // must round-trip through. (A lowercased id made every
            // mixed-case candidate vanish from its own graph.) Ids are
            // validated strings — no control characters to sanitize.
            out.write_all(id.as_bytes())?;
            field_sep(&mut out)?;
            write_column(&mut out, field_parts(node, "label"), "\x1e")?;
            field_sep(&mut out)?;
            write_column(&mut out, field_parts(node, "name"), "\x1e")?;
            field_sep(&mut out)?;
            write_column(&mut out, field_parts(node, "aliases"), "\x1e")?;
            field_sep(&mut out)?;
            write_column(&mut out, field_parts(node, "alias"), "\x1e")?;
            field_sep(&mut out)?;
            write_column(&mut out, field_parts(node, "path"), "\x1e")?;
            field_sep(&mut out)?;
            write_column(&mut out, field_parts(node, "document_id"), "\x1e")?;
            field_sep(&mut out)?;
            write_column(&mut out, field_parts(node, "revision_id"), "\x1e")?;
            field_sep(&mut out)?;
            write_column(&mut out, identity_parts, " ")?;
            field_sep(&mut out)?;
            write_column(&mut out, anchor_parts, " ")?;
            writeln!(out)?;
        }
        out.flush()?;
    }
    std::fs::rename(&identity_tmp, nodes_identity_path(root))?;

    // --- edges sidecar: sorted by from, parsed per query in milliseconds.
    let edges_tmp = root.join(".innen").join("edges.tsv.tmp");
    {
        use std::io::Write as _;
        let sanitize = |s: String| s.replace(['\t', '\n', '\r'], " ");
        let mut sorted: Vec<&crate::graph::StoredEdge> = graph.edges.iter().collect();
        sorted.sort_by(|a, b| a.from.cmp(&b.from).then_with(|| a.to.cmp(&b.to)));
        let mut out = std::io::BufWriter::new(std::fs::File::create(&edges_tmp)?);
        for edge in sorted {
            writeln!(
                out,
                "{}",
                [
                    sanitize(edge.from.clone()),
                    sanitize(edge.edge.to_string()),
                    sanitize(edge.to.clone()),
                    edge.weight.map(|w| w.to_string()).unwrap_or_default(),
                    sanitize(edge.valid_from.clone()),
                    edge.valid_until.clone().unwrap_or_default(),
                    if edge.retracted { "1" } else { "0" }.to_string(),
                    sanitize(edge.observed_utc.clone()),
                    edge.provenance.clone().unwrap_or_default(),
                ]
                .join("\t")
            )?;
        }
        out.flush()?;
    }
    std::fs::rename(&edges_tmp, edges_path(root))?;

    // --- meta.json: the freshness facts, read without opening the redb.
    // The hash lets the doctor detect a same-length journal REWRITE (the
    // journal is append-only by contract; a mutation is corruption), which a
    // byte length alone cannot see. Per-QUERY staleness stays on the cheap
    // byte length; content verification is the doctor's offline job.
    let journal_len = journal_file_len(root);
    let journal_sha256 = crate::ids::sha256_file(&crate::journal::journal_file(root))
        .unwrap_or_else(|_| crate::ids::sha256_hex(&[]));
    let meta = serde_json::json!({
        "journal_len": journal_len,
        "journal_sha256": journal_sha256,
        "built_at_utc": crate::journal::observed_utc_now(),
        "node_count": ids.len(),
    });
    let meta_tmp = root.join(".innen").join("index.meta.json.tmp");
    std::fs::write(&meta_tmp, serde_json::to_vec(&meta)?)?;
    std::fs::rename(&meta_tmp, meta_path(root))?;

    // --- tantivy, built into a temp directory and swapped into place.
    let index_schema = schema();
    let body_field = index_schema.get_field("body").expect("schema defines body");
    let id_field = index_schema.get_field("id").expect("schema defines id");
    let fts_tmp = root.join(".innen").join("fts.tmp");
    let _ = std::fs::remove_dir_all(&fts_tmp);
    std::fs::create_dir_all(&fts_tmp)?;
    let index = Index::create_in_dir(&fts_tmp, index_schema)?;
    ensure_tokenizer(&index);
    {
        let mut writer = index.writer(15_000_000)?;
        for id in &ids {
            let text = node_searchable_text(&read_node(id)?);
            writer.add_document(doc!(
                body_field => text,
                id_field => *id,
            ))?;
        }
        writer.commit()?;
    }
    let fts = fts_path(root);
    match std::fs::remove_dir_all(&fts) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    std::fs::rename(&fts_tmp, &fts)?;
    Ok(())
}

/// Drop derived index files (`index.redb` + `fts/`, missing files are fine)
/// and [`build`] again from the journal (untouched — it is the source of
/// truth). This is the recovery path for corrupt derived bytes.
///
/// A crash between the remove step and the end of [`build`] leaves total
/// derived loss (no `index.redb`, no `fts/`) until the next build completes;
/// this is acceptable because the journal is the source of truth and the next
/// build restores everything.
///
/// The build itself is two-phase and non-atomic: the redb transaction commits
/// first, then the tantivy writer commits. A crash in between can leave a new
/// redb beside a stale `fts/` until the next build converges them.
///
/// `build` reuses an existing `fts/` via `open_in_dir`, falling back to
/// `create` only when open fails; a corrupt-but-openable `fts/` may not
/// self-heal. Removing `fts/` first (as done here) is the reliable recovery
/// path.
pub fn rebuild(root: &Path) -> Result<(), IndexError> {
    match std::fs::remove_file(redb_path(root)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    match std::fs::remove_dir_all(fts_path(root)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    build(root)
}

/// The full-text index on disk, when it covers the journal as it is now.
pub(crate) fn fresh_fts(root: &Path) -> Option<Index> {
    if DerivedMeta::read(root)?.journal_len != journal_file_len(root) {
        return None;
    }
    let fts = Index::open_in_dir(fts_path(root)).ok()?;
    ensure_tokenizer(&fts);
    Some(fts)
}

/// The journal's current byte length (0 when the journal is absent — a
/// fresh knowledge base has nothing to be stale against).
fn journal_file_len(root: &Path) -> u64 {
    root.join(".innen")
        .join("journal.jsonl")
        .metadata()
        .map(|m| m.len())
        .unwrap_or(0)
}

/// The derived index, read LAZILY: nothing loads the whole graph. Node
/// payloads point-read from redb (parsed once per id, memoized); the literal
/// seed scan streams `nodes.identity.tsv` as plain text; edges parse from
/// `edges.tsv` (thousands of rows, milliseconds); `meta.json` carries the
/// freshness facts. The full-graph load this replaces iterated and parsed
/// every row on every query — 59 s for 47,319 nodes, measured 2026-12-07 —
/// on top of a 125 s redb open that the atomic-republish build fixed.
pub struct LazyGraph {
    pub meta: DerivedMeta,
    pub fts: Index,
    pub nodes: NodeView,
}

/// The build facts (`meta.json`): the journal byte length this build covers
/// and the node count the seed scans need for term weighting.
#[derive(Debug, Clone)]
pub struct DerivedMeta {
    pub journal_len: u64,
    pub node_count: u64,
}

impl DerivedMeta {
    fn read(root: &Path) -> Option<DerivedMeta> {
        let raw = std::fs::read(meta_path(root)).ok()?;
        let value: serde_json::Value = serde_json::from_slice(&raw).ok()?;
        Some(DerivedMeta {
            journal_len: value.get("journal_len")?.as_u64()?,
            node_count: value.get("node_count")?.as_u64()?,
        })
    }
}

/// Point reads into the redb node table, parsed once per id and memoized.
/// The query pipeline touches a bounded candidate set, so a full-graph
/// parse is pure waste; a cold point read costs a few B-tree pages.
pub struct NodeView {
    db: redb::ReadOnlyDatabase,
    cache: std::sync::Mutex<
        std::collections::HashMap<String, Option<std::sync::Arc<serde_json::Value>>>,
    >,
}

/// A query point-reads a bounded candidate set; redb's default is 1 GiB.
/// A build is bounded the same way.
const QUERY_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// How long a query waits for another process to finish repairing the index.
const REPAIR_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Open the index for reading, shared with every other query.
///
/// A writable open takes an exclusive lock, so concurrent queries lost the
/// index. It also marks the file as needing repair until a clean close, which
/// a killed or exiting process never does, and a read-only open refuses such
/// a file. One process then repairs it with a single writable open and close;
/// the others wait. Read-only opens never set the mark again.
fn open_shared(path: &Path) -> Option<redb::ReadOnlyDatabase> {
    let deadline = std::time::Instant::now() + REPAIR_WAIT;
    let mut builder = redb::Builder::new();
    builder.set_cache_size(QUERY_CACHE_BYTES);
    let mut repaired = false;
    loop {
        match builder.open_read_only(path) {
            Ok(db) => return Some(db),
            Err(redb::DatabaseError::RepairAborted) if !repaired => match builder.open(path) {
                Ok(db) => {
                    drop(db);
                    repaired = true;
                    continue;
                }
                Err(redb::DatabaseError::DatabaseAlreadyOpen) => {}
                Err(_) => return None,
            },
            Err(redb::DatabaseError::DatabaseAlreadyOpen) => {}
            Err(_) => return None,
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

impl NodeView {
    fn open(root: &Path) -> Option<NodeView> {
        let db = open_shared(&redb_path(root))?;
        Some(NodeView {
            db,
            cache: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// The node payloads for many ids in ONE read transaction. The query
    /// pipeline's first touch (the FTS admission loop) batch-loads its hit
    /// set here: per-id transactions cost ~7 ms each on this store, which
    /// put 93 hits at 663 ms — more than the whole rest of the query.
    pub fn get_many(
        &self,
        ids: &[String],
    ) -> std::collections::HashMap<String, Option<std::sync::Arc<serde_json::Value>>> {
        use redb::ReadableDatabase as _;
        let mut out: std::collections::HashMap<String, Option<std::sync::Arc<serde_json::Value>>> =
            std::collections::HashMap::new();
        let mut misses: Vec<&String> = Vec::new();
        if let Ok(cache) = self.cache.lock() {
            for id in ids {
                if let Some(cached) = cache.get(id) {
                    out.insert((*id).clone(), cached.clone());
                } else {
                    misses.push(id);
                }
            }
        }
        if !misses.is_empty() {
            let loaded = (|| -> Option<std::collections::HashMap<String, Option<std::sync::Arc<serde_json::Value>>>> {
                let txn = self.db.begin_read().ok()?;
                let table = txn.open_table(NODES).ok()?;
                let mut loaded = std::collections::HashMap::new();
                for id in &misses {
                    let parsed = table
                        .get(id.as_str())
                        .ok()
                        .flatten()
                        .and_then(|value| serde_json::from_str::<serde_json::Value>(value.value()).ok())
                        .map(std::sync::Arc::new);
                    loaded.insert((*id).clone(), parsed);
                }
                Some(loaded)
            })()
            .unwrap_or_default();
            if let Ok(mut cache) = self.cache.lock() {
                for (id, parsed) in &loaded {
                    cache.insert(id.clone(), parsed.clone());
                }
            }
            out.extend(loaded);
        }
        out
    }

    /// The node payload for `id`, or None when the graph does not hold it.
    pub fn get(&self, id: &str) -> Option<std::sync::Arc<serde_json::Value>> {
        if let Ok(cache) = self.cache.lock() {
            if let Some(cached) = cache.get(id) {
                return cached.clone();
            }
        }
        use redb::ReadableDatabase as _;
        let parsed = (|| -> Option<std::sync::Arc<serde_json::Value>> {
            let txn = self.db.begin_read().ok()?;
            let table = txn.open_table(NODES).ok()?;
            let value = table.get(id).ok()??;
            let node = serde_json::from_str::<serde_json::Value>(value.value()).ok()?;
            Some(std::sync::Arc::new(node))
        })();
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(id.to_string(), parsed.clone());
        }
        parsed
    }
}

/// One `nodes.identity.tsv` record: the per-node fields the literal seed
/// scan matches against, pre-lowercased at build. `aliases` splits back
/// into elements on \x1e so per-element admission checks stay exact.
#[derive(Debug, Clone)]
pub struct IdentityLine {
    pub id: String,
    pub label: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub alias: String,
    pub path: String,
    pub document_id: String,
    pub revision_id: String,
    pub identity: String,
    pub anchor: String,
}

fn parse_identity_line(line: &str) -> Option<IdentityLine> {
    let mut fields = line.split('\x1f');
    let id = fields.next()?.to_string();
    if id.is_empty() {
        return None;
    }
    let next = |fields: &mut std::str::Split<'_, char>| fields.next().map(str::to_string);
    let label = next(&mut fields)?;
    let name = next(&mut fields)?;
    let aliases: Vec<String> = next(&mut fields)?
        .split('\x1e')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let alias = next(&mut fields)?;
    let path = next(&mut fields)?;
    let document_id = next(&mut fields)?;
    let revision_id = next(&mut fields)?;
    let identity = next(&mut fields)?;
    let anchor = next(&mut fields)?;
    Some(IdentityLine {
        id,
        label,
        name,
        aliases,
        alias,
        path,
        document_id,
        revision_id,
        identity,
        anchor,
    })
}

/// Stream every identity record in id order. The scan visits all of them —
/// plain text, no JSON parsing — which is the whole point of the sidecar.
pub fn for_each_identity_line(
    root: &Path,
    visit: &mut dyn FnMut(IdentityLine),
) -> std::io::Result<u64> {
    use std::io::BufRead as _;
    let file = std::fs::File::open(nodes_identity_path(root))?;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    // One reused buffer: the sidecar's largest line (a giant node's
    // searchable text) is read into the same allocation on every pass
    // instead of re-growing a fresh String per line.
    let mut buf: Vec<u8> = Vec::with_capacity(1 << 20);
    let mut count = 0u64;
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
            buf.pop();
        }
        if buf.is_empty() {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        if let Some(record) = parse_identity_line(line) {
            count += 1;
            visit(record);
        }
    }
    Ok(count)
}

/// Every stored edge row, parsed from the sidecar in milliseconds. Rows are
/// UNFILTERED (validity/retraction stay with the reader, exactly like
/// journal replay); unknown edge names deserialize with replay's tolerance.
pub fn load_edges(root: &Path) -> std::io::Result<Vec<crate::graph::StoredEdge>> {
    use std::io::BufRead as _;
    let file = std::fs::File::open(edges_path(root))?;
    let mut edges = Vec::new();
    for line in std::io::BufReader::new(file).lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split('\t');
        let from = fields.next().unwrap_or("").to_string();
        let ty = fields.next().unwrap_or("");
        let to = fields.next().unwrap_or("").to_string();
        let weight = fields.next().unwrap_or("").parse::<f32>().ok();
        let valid_from = fields.next().unwrap_or("").to_string();
        let valid_until = fields.next().unwrap_or("").to_string();
        let valid_until = (!valid_until.is_empty()).then_some(valid_until);
        let retracted = fields.next().unwrap_or("0") == "1";
        let observed_utc = fields.next().unwrap_or("").to_string();
        let provenance = fields.next().unwrap_or("").to_string();
        let provenance = (!provenance.is_empty()).then_some(provenance);
        let edge_type = ty
            .parse::<crate::graph::EdgeType>()
            .unwrap_or_else(|never| match never {});
        if from.is_empty() || to.is_empty() {
            continue;
        }
        edges.push(crate::graph::StoredEdge {
            from,
            edge: edge_type,
            to,
            weight,
            valid_from,
            valid_until,
            retracted,
            observed_utc,
            provenance,
        });
    }
    Ok(edges)
}

type QueryGraphCache = Option<(
    (u64, std::time::SystemTime, u64, std::time::SystemTime),
    std::sync::Arc<LazyGraph>,
)>;

fn query_graph_cache_slot() -> &'static std::sync::Mutex<QueryGraphCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<QueryGraphCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// The lazy derived graph cached against the derived files' own state: an
/// `innen index rebuild` replaces `index.redb` and `index.meta.json`, the
/// key changes, and the next query reopens. Journal growth does NOT
/// invalidate the cache — staleness is reported per query (the
/// `index_stale` payload field in task_entry) instead of forcing a reload
/// into the query's latency budget.
pub fn query_graph_cached(root: &Path) -> Option<std::sync::Arc<LazyGraph>> {
    let timing = std::env::var("INNEN_TIMING").is_ok();
    let mut stage = std::time::Instant::now();
    let mut log_stage = |label: &str| {
        if timing {
            eprintln!("timing: {label} = {:?}", stage.elapsed());
            stage = std::time::Instant::now();
        }
    };
    let redb_meta = std::fs::metadata(redb_path(root)).ok()?;
    let meta_path_meta = std::fs::metadata(meta_path(root)).ok()?;
    let key = (
        redb_meta.len(),
        redb_meta.modified().ok()?,
        meta_path_meta.len(),
        meta_path_meta.modified().ok()?,
    );
    {
        let guard = query_graph_cache_slot().lock().ok()?;
        if let Some((cached_key, graph)) = guard.as_ref() {
            if *cached_key == key {
                return Some(graph.clone());
            }
        }
    }
    let meta = DerivedMeta::read(root)?;
    let fts = Index::open_in_dir(fts_path(root)).ok()?;
    ensure_tokenizer(&fts);
    log_stage("fts open");
    let nodes = NodeView::open(root)?;
    log_stage("redb open");
    let graph = std::sync::Arc::new(LazyGraph { meta, fts, nodes });
    if let Ok(mut guard) = query_graph_cache_slot().lock() {
        *guard = Some((key, graph.clone()));
    }
    Some(graph)
}

/// The largest journal a query may replay in memory. A replay costs more than
/// twice the journal's size, and queries run concurrently.
const REPLAY_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// Refuse a replay that could exhaust the host; the index is the way in.
pub(crate) fn check_replay_size(root: &Path) -> Result<(), String> {
    check_replay_len(journal_file_len(root))
}

fn check_replay_len(len: u64) -> Result<(), String> {
    if len <= REPLAY_LIMIT_BYTES {
        return Ok(());
    }
    Err(format!(
        "query index unavailable and the journal ({} MiB) is too large to replay in memory; \
         run one `innen index rebuild` while the machine is idle, then retry",
        len >> 20
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Requests are lowercased, so text that was indexed as written was only
    /// found when it happened to be lowercase already.
    #[test]
    fn full_text_search_ignores_case() {
        let index = Index::create_in_ram(schema());
        ensure_tokenizer(&index);
        let body = index.schema().get_field("body").unwrap();
        let mut writer = index.writer(15_000_000).unwrap();
        writer
            .add_document(doc!(body => "VPN 連線 Timeout"))
            .unwrap();
        writer.commit().unwrap();
        let parser = tantivy::query::QueryParser::for_index(&index, vec![body]);
        let searcher = index.reader().unwrap().searcher();
        for text in ["vpn", "VPN", "timeout", "連線"] {
            let query = parser.parse_query(text).unwrap();
            let hits = searcher.search(&query, &tantivy::collector::Count).unwrap();
            assert_eq!(hits, 1, "{text}");
        }
    }

    #[test]
    fn concurrent_queries_share_the_index() {
        let root = fixture_root();
        build(root.path()).expect("build");
        let first = NodeView::open(root.path()).expect("first reader");
        let second = NodeView::open(root.path()).expect("second reader while the first is open");
        assert!(first.get("t:1").is_some());
        assert!(second.get("t:2").is_some());
    }

    #[test]
    fn an_index_left_open_by_a_dead_process_is_repaired_for_all_readers() {
        let root = fixture_root();
        build(root.path()).expect("build");
        // The bytes of a database that is still open for writing are what a
        // killed process leaves behind.
        let path = redb_path(root.path());
        let writer = redb::Database::open(&path).expect("writable open");
        let dirty = std::fs::read(&path).expect("read dirty bytes");
        drop(writer);
        std::fs::write(&path, dirty).expect("leave the file dirty");
        assert!(matches!(
            redb::ReadOnlyDatabase::open(&path),
            Err(redb::DatabaseError::RepairAborted)
        ));

        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let view = NodeView::open(root.path()).expect("reader");
                    assert!(view.get("t:1").is_some());
                });
            }
        });
        assert!(redb::ReadOnlyDatabase::open(&path).is_ok(), "left clean");
    }

    #[test]
    fn a_large_journal_is_never_replayed_for_a_query() {
        assert!(check_replay_len(REPLAY_LIMIT_BYTES).is_ok());
        let error = check_replay_len(1_331_971_775).unwrap_err();
        assert!(error.contains("innen index rebuild"), "{error}");
    }

    use crate::journal::Journal;
    use crate::query::{query, QueryParams};

    /// Fixture journal: 3 node.upsert + 1 edge.assert (`t:1 -FOLLOWS_UP-> t:2`,
    /// a core adjacency row so query BFS traverses it).
    fn fixture_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = Journal::open(dir.path()).expect("open");
        for (id, ty, label) in [
            ("t:1", "Task", "alpha one"),
            ("t:2", "Task", "alpha two"),
            ("p:1", "Project", "alpha project"),
        ] {
            journal
                .append(
                    "node.upsert",
                    &serde_json::json!({"id": id, "type": ty, "label": label}),
                )
                .expect("append node");
        }
        journal
            .append(
                "edge.assert",
                &serde_json::json!({
                    "from": "t:1",
                    "to": "t:2",
                    "type": "FOLLOWS_UP",
                    "valid_from": "2026-01-01T00:00:00Z",
                }),
            )
            .expect("append edge");
        dir
    }

    /// Query `t:1` (exact id-substring seed); the edge shows up as `t:2`
    /// reached at depth 1 with `why: "graph"`.
    fn query_ids(root: &Path) -> Vec<crate::query::Hit> {
        query(
            root,
            &QueryParams {
                q: "t:1".to_string(),
                as_of: None,
                limit: 20,
                include_expired: false,
            },
        )
        .expect("query")
        .hits
    }

    /// Total edge rows across every `(type, from)` list in the derived redb.
    /// Reads the `edges` table as a black box (own handle, JSON-list values).
    /// Every row read propagates via `expect`: a corrupt row fails the test
    /// instead of being silently skipped.
    fn redb_edge_count(root: &Path) -> usize {
        use redb::{ReadableDatabase as _, ReadableTable as _};
        let db = redb::ReadOnlyDatabase::open(redb_path(root)).expect("open redb");
        let txn = db.begin_read().expect("read txn");
        let table = txn.open_table(EDGES).expect("edges table");
        let mut total = 0;
        for row in table.iter().expect("iter") {
            let (_, v) = row.expect("edge row readable");
            let list =
                serde_json::from_str::<Vec<serde_json::Value>>(v.value()).expect("edge list value");
            total += list.len();
        }
        total
    }

    /// `(nodes rows, total edge rows)` in the derived redb. All reads
    /// propagate via `expect` (see [`redb_edge_count`]).
    fn redb_counts(root: &Path) -> (u64, usize) {
        use redb::{ReadableDatabase as _, ReadableTable as _, ReadableTableMetadata as _};
        let db = redb::ReadOnlyDatabase::open(redb_path(root)).expect("open redb");
        let txn = db.begin_read().expect("read txn");
        let nodes = txn
            .open_table(NODES)
            .expect("nodes table")
            .len()
            .expect("nodes len");
        let edges_table = txn.open_table(EDGES).expect("edges table");
        let mut edge_rows = 0;
        for row in edges_table.iter().expect("iter") {
            let (_, v) = row.expect("edge row readable");
            let list =
                serde_json::from_str::<Vec<serde_json::Value>>(v.value()).expect("edge list value");
            edge_rows += list.len();
        }
        (nodes, edge_rows)
    }

    /// Direct tantivy read-back from the built `fts/` dir (not the query
    /// throwaway): open the on-disk index, register the tokenizer, run `q`,
    /// return sorted `id`s. Panics on I/O/tantivy failure, so corruption
    /// surfaces as a test failure rather than an empty result.
    fn fts_ids(root: &Path, q: &str) -> Vec<String> {
        use tantivy::collector::TopDocs;
        use tantivy::query::QueryParser;
        use tantivy::schema::Value as _;
        let index_schema = schema();
        let body_field = index_schema.get_field("body").expect("schema defines body");
        let id_field = index_schema.get_field("id").expect("schema defines id");
        let index = tantivy::Index::open_in_dir(fts_path(root)).expect("open fts");
        ensure_tokenizer(&index);
        let reader = index.reader().expect("fts reader");
        let searcher = reader.searcher();
        let parser = QueryParser::for_index(&index, vec![body_field]);
        let parsed = parser.parse_query(q).expect("parse fts query");
        let top = searcher
            .search(&parsed, &TopDocs::with_limit(20).order_by_score())
            .expect("fts search");
        let mut ids = Vec::new();
        for (_, addr) in top {
            let fts_doc: tantivy::TantivyDocument = searcher.doc(addr).expect("fts doc");
            if let Some(id) = fts_doc.get_first(id_field).and_then(|v| v.as_str()) {
                ids.push(id.to_string());
            }
        }
        ids.sort();
        ids
    }

    /// True only if a direct `fts/` read finds `expect_id` for `q`; any
    /// open/parse/search error returns false. Used to prove FTS corruption
    /// actually broke read-back before rebuild.
    fn fts_read_finds(root: &Path, q: &str, expect_id: &str) -> bool {
        use tantivy::collector::TopDocs;
        use tantivy::query::QueryParser;
        use tantivy::schema::Value as _;
        let index_schema = schema();
        let Ok(body_field) = index_schema.get_field("body") else {
            return false;
        };
        let Ok(id_field) = index_schema.get_field("id") else {
            return false;
        };
        let Ok(index) = tantivy::Index::open_in_dir(fts_path(root)) else {
            return false;
        };
        ensure_tokenizer(&index);
        let Ok(reader) = index.reader() else {
            return false;
        };
        let searcher = reader.searcher();
        let parser = QueryParser::for_index(&index, vec![body_field]);
        let Ok(parsed) = parser.parse_query(q) else {
            return false;
        };
        let Ok(top) = searcher.search(&parsed, &TopDocs::with_limit(20).order_by_score()) else {
            return false;
        };
        for (_, addr) in top {
            if let Ok(fts_doc) = searcher.doc::<tantivy::TantivyDocument>(addr) {
                if fts_doc.get_first(id_field).and_then(|v| v.as_str()) == Some(expect_id) {
                    return true;
                }
            }
        }
        false
    }

    /// Overwrite every regular file under `fts/` with garbage. `rebuild`
    /// removes the whole dir, so it still recovers.
    fn corrupt_fts_files(root: &Path) {
        let mut corrupted = 0;
        let mut stack = vec![fts_path(root)];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read fts dir") {
                let path = entry.expect("fts entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.is_file() {
                    std::fs::write(&path, b"garbage-not-a-tantivy-file").expect("corrupt fts file");
                    corrupted += 1;
                }
            }
        }
        assert!(corrupted > 0, "expected fts files to corrupt");
    }

    #[test]
    fn index_corrupt_recovers() {
        let dir = fixture_root();
        build(dir.path()).expect("build");

        // Query sees the 1 edge: seed t:1 reaches t:2 at depth 1.
        let hits = query_ids(dir.path());
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].node_id, "t:1");
        assert_eq!(hits[1].node_id, "t:2");
        assert_eq!(hits[1].why, "graph");
        assert_eq!(hits[1].score, 0.5);
        assert_eq!(redb_edge_count(dir.path()), 1);
        // Direct tantivy read-back proves FTS derived state (not just redb).
        let fts_alpha = fts_ids(dir.path(), "alpha");
        assert!(
            fts_alpha.contains(&"t:1".to_string()),
            "fts must index t:1, got {fts_alpha:?}"
        );
        assert!(
            fts_alpha.contains(&"t:2".to_string()),
            "fts must index t:2, got {fts_alpha:?}"
        );
        assert!(
            fts_alpha.contains(&"p:1".to_string()),
            "fts must index p:1, got {fts_alpha:?}"
        );

        // Corrupt index.redb bytes (overwrite with garbage).
        let redb_file = redb_path(dir.path());
        std::fs::write(&redb_file, b"garbage-not-a-redb-file").expect("corrupt");
        assert!(
            redb::ReadOnlyDatabase::open(&redb_file).is_err(),
            "corruption must break redb open"
        );

        // rebuild() recovers: the edge is visible again via query, redb,
        // and direct FTS read-back.
        rebuild(dir.path()).expect("rebuild");
        let hits = query_ids(dir.path());
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].node_id, "t:1");
        assert_eq!(hits[1].node_id, "t:2");
        assert_eq!(hits[1].why, "graph");
        assert_eq!(hits[1].score, 0.5);
        assert_eq!(redb_edge_count(dir.path()), 1);
        let fts_alpha = fts_ids(dir.path(), "alpha");
        assert!(
            fts_alpha.contains(&"t:1".to_string()),
            "fts must recover t:1, got {fts_alpha:?}"
        );
        assert!(
            fts_alpha.contains(&"t:2".to_string()),
            "fts must recover t:2, got {fts_alpha:?}"
        );
        assert!(
            fts_alpha.contains(&"p:1".to_string()),
            "fts must recover p:1, got {fts_alpha:?}"
        );

        // Corrupt FTS files (garbage into every file under fts/).
        corrupt_fts_files(dir.path());
        assert!(
            !fts_read_finds(dir.path(), "alpha", "t:1"),
            "fts corruption must break direct read-back"
        );

        // rebuild() recovers FTS as well.
        rebuild(dir.path()).expect("rebuild after fts corruption");
        let fts_alpha = fts_ids(dir.path(), "alpha");
        assert!(
            fts_alpha.contains(&"t:1".to_string()),
            "fts must recover t:1 after fts corruption, got {fts_alpha:?}"
        );
        assert!(
            fts_alpha.contains(&"t:2".to_string()),
            "fts must recover t:2 after fts corruption, got {fts_alpha:?}"
        );
        assert!(
            fts_alpha.contains(&"p:1".to_string()),
            "fts must recover p:1 after fts corruption, got {fts_alpha:?}"
        );
        let hits = query_ids(dir.path());
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].node_id, "t:1");
        assert_eq!(hits[1].node_id, "t:2");
        assert_eq!(redb_edge_count(dir.path()), 1);
    }

    #[test]
    fn build_is_idempotent() {
        let dir = fixture_root();
        build(dir.path()).expect("first build");
        let counts_first = redb_counts(dir.path());
        let hits_first = query_ids(dir.path());
        let fts_first = fts_ids(dir.path(), "alpha");
        build(dir.path()).expect("second build");
        let counts_second = redb_counts(dir.path());
        let hits_second = query_ids(dir.path());
        let fts_second = fts_ids(dir.path(), "alpha");
        assert_eq!(
            counts_first, counts_second,
            "second build must converge to same row counts"
        );
        assert_eq!(
            hits_first, hits_second,
            "second build must converge to same query hits"
        );
        assert_eq!(
            fts_first, fts_second,
            "second build must converge to same fts ids"
        );
        // Fixture pins the converged state: 4 events, 3 nodes, 1 edge row.
        assert_eq!(counts_first, (3, 1));
    }

    #[test]
    fn rebuild_with_missing_files() {
        let dir = fixture_root();
        // No derived files yet: rebuild must still work (missing files fine).
        assert!(!redb_path(dir.path()).exists());
        assert!(!fts_path(dir.path()).exists());
        rebuild(dir.path()).expect("rebuild with missing files");
        let hits = query_ids(dir.path());
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].node_id, "t:1");
        assert_eq!(hits[1].node_id, "t:2");
        assert_eq!(redb_edge_count(dir.path()), 1);
        assert!(fts_read_finds(dir.path(), "alpha", "t:1"));
    }

    #[test]
    fn empty_journal_builds_empty_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        Journal::open(dir.path()).expect("open");
        build(dir.path()).expect("build empty");
        assert_eq!(redb_counts(dir.path()), (0, 0));
        assert!(
            fts_ids(dir.path(), "alpha").is_empty(),
            "empty journal must build empty fts"
        );
        assert!(
            query_ids(dir.path()).is_empty(),
            "empty journal must query empty"
        );
    }
}

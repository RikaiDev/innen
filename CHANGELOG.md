# Changelog

## [0.28.0] - 2026-12-23

### Changed

- **`innen retention sweep` decides the whole deletion itself.** It plans every
  session before it removes anything: subagent sessions go before the session
  that dispatched them, a session that dispatched others is always stored
  first, and one kept child keeps its ancestors. A dry run, one run and many
  small slices now act on the same sessions; classification used to follow the
  store as the sweep emptied it. Nothing is purged unless a turn to resume from
  was stored. Afterwards it checks that only planned sessions are gone, returns
  freed pages of a shared store to the disk when no tool has it open, and
  rebuilds the query index. The receipt (`v5`) reports `kept` reasons,
  `unplanned_gone`, `upkeep` and `index`.
- **`innen retention sweep` takes `--budget N`** like `innen ingest`. The
  default is still everything.
- **`innen harvest --backfill-exchanges` repairs packed archive pages** whose
  session has no turn to resume from.
- **Full-text search ignores case.** Requests are lowercased but the text was
  indexed as written, so a body that says `Windows` was never found by its
  words. Run `innen index rebuild` once after upgrading; an older index stays
  readable until then.
- **A node that holds the complete request is a candidate again** when a named
  entity appears only in its body. The request used to fall back to per-term
  matches and list nodes that share a single word with it.
- **`serde_json` 1.0.157 and `rusqlite` 0.44** replace versions with published
  security advisories.
- **SQLite is part of the binary.** Every machine runs the same, patched
  version instead of whatever its operating system ships.
- **No reader holds the journal in memory.** Every command that needed the
  graph read all events, copied them and folded the copy: about 3 GB per
  process on a 1.3 GB journal, so parallel queries could exhaust the host.
  Commands now fold the journal line by line and keep only the fields they
  read; `innen index rebuild` and `query --view hits` read full nodes back one
  at a time. The parsed-journal cache file is gone. `status`, `project`,
  `timeline` and `doctor` take no lock and change nothing.
- **Concurrent queries share the index** through a read-only open instead of
  losing it to an exclusive lock. An index left open by a dead process is
  repaired once. A query without a usable index refuses to replay a journal
  over 64 MiB and names `innen index rebuild` instead.
- **A purged conversation can be resumed.** `innen resume <id>` rebuilds a
  bounded context (about 24,000 characters) from the journal when no native
  store holds the session: the opening request, the closing five turns, then
  earlier turns newest first. Without an id, the project's purged
  conversations are listed next to the native candidates.
- **Exchange nodes stand on their own.** The closing five turns keep every
  answer text up to 6,000 characters each; earlier ones keep 1,500. A long
  text loses its middle instead of its end, where the state and the next step
  are. Store part wrappers and harness turns no longer use up that space.
- **A dispatch is recognised by its repeated prompt, not by message count.**
  An opencode session is dispatch noise when it has a parent, or when its only
  prompt opens like that of at least two other sessions. The old rule (five
  messages or fewer) purged short questions a person had asked and kept long
  worker runs.
- **The sweep is time-sliced, and the budget is the slice's total work.**
  `innen ingest` now takes `--budget N` (default 40; `0` means all). Each
  invocation processes at most N sessions IN TOTAL — the dispatch queue and the
  compaction queue used to take a budget each, so `--budget 40` processed 80
  sessions while the receipt promised "at most N" — records the finished ids in
  `.innen/sweep-progress.json` atomically, and the next invocation resumes past
  them. A background sweep no longer monopolises the machine for a whole batch;
  bounded slices stay under thermal and I/O limits while other work runs. The
  receipt reports `sliced` and `remaining`, and `remaining` now also counts the
  sessions a slice failed or kept, so "remaining 0" means the slice really did
  finish its work.
  Measured on the production knowledge base (2026-12-17): a `--budget 40` slice
  ran **71 s** with **1,006 MiB** peak RSS, touched exactly **40** sessions
  (20 bulk-purged, 15 compacted-and-purged, 5 refused by the evidence gate),
  and no phase took more than 49% of the slice.
- **The slice has a wall-clock bound.** The budget is a session count; the
  contract is a bounded background job (40 sessions in ≤ 600 s, measured). A
  slice therefore stops scheduling new work after 15 s per budgeted session,
  and the aggregate workers yield to memory pressure between deletes instead of
  running a burst of unlinks and commits.
- **Shared-store sessions are deleted per store, not per session.** The stores
  that keep every session as rows in one file (opencode, kilo) are now purged
  with ONE `BEGIN IMMEDIATE … COMMIT` per store: one connection, one fsync for
  the whole slice, instead of one transaction — and one CLI startup — per
  session. The delete is schema-driven, so every session-keyed table is
  cleared, and the owner table comes from the store's own generation list.
  Measured on the production slice: the aggregate phase took 869 ms for 20
  sessions deleted in one transaction per store, against 14,328 ms for 40
  sessions under the per-session shape.
- **Coexistence under concurrent heavy work.** The sweep's OS-level contract
  (Darwin background class via `taskpolicy -b`, backoff on rising memory
  pressure or swap growth) had been weakened by the parallel rewrite: workers
  checked pressure only every 16 sessions and never verified the demotion.
  Pressure is now checked before every session with one cached kernel reading
  per two seconds shared by all workers, and the demotion result is recorded
  in the receipt. A background sweep needs no exclusive machine.
- **The sweep scopes a session's graph from an index, not from a journal
  rescan.** Each session's graph used to be built by scanning every journal
  event's serialized text for the session id — 1.33 GB per session, twice per
  session (compaction and purge): 42–111 s each, measured 2026-12-16. The
  journal is now parsed once and indexed by session (the node id, the edge
  endpoints and `payload.session_id` — the fields `materialize` reads), and a
  session's graph is projected from that index; the knowledge nodes a receipt
  names are pulled in by id. A `--budget 5` slice on the production knowledge
  base went from **747 s to 139 s**, and per-session graph time from
  42,698–107,717 ms to 0–36 ms. The journal's raw lines are dropped as they
  are parsed, so the 1.3 GB of text never sits in memory beside the graph.

### Fixed

- **On Linux the sweep's JSON started with a line from `renice`.** Helper
  programs no longer share this program's standard output.
- **An exchange node was written twice, and the second write dropped the
  answer.** Compaction upserted the same id again with only the first line of
  the response. There is one writer now, and a failed write refuses the
  compaction, so the native session is kept.
- **A dashed project directory was recorded with slashes** (`my-app` became
  `my/app`), so its conversations never matched the project. The path now
  comes from the transcript's own `cwd`.
- **The background-class demotion never ran: `taskpolicy` was hardcoded to
  `/usr/bin/taskpolicy`, but macOS ships it at `/usr/sbin/taskpolicy`.** Every
  prior sweep ran at full priority (measured 2026-12-15: 15 minutes at
  672 MB/s starving the opencode server). The demotion now tries both paths
  plus PATH, a unit test calls the real tool, and when no path works the
  sweep imposes a userspace 50 ms per-session duty cycle instead.
- **Inventory reuses attested hashes instead of re-reading every native
  session.** Each sweep hashed all 5,214 native bundles to compute
  `source_sha256` — the last I/O wall after the journal and process fixes.
  Receipts now carry a `source_fingerprint` (size + newest mtime); a match
  reuses the recorded hash without touching file contents, and legacy receipts
  are reused when the bundle's size matches and its mtime predates the
  attestation. Changed bundles are still hashed normally.
- **Database access is in-process; no per-query `sqlite3` process.** The sweep's
  classification, liveness and delete paths spawned one CLI process per query
  (>16,000 per sweep, each reopening a large database): 750 MB/s, 27k tps and
  uninterruptible disk wait for a sweep that mostly re-read pages. They now use
  rusqlite connections cached per worker thread, with the CLI `-json` row shape
  preserved. Mutations keep the WAL retry/backoff contract.
- **Retention sweep is parallel and reads the journal once.** Each
  `compact_and_attest`/`purge_candidate` previously reopened `Journal`, whose
  quarantine scan re-read the whole 1.3 GB journal per session (~700 GB of
  redundant reads per sweep). The sweep now owns one journal handle, runs
  independent sessions in parallel on `std::thread::scope` workers (depth
  groups stay ordered so a parent purge cannot cascade into an un-purged
  child), and takes back the appended journal events from compaction so the
  purge assessment needs no journal re-read.
- **Retention sweep triages by value (80/20, owner contract 2026-12-14).**
  Dispatch/worker runs — mcode local-runtime PTC single-turn invocations, and
  shared-store sessions that either carry a parent id (the dispatcher spawned
  them) or hold at most five messages (95% of the production opencode store,
  measured) — are bulk-purged under one aggregate journal record
  (`retention.aggregate_purge`: ids, bytes, provenance), never individually
  compacted. A full sweep of the production knowledge base went from 4,794
  compactable sessions to 533 substantive ones (measured 2026-12-14).
- **mcode liveness reads the transcript mtime.** The
  `local_runtime_sessions.updated_at_ms` row lags the transcript: the runtime
  appends messages without bumping the row, so a four-day-stale row described
  a session written today, and the 2026-12-14 sweep purged live sessions on
  exactly that lag. The per-session transcript mtime is now checked before
  any idle verdict (mcode only — shared-database stores have store-wide file
  mtimes, which would mark every session live).
- **The aggregate dispatch purge could never delete a shared-store session.**
  The bulk-purge worker built its assessment from a hash of the whole database
  file, while the delete adapter compares the source adapter's own digest (a
  shared store's session rows). The two digests can never match, so every
  shared-store dispatch purge failed with "source changed after eligibility
  check" — and each attempt re-read 2.3 GB. The worker now uses the same
  bundle the adapter compares; a `--budget 40` slice purged 40 dispatch-noise
  sessions (measured 2026-12-17).
- **A shared store's hand-written table list drifted from its schema.**
  Copilot grew `assistant_usage_events`; the purge never deleted its rows and
  the verification (which reads the schema) failed the purge with "table
  assistant_usage_events still holds 497 rows" (2026-12-16). The deletion now
  reads the store's own schema, so every session-keyed table is cleared, the
  statements run as one transaction per store, and the table list is read
  in-process instead of spawning `sqlite3` per session.
- **A refused compaction was not counted in the receipt.** The refusal happens
  before the purge step, so the counter never saw it: the items said "failed"
  while `failed` said 0 (five refused compactions in one production slice,
  2026-12-17).
- **Every dispatch-noise session now goes under the aggregate record.** The
  triage skipped the sessions that were already eligible, so those were purged
  one by one with their own records — the aggregate record then described only
  part of what the slice deleted. The triage now covers every session, and a
  session the store lists children for is never part of it: deleting a parent
  takes its children with it, which the per-session policy has always blocked.
  The store is asked again right before the delete, because the answer can
  change between the triage and the purge.
- **A shared store's live owner table survived every purge.** The delete looked
  for a table NAMED `session`; opencode's live generation is `session_v2`, so
  the child rows went and the session row stayed — the store still listed the
  session (measured 2026-12-17). The owner table now comes from the store's
  own generation list, and the verification checks it too.
- **A session directory holding the store's shared database was removed
  wholesale.** When a store cannot resolve a session's own directory, the
  candidate's path IS the shared database file; deleting "the session
  directory" then deleted the whole database directory, with every other
  session's rows inside it (mcode's `sqlite/runtime-state.sqlite`). The delete
  now refuses that case before it touches the store.
- **The receipt's counters could disagree with its own items.** The counters
  were atomics read once per depth group and added up: a second group added the
  running total again, and the native-bytes counter was never incremented at
  all. Every counter is now derived from the item list, which is the single
  source of truth.
- **A whitespace-only journal line was silently skipped.** It is not valid
  JSON: skipping it left the invalid line in the journal and the repair never
  saw it. The journal's repair path now streams the file instead of reading
  1.33 GB into one String, and an append takes the same exclusive lock as the
  repair window — an append that raced a repair wrote into the replaced inode
  and the event was lost.
- **The sweep checkpoint could be written by two sweeps at once.** The
  temporary file had a fixed name, so one sweep could rename it while the
  other still held it open. The checkpoint now uses a unique temporary name,
  fsyncs it, and is written after the aggregate purge, so a bulk-purged session
  is not re-triaged by the next slice.
- **The phase clock started after the demotion**, so `phase_ms.demote` was
  always 0 and the receipt could not say whether the background class was
  actually entered.

## [0.27.1] - 2026-12-08

### Added

- **Exchange nodes — the recall bridge from an agent's question to the
  archived conversation.** Measured before: an agent querying the REAL
  intent of an archived session got 1/7 term matches on unrelated nodes —
  the session was unrecallable by what the agent remembers about it. Now:
  one exchange node per user intent (intent verbatim as the indexed
  retrieval key, the assistant conclusion, a pointer to the L1 page), and
  the query hits the intent directly — measured 0.38 s, with the full
  question surfaced as the candidate label.
- The sweep journals exchanges at compaction time (new sessions get their
  recall bridge immediately); `innen harvest --backfill-exchanges` is the
  one-time backfill for existing pages (25,814 exchanges across 4,498
  sessions on the production knowledge base, 255 s).
- 98-99% of the archive mass (assistant spam, pasted payloads) stays out
  of the nodes: intents cap at 2,000 chars, conclusions at 1,500.

### Fixed

- ExchangeReport serializes for the CLI JSON view.

## [0.27.0] - 2026-12-08

The query-latency acceptance, measured: **145 s → 0.26 s** per query on
the production knowledge base (47k nodes, 1 GB journal) — under the
500 ms line on a host that is itself under swap pressure.

### Changed

- **Lazy derived index**: node payloads point-read redb through a
  memoized view; the literal seed scan streams a pre-lowercased identity
  sidecar (12 MB) instead of parsing 47k node JSONs; edges parse from a
  from-sorted sidecar; document frequencies ride the scan's single pass.
  The journal replay remains verbatim as the fallback for missing or
  corrupt derived files.
- **build() republishes atomically** (temp + rename): the redb is compact
  on every publication — the previous build opened the existing file and
  overwrote keys in place, so its freed tree grew until `Database::open`
  itself cost 125 s.
- **Artifact node bodies are capped** (2,048 chars, `body_truncated`
  flag) — 97% of the graph's mass was journal-replayed file text (one
  195 MB harvest file made its node 45% of the graph by itself). The
  full text stays at the file the provenance path points to.
- **`innen harvest --slim-bodies`** re-journals capped bodies for
  existing fat Artifacts (idempotent, last-upsert-per-id); the derived
  index slims on the next rebuild.
- The journal's raw entries are no longer duplicated into redb — the
  journal is the event store; meta.json (journal_len + sha256) answers
  freshness for the doctor, byte length for the per-query staleness
  report.
- The identity sidecar keeps node ids in their ORIGINAL case (a
  lowercased id made every mixed-case candidate vanish from its own
  graph) and drops the searchable column (the admission gate reads the
  candidate's payload through a bounded point read).
- INNEN_TIMING phase instrumentation covers the whole pipeline — the
  receipt is decomposition, not assertion.

### Fixed

- Mixed-case node ids vanished from their own graph through the sidecar
  scan (regression-tested).
- Edge provenance survives the redb round trip.
- Measurements must use a RELEASE build: redb walks every page at open
  under debug_assertions — 15 s of pure open cost on the same store.
  The debug numbers above were such artifacts.

## [0.26.6] - 2026-12-07

### Changed

- The **idle gate pauses on the ruling's own criteria** (pressure RISING,
  swap RAPIDLY GROWING, or critical) and re-checks the kernel every 2 s,
  ending the moment the pressure clears; each pause stays bounded so the
  sweep always finishes on its own. A warn level that has been sitting
  unchanged for hours is steady state — the background-class demotion
  carries it — where the old gate slept 30 s before every session and spent
  a 2,000-session run's whole wall clock asleep (measured: 17 h of pure
  sleep; the quantized gate finished the same run in 37 min). Ruled by the
  owner 2026-12-06. (#1)
- The **streaming compaction read dispatches per session**, sharing the
  projection bodies with the paged read so the two paths cannot drift apart
  again: the streaming copy dispatched on table presence alone, so the v1
  sessions living beside v2 tables in a migrated store read as empty and
  321 archives were refused by the coverage gate (2026-12-06 measurement
  store). Regression test covers the mixed-schema store on both paths. (#1)

## [0.26.5] - 2026-12-06

### Changed

- The **journal events load once per sweep** (with their serialized forms),
  and each compaction folds the journal tail back in — the per-candidate
  session graphs now filter from memory instead of re-streaming the whole
  journal per candidate. At 104 MB × 2,092 candidates that O(N×size) storm
  was the second multi-hour retention bottleneck, found the moment the v0.26.4
  keyset fix moved the wall. A missing journal is an empty graph (fresh KB),
  not an error. (#1)

## [0.26.4] - 2026-12-06

### Changed

- **Keyset pagination** for the streaming reads (per generation: spine,
  parts-only, v1) — OFFSET re-scanned the skipped prefix on every page, so a
  giant session's read was O(n²) in its message count (a 438 MB session took
  the better part of an hour per archive; rowid-keyset reads are O(n)).
- **Tool/reasoning part bodies compress to evidence digests** (sha256 + head)
  in the dialogue projection — the archive keeps the action and its audit
  hash; repeated build logs and echoed files finally compress.

### Fixed

- The **injected-context curation** dedupes the checkpoint history by
  session and reads each session's latest record — the append-only history
  kept stale active records alive after a later completion superseded them.
- The external distillation hook is removed: the engine stays self-contained
  (small/stable/fast, zero-token); meaning briefs belong to the agent layer,
  generated from the L1/L2 archives outside the sweep. (#1)

## [0.26.3] - 2026-12-06

### Fixed

- The injected-context curation dedupes the checkpoint history by session
  and reads only each session's latest record: the append-only history kept
  stale active records alive after a later completion superseded them, so
  the injected layer listed finished work.

## [0.26.2] - 2026-12-06

### Fixed

- The version string: the v0.26.1 release binaries were built from a
  Cargo.toml that still read 0.26.0 — the release chain tagged without the
  bump step. This release's binary reports its true version. (The v0.26.1
  content — retrieval telemetry — is unchanged and correct.)

## [0.26.0] - 2026-12-06

### Added

- Exchange nodes: one graph node per user turn
  (`exchange:{source}:{session_id}:{line}`), written at compaction with the
  intent verbatim, the response's leading line, and the action count, wired
  `PART_OF` the conversation. Exchange nodes are indexed for intent-keyed
  retrieval (`node_searchable_text` covers `intent`) — the graph now answers
  "which exchange addressed this intent" at exchange granularity instead of
  session granularity. (#1)

## [0.25.1] - 2026-12-06

### Added

- Retrieval telemetry: every `innen query` lands in
  `.innen/query-telemetry.jsonl` with its hits and scores — the accumulating
  training corpus for the JEV-style retrieval verification head (#1). The
  record is deliberately not a journal op (searches never grow the graph),
  best effort (an unwritable telemetry file never fails a read), and lives
  under the gitignored `.innen/`.

## [0.25.0] - 2026-12-06

### Added

- Meaning-preserving layered compaction (owner contract 2026-12-05): the
  archive keeps user intent and assistant reasoning verbatim, tool actions as
  evidence digests (tool, command-shaped summary, output sha256, head/tail),
  and — for sessions at or above 5 MB — an AI-distilled brief produced by a
  configurable external command (`INNEN_DISTILL_COMMAND`, input on stdin,
  brief on stdout; the engine holds no keys and no client). Archives are
  packed in the reversible grammar factoring (`innen.rows.v1` /
  `innen.strings.v1`) with the decode guide embedded, and the coverage gate
  reconciles every message to a layer before any purge. (#1)

### Fixed

- Retention graph loads are per session: the sweep streamed the entire
  journal per candidate (104 MB × 325 candidates = hours of pure I/O — the
  2026-12-05 hang); `load_session_graph` keeps only the events mentioning the
  session. (#1)

## [0.24.4] - 2026-12-05

### Added

- The sweep is idle-only by construction (owner ruling 2026-12-05): it
  demotes itself to the background class at start (macOS `taskpolicy -b`;
  `renice 19` on Linux), and between sessions it reads the kernel
  memory-pressure level and sleeps while the host is under pressure (30s
  warn, 120s critical). Under pressure the demoted sweep is the first thing
  the kernel pages out, so it yields the machine to running programs and
  still always finishes on its own — no external supervision. (#1)

## [0.24.3] - 2026-12-05

### Fixed

- The OpenCode delete falls back to shared-database row deletion when the CLI
  reports `Session not found`: a v1 session in a v2-era database is real
  storage the coverage gate already archived, and per the owner's ruling a
  sweep leaves nothing recallable behind. (#1)

## [0.24.2] - 2026-12-05

### Fixed

- OpenCode storage generations are decided per session, not per file: a v1
  session inside a v2-era database reads from `message`/`part` instead of the
  empty `session_message` spine, and locate() finds it in either generation.
  The 2026-12-05 sweep refused 325 such sessions unread — the safe failure
  mode, and now the reader simply sees them. (#1)

## [0.24.1] - 2026-12-05

### Fixed

- Retention never sweeps an unverifiable or partially-read session. The
  2026-12-05 ingest classified every shared-store session as idle and purged
  339 live mcode and 275 opencode sessions, running ones included. Four root
  causes removed at the source (#1):
  - Liveness for shared-database stores (opencode, kilo, mcode) now comes
    from the store's own data — unexpired mcode turn leases and a 48-hour
    write recency window — and every measurement failure blocks the sweep
    instead of reporting idle.
  - The OpenCode reader reads `session_message` as the spine, so user
    messages carry their real role again (the part-only projection never saw
    them), and non-text parts survive in dialogue and compacts instead of
    being dropped.
  - Compaction keeps every role and refuses to compact when the extraction
    saw fewer user messages than the store holds; the attested export covers
    the message spine.
  - The mcode delete enumerates session-keyed tables from the store's own
    schema and verifies none still holds rows for the session after the
    delete.

## [0.24.0] - 2026-12-05

### Fixed

- OpenCode dialogue reads return the live v2 storage: `message_sql` groups
  `session_part` rows by message_id instead of querying `session_message`
  (zero rows on real stores), so every current session's dialogue — and with
  it the compact/attest/sweep pipeline — works again. (#17)

### Added

- `innen ingest` runs the retention sweep: import, compact, attest and purge
  in one command; `--dry-run` previews. (#16)
- Delete adapters for Kilo (shared-database row deletion; the 148 GB store
  can finally be reclaimed) and Kiro (per-session directory removal). (#16)

### Changed

- Retention summary v3 triage: `in_progress` / `already_cleaned` counts.
- OpenCode v2 projects the role the store holds: assistant output only — the
  schema persists no user-role rows, so compact transcripts record assistant
  turns; user prompts are not part of the store's persistent record.

## [0.23.0] - 2026-12-05 - 2026-12-05

### Changed

- **BREAKING**: the retention window is removed. `--retention-days` and
  `--no-retention` are gone from plan/sweep/purge/harvest; the only keep-state
  is a session still in progress (a live handle on its own storage). Every
  other session flows to compact → attest → purge, because the compact
  transcript plus knowledge nodes already preserve what the raw conversation
  meant. Summary schema v3 reports `in_progress` / `already_cleaned` counts;
  `blocker_codes` carries only real gates on harvestable sessions.

## [0.22.1] - 2026-12-05 - 2026-12-05

### Fixed

- Sources without a native session scan (gemini/cursor/vscode/freebuff) no
  longer turn the whole retention inventory into a hard error; they contribute
  no candidates, like the pre-adapter match did.
- The OpenCode v2 retention export reads `session_part` without an `id`
  column: the live schema keys on (message_id, ordinal) and carries
  `time_created`. The previous export parsed every v2 session with parts as an
  assessment error (808 rows on the reference store); fixtures now mirror the
  real schema.

## [0.22.0] - 2026-12-04

### Fixed

- Retention summary semantics: a session inside the retention window is kept by
  design, not blocked. `inside_retention_window` and `already_cleaned` are no
  longer blocker codes; the summary (schema v2) reports them as separate
  `in_window` / `already_cleaned` counts and `blocker_codes` carries only real
  gates on due sessions. Purge derives its refusal reason from the triage
  instead of an empty blocker list. (#15)

### Added

- Store-adapter port for retention: per-source knowledge of enumeration,
  attestation bundles, and child sessions lives behind one trait with a
  registry, replacing the last `Source` matches in the policy layer. (#16)
- OpenCode retention now inventories **both storage generations**: v1
  (`session`/`message`/`part`, 321 sessions on the reference store, 2026-07→09)
  was invisible next to `session_v2` and could never age out. v2 attestation
  bundles export the session's `session_part` rows. (#16)

## [0.21.1] - 2026-11-27

### Fixed

- Trace and wiki-graph regression tests follow the source-verification contract:
  a missing source ref is surfaced by `wiki sync` and `wiki verify`, and becomes
  a graph candidate only after the file exists and the graph is synced again.
- Session retention compaction now journals the target `conversation` node before
  asserting its `DERIVED_FROM` edge. The previous guard checked an in-memory graph
  already mutated by the compressed-conversation writer, so the `node.upsert` was
  skipped while the edge was still written; `innen doctor` then reported dangling
  references. A regression test covers the unseeded-conversation path.

### Changed

- Grouped configuration and compression inputs into dedicated structs and
  collapsed redundant conditional nesting so the pinned Rust 1.90 clippy baseline
  (`-D warnings`) is green without blanket lint allowances.

## [0.21.0] - 2026-11-11

### Added

- Semantic conversation compression for RAG retrieval and cross-tool handoff:
  extracts decisions, code changes, blockers, handoff instructions, narrative
  arc, requirements, deliverables, task state, unfinished score, and handoff
  priority; writes `Conversation`/`Knowledge` nodes with `DERIVED_FROM` and
  `DISCUSSED_IN` edges.
- `innen compress <session>` CLI command (JSON or `--output human`) to read and
  compress a conversation by ID.
- Freebuff (CLI and Desktop) conversation source: `--source freebuff`
  (`codebuff` alias) for `conversation`, `resume`, `unfinished`, `pickup`,
  `checkpoint`, `harvest`, and `compress`. CLI reads
  `~/.config/manicode/projects/<project>/chats/<timestamp>/chat-messages.json`;
  Desktop reads `~/.config/freebuff-desktop/projects/<project-dir>/desktop-v2.db`
  (`threads`/`messages` with `parts_json`). Session retention refuses
  destructive delete for Freebuff.

### Changed

- Session retention: checkpoint-only gate removed; unattested sessions get
  `BLOCKER_NEEDS_COMPRESSION` and require exact attestation for eligibility.
  Sweep treats `[BLOCKER_ATTESTATION_MISSING]` and `[BLOCKER_NEEDS_COMPRESSION]`
  as compactable for missing extraction.
- Transcript readers expose `read_all_dialogue`, `read_all_dialogue_by_id`,
  and `read_all_dialogue_with_source` for compression/CLI use.

### Fixed

- Wiki graph: explicit frontmatter IDs accept only `node_id` (legacy `id`
  compatibility removed); output verification/sync and source resolution
  cleaned up.
- UTF-8-safe truncation in conversation compression extractors.
- Harvest/session retention test and warning cleanups.

## [0.18.1] - 2026-11-08

### Fixed

- `innen index build` is accepted as an alias of `innen index rebuild`
  (derived index drop+rebuild from journal), avoiding an unrecognized
  subcommand on the common `build` name.

## [0.18.0] - 2026-11-08

### Added

- Conversation adapters for Kilo (`~/.local/share/kilo/kilo.db`, OpenCode-derived
  `session`/`message`/`part`, `ses_*`) and Kiro CLI/Desktop agent sessions
  (`~/.kiro/sessions/**/sess_*/{session.json,messages.jsonl}`, `sess_*`):
  `conversation --source kilo|kiro`, `resume`, `unfinished`, `pickup`,
  `checkpoint`, and `harvest --coding-sessions` discovery/coverage. Kiro
  locates `messages.jsonl` when a session directory also contains
  `session.json`. Database/Kiro bounded `scan` remains fail-closed (use
  `conversation read`), consistent with OpenCode.
- Native id validation accepts `sess_*` (Kiro) and `-` in OpenCode/Kiro/Mcode
  native ids.
- Session retention: Kilo participates in extraction-proof bundling and
  child-session checks (OpenCode-shaped DB export) for attestation policy;
  Kilo/Kiro remain without destructive delete adapters (fail-closed).

### Changed

- CLI source parsers accept `kilo`, `kiro` (`kiro-cli`, `kiro_desktop`),
  `grok`, and `copilot` across conversation commands and harvest coding-session
  inventory; `unfinished` coverage reports these stores as `scanned` when a
  wired scanner and on-disk root exist.
- Release/documentation harness: removed split per-version `docs/release-v*.md`
  files (authoritative record is `CHANGELOG.md` + git tags/GitHub Releases) and
  added `scripts/check-release.py` to fail closed on Cargo/CHANGELOG version
  drift, missing tagged-version entries (optional strict mode), and
  `docs/release-v*.md`/README link regressions.

## [0.17.1] - 2026-11-07

### Fixed

- `innen harvest --coding-sessions --coding-session-details` and
  `innen retention plan` report a session's size even when a gate (retention
  window, missing attestation) stops it before hashing. Those rows showed
  `source_bytes: 0`, which read as "unreadable" and made it impossible to see
  how much space a sweep would free. The size is summed from file metadata
  only; nothing is read or hashed. OpenCode keeps all sessions in one shared
  database, so its rows still report 0.

### Added

- The JSON summary carries `bytes` per source: the on-disk size of every
  session that still has files. `eligible_bytes` is unchanged.

## [0.17.0] - 2026-11-04

### Changed

- `innen query` brief is compressed by information value. Term weight is
  inverse document frequency, so a rare term outranks a common one. Near
  duplicate constraints merge, and nodes that carry one document in several
  formats show as one entry (`x.{pdf,docx}`; the folded ids are in `folded`).
- A candidate already listed under Binding constraints is not listed again, and
  a per-term match scoring under half the best score is dropped (at least three
  stay). Labels over 80 characters are clipped; `--view evidence` keeps them.
- `--budget` keeps entries by value per character instead of a fixed ladder.
- Lines that never vary (`status: unknown`, empty Linked Projects, the Baseline
  placeholder) are no longer printed.

## [0.16.1] - 2026-11-04

### Fixed

- `innen query` no longer reports a term as `No match` when a constraint it
  lists contains that term. The per-term retry compared terms with node labels
  only, so a request naming words that appear in the user's recorded
  constraints still told the agent they were missing. Agents then searched
  other stores for facts the brief already held. When every term is accounted
  for, the `No match for` clause is omitted.

## [0.16.0] - 2026-11-04

### Added

- `innen constraint extract <session> [--tool T] [--directives]` lists the
  user's own turns of a conversation with their source lines. Text the harness
  injected under the user role (system notices, other sessions' messages, skill
  text) is left out, and a message typed while the agent was working is shown
  without the wrapper that carried it. `--directives` keeps only turns with an
  instruction, correction or complaint cue, so an agent reads a fraction of the
  session and chooses what to record.
- `innen constraint add --project <id> --session <s> --tool <T> --line 12,40`
  records those turns verbatim. The tool re-reads each line, refuses a line that
  is not a user turn, derives the source (`tool:session#Lline`), and with
  `--quote` requires the passage to occur word for word in the turn. Nothing is
  written unless every line checks out. `--source-root` points at a non-default
  store, as for `conversation`.
- `innen query --budget <chars>` sets a ceiling on the context brief. Past it
  the brief gives up detail in a fixed order (constraint wording, sibling files,
  constraints, candidate rows), reports what it gave up under `budget`, and says
  whether it fits. The request, resolution, baseline, projects, missing
  evidence and the expansion command are never cut.

### Changed

- Constraints in the brief are ranked by how many query terms their words
  contain, so a limit keeps the relevant ones. Line breaks inside a
  constraint's text are shown as spaces.
- `constraint add` prints `{"id": ..., "ids": [...]}`.

## [0.15.0] - 2026-11-04

### Added

- `innen constraint add --project <id> --source <ref> --text <words>` records a
  requirement the user stated, as a `Constraint` node owned by the project, in
  one write. The source is mandatory: words nobody can trace back cannot be
  checked. The id derives from the text, so recording the same words twice
  keeps one constraint.
- `--text-file <path>` and `--text-file -` read the words from a file or
  standard input, so `!` `?` `*` `(` `#` `$` never pass through shell quoting.
  zsh: `print -r -- 'words' | innen constraint add ... --text-file -`.
  `innen completions zsh` includes the command.
- `innen query` lists a project's constraints first, under `Binding
  constraints`, each with its source and marked as recorded text to check.
  Constraints are not repeated in the `Same project` file list.

## [0.14.0] - 2026-11-04

### Added

- `innen query` no longer answers "nothing" to a long request that matches only
  in part. When the whole request matches no node, it retries each identity
  term, ranks nodes by how many terms they cover (best 10), reports the
  resolution as `partial`, and names the terms that matched nothing. A request
  that mixed one known project name with unindexed words returned zero
  candidates and sent the agent to search the filesystem by hand.
- When the best-scored candidate is a project, the brief lists the other files
  that belong to it under `Same project` (12 shown, with the total), so one
  call shows the earlier decks and proposals that already exist for the task.
  A request that already hit concrete files gets no such list; output for those
  requests is byte-identical to 0.13.0.

### Fixed

- A candidate that is itself a project is now reported under `Linked Projects`.
  Only owned files were linked before, so a query that found the project page
  printed `Linked Projects: none`. In `partial` mode only the projects of the
  best-covered candidates are claimed, not those reached through one weak term.

## [0.13.0] - 2026-11-04

### Added

- `innen resume --source agy` now returns a handoff digest for Antigravity
  conversations instead of the start of the dialogue. Antigravity transcripts
  are mostly assistant prose that the user's own requests make derivable, so
  the digest keeps what cannot be derived, each entry with its source line for
  `--lines` expansion: every user request (800 characters each), the files
  tools wrote or commands and replies named (flagged W, C or A, grouped under
  one shared root), web searches, error lines, and statements that a third
  party approved the work. Such statements are unverified by construction. On
  three real sessions the brief is 11%, 12% and 4.5% of the dialogue view.
- The brief reports `user_request_unanswered` when no assistant text follows
  the newest user request, with a count of the tool-only steps, tool results
  and errors that did follow.

### Fixed

- `innen unfinished` no longer reads an Antigravity planner step that only
  calls tools as an answer to the user. A conversation whose last request was
  followed by tool calls alone was ranked as finished.
- A dialogue page now reports truncated source text and elided event kinds
  once each, with exact line ranges, instead of one warning per event.

### Known limits

- Source text that Antigravity truncated in `transcript.jsonl` is flagged but
  not restored; the full text lives in the conversation database.
- Claims that work was deployed, submitted or closed are not detected: the
  words are too common in ordinary transcripts to flag without false alarms.

## [0.12.2] - 2026-10-31

### Fixed

- The Antigravity scanner no longer reports a missing age for conversations the
  tool never timestamped. Antigravity writes the zero time into
  `last_modified_time` for some conversations; the retention gate read that as
  "no trustworthy age" and refused them, while the fallback that scans the
  brain directories read the very same conversations as stale. Which verdict a
  session got therefore depended on whether the summary database happened to
  be readable at that moment, and that database is a WAL file held open by the
  running tool. The native bytes carry their own age, and the newest of them
  decides: a byte that changed recently keeps its conversation out of reach.

## [0.12.1] - 2026-10-31

### Fixed

- The release no longer links an unsound compression library. `zstd 0.13.3`,
  `zstd-safe 7.3.0` and `zstd-sys 2.0.16` carry advisories published on
  2026-10-16, and they reached the workspace through the dependency tree
  rather than through a direct requirement. The workspace now resolves the
  patched `zstd 0.14.3`, `zstd-safe 8.2.0` and `zstd-sys 2.1.2`, and
  `cargo audit --deny warnings` reports nothing.
- The tree passes `cargo fmt --check` again. Four files that entered the
  previous release unformatted are now formatted.

### Changed

- `tantivy-sstable 0.7.0` is vendored and pinned to `zstd 0.14` through the
  same narrow manifest patch the repository already uses for Tantivy's `lru`.
  Upstream Tantivy 0.27 would move the whole sstable, columnar and common
  family to 0.27 with unrelated behaviour changes, so the patch keeps the
  tested API and the on-disk index format unchanged.
- The module layout follows the line budget again. `conversation/task_state`,
  `conversation/sources`, `session_retention/delete_adapter` and
  `conversation/unfinished/evidence` were split along the seams they had
  grown: record shapes versus projection, locating versus reading, dispatch
  versus adapters, and per-source evidence versus the shared tail reader. No
  behaviour changed.

## [0.12.0] - 2026-10-31

### Fixed

- The retention pipeline can now reclaim the Antigravity sessions it used to
  refuse. The store root was only recognised under `antigravity-cli`, so
  sessions in the `antigravity` and `antigravity-ide` stores were never
  deleted; a symlink inside a purge bundle was refused even when it pointed
  inside the bundle it belongs to; a transcript that lost one line to a
  partial write failed the whole session instead of the one line; and a
  rotated conversation database, which holds no dialogue anywhere, was
  reported as unreadable rather than as an empty extraction.
- Codex rotates older rollouts into `.jsonl.zst`. Discovery matched `jsonl`
  only, so compressed sessions were invisible to the pipeline: they are now
  found, read and reclaimed.
- A shared store that a live owner is writing refuses a read-only open with
  `unable to open database file`. The read now retries after rebuilding the
  WAL-index, the same repair the mutation path already used.
- The retention command line accepts every source the engine can reclaim.
  Copilot and Grok had delete adapters but no selectable name, so they were
  reachable only through a full-source sweep.

### Changed

- A transcript with unreadable lines keeps its readable lines: the unreadable
  ones are skipped and reported on the compact-transcript node. A transcript
  that yields no event at all is still refused, with the line provenance and
  without echoing the corrupt source.

## [0.11.0] - 2026-10-07

### Fixed

- The harvest tap tracks consumed files by name instead of by count, so
  deleting an ingested file no longer shifts the window past unprocessed ones.
  A pre-v2 count cursor re-lists the inbox and says so in `harvest --check` and
  in a new `doctor` check, instead of reporting an empty backlog.
- OpenCode v2 session storage (`session_v2` / `session_message`) is read
  through the same schema decision as session discovery, so sessions written
  after 2026-09-09 are no longer reported as missing.
- `sk-` must start a token before the credential scanner calls it a key, so
  kebab-case identifiers such as `task-resume-brief-structural-2026-09-06.md`
  no longer read as secrets.
- `wiki sync` skips an unreadable page and names it instead of aborting; the
  skipped page keeps its node and its edges, and the command exits non-zero.
- `query` and `trace` accept bare terms joined onto `--q`.

### Changed

- `harvest --check` reports `cursor`; `wiki sync` reports `pages_skipped` and
  can exit 1 for a partial projection; `doctor` gained a `tap_cursor` check.
- The harvest watermark file moved from a bare integer to
  `innen.tap.watermark.v2`. An old file is rebuilt on the next `ingest`.

## [0.8.0] - 2026-09-24

### Added

- Read-only, bounded local document candidates when a knowledge-graph query has no match.
- Exact Codex session delivery audit with source lines and moved-file candidates.

### Fixed

- Multi-term queries no longer admit unrelated artifacts through one generic word.
- Session-end hook receipts distinguish sessions even when the Git worktree is unchanged.
- Codex dialogue projection preserves final-answer phase for delivery audits.

### Verification

- Full workspace tests, strict Clippy, release build, and cross-platform CI are release gates.

## [0.6.0] - 2026-09-18

### Added

- Deterministic rule-based tool pruning: `innen read|resume|conversation --prune`
  evaluates objective staleness rules (file reads superseded by subsequent edits/writes,
  redundant identical reads, empty search queries) without external LLMs. Preserves user
  instructions, assistant messages, failures, line/SHA-256 provenance, and recent turns verbatim.
  Measured 90.51% reference-token reduction (3,129 to 297 `o200k_base` tokens) on paired tool-heavy workload.
- Pre-compaction lifecycle hook: `innen hook run --event compact` captures worktree snapshots
  into `00-inbox/harvest/pending-*.md` before context compaction; `innen hook install --agent claude-code`
  wires `PreCompact` handler and emits `{"decision":"allow"}`.
- Zero-dependency credential scanning and redaction across harvest and trace pipelines.

### Fixed

- Codex hook commands wire absolute executable path and replace stale bare `innen` handlers.
- Artifact tree addition fails closed on unresolved or ambiguous project references.

### Verification

- 139 local workspace tests across 22 suites passed with 0 failures; strict Clippy clean on all targets.

## [0.5.0] - 2026-09-11

### Added

- Agent stop hooks: `innen hook install|run|pending` for
  claude-code, codex, opencode, antigravity, and grok. Session end
  snapshots the worktree into `00-inbox/harvest/pending-*.md`
  (digest-deduped, fail-open); default install scope is user-global.

### Added

- Opt-in native conversation grammar with reversible, hash-bound packets.
- Contract-scoped evidence closure, evidence IDs, reviewed premise state, and
  exact support/counterevidence spans.
- External task-proposal validation that keeps source matching, semantic
  review, and domain authorization separate.
- Metadata-only `artifact add-tree` inventories with bounded-memory hashing,
  deterministic manifests, and symlink-safe traversal.
- One-shot project resolution from canonical IDs, namespace-free slugs,
  unique labels/basenames, and absolute Workspace paths.

### Changed

- Project brief, evidence, and full views now share one identity resolver;
  ambiguous shorthand lists candidates instead of guessing.
- Accepted proposal reviews must identify atomic supported, missing, or
  refuted premises. Missing evidence remains unknown, and explicit refutation
  cannot be erased by added support.

### Fixed

- Continuation integration fixtures now use the execution date for tests of
  the default recent-session window; the explicit old-session boundary test
  remains fixed to historical input.

### Verification

- 249 local workspace/all-target/all-feature tests passed with no failures or
  ignored tests; strict Clippy and locked release build passed.
- GitHub CI passed on macOS aarch64 and Ubuntu x86_64 for commit `031dbc9`.
- Output-length research remains historical and is not a provider-usage,
  billing, comprehension, or current-version performance claim.

## [0.2.0] - 2026-09-07

### Added

- Read-only conversation adapters for Codex, Claude, Gemini/Antigravity,
  OpenCode, Grok, Copilot, Cursor, VS Code, and related local formats.
- Bounded `resume` and `pickup` continuation briefs with source-line
  provenance, per-agent checkpoints, unresolved evidence, and explicit
  expansion commands.
- Compact and delta response encodings with exact source reconstruction,
  attachment references, pagination, and hash-bound retrieval.
- Project task briefs, evidence views, status history, graph relationships,
  document/revision ledger metadata, and deterministic root configuration.
- Read-only health, lint, source discovery, and unfinished-conversation
  diagnostics.

### Changed

- `query` defaults to `--view context`; use `--view hits` for the legacy hit
  shape and `--view evidence` for expanded evidence.
- `project` defaults to the compact brief; use `project <id> --view full` for
  the legacy full page.
- `resume <session-id>` defaults to the bounded brief; use `--view context`,
  `--view dialogue`, or `--view events` for explicit pages.
- Knowledge-base root resolution is explicit: `--root`, then absolute
  `INNEN_ROOT`, then the registered global root. An unconfigured root fails
  instead of silently using the current directory.

### Fixed

- Preserved source identity, physical line references, parent/child session
  identity, duplicate discovery handling, oversized-record truncation markers,
  and per-author latest checkpoints across continuation and discovery views.
- Kept source retrieval separate from ingestion so reading a conversation does
  not create graph nodes or claim durable knowledge ingestion.

### Release notes

- This release is distributed as platform binaries and source. No crates.io
  publication is implied.
- OpenCode reading requires the `sqlite3` executable on `PATH`; other listed
  adapters use local files directly.
- Verify the executable selected by `PATH` with `command -v innen` and
  `innen --version` when local wrappers and Homebrew installations coexist.

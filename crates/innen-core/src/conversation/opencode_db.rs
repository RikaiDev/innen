//! OpenCode session storage: one schema decision, both table layouts.
//!
//! OpenCode renamed its tables in v2 and moved message parts inline. Both
//! layouts can exist in one file, so the live schema decides which tables to
//! read, and both emit the same `{id, message, parts}` envelope so the
//! projection layer keeps a single dialect.

use super::{sources::Located, ReadError};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// OpenCode renamed its session/message tables in v2 (`session` -> `session_v2`,
/// `message` -> `session_message`). Both schemas can coexist in one file, so the
/// live schema decides which tables to read; v1 stopped being written on
/// 2026-09-09 while v2 still receives every new session.
pub(crate) fn session_table(path: &Path) -> Result<&'static str, ReadError> {
    Ok(if has_table(path, "session_v2")? {
        "session_v2"
    } else {
        "session"
    })
}

fn has_table(path: &Path, table: &str) -> Result<bool, ReadError> {
    // Table names come from this module's constants, never from caller input.
    Ok(sqlite(
        path,
        &format!(
            "SELECT json_object('n',count(*)) FROM sqlite_master WHERE type='table' AND name='{table}'"
        ),
    )?
    .first()
    .and_then(|row| row.get("n").and_then(Value::as_i64))
    .unwrap_or(0)
        > 0)
}

/// Emit the same `{id, message, parts}` envelope for both OpenCode schemas so
/// the projection layer keeps one dialect.
///
/// Generation 2 splits storage in two: session metadata in `session_v2`, and
/// message content in `session_part` keyed by (message_id, ordinal). The part
/// rows carry no role column — the schema persists assistant output only
/// (reasoning/text/tool; zero rows with a user role on real stores) — so every
/// message group is projected with the role the store actually holds.
/// Generation 1 keeps messages in `message` with parts in the sibling `part`
/// table and the role inside `message.data`.
/// Which storage generation holds one session's messages. The live database
/// carries both generations side by side, so the decision is per session, not
/// per file: a v1 session in a v2-era database was invisible to the
/// table-presence check, and its 325 siblings were refused by the coverage
/// gate on 2026-12-05 instead of being purged unread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Generation {
    /// `session_message` rows exist: the v2 spine with real roles.
    Spine,
    /// `message`/`part` rows exist: the v1 layout with the role in `data`.
    V1,
    /// Only `session_part` rows exist: assistant output without a spine.
    PartsOnly,
    /// No message storage holds this id.
    Empty,
}

fn session_generation(path: &Path, id: &str) -> Result<Generation, ReadError> {
    if has_table(path, "session_message")? {
        let rows = sqlite(
            path,
            &format!(
                "SELECT json_object('n',count(*)) FROM session_message WHERE session_id='{id}'"
            ),
        )?;
        if count_of(&rows) > 0 {
            return Ok(Generation::Spine);
        }
    }
    if has_table(path, "message")? {
        let rows = sqlite(
            path,
            &format!("SELECT json_object('n',count(*)) FROM message WHERE session_id='{id}'"),
        )?;
        if count_of(&rows) > 0 {
            return Ok(Generation::V1);
        }
    }
    if has_table(path, "session_part")? {
        let rows = sqlite(
            path,
            &format!("SELECT json_object('n',count(*)) FROM session_part WHERE session_id='{id}'"),
        )?;
        if count_of(&rows) > 0 {
            return Ok(Generation::PartsOnly);
        }
    }
    Ok(Generation::Empty)
}

fn message_sql(path: &Path, id: &str, paging: &str) -> Result<String, ReadError> {
    // Indexed session query only: never dump the multi-GB database.
    if session_generation(path, id)? == Generation::Spine {
        // Generation 2 spine: session_message holds EVERY message with its
        // real role — user input included. The previous part-only reader
        // never read this table (user input is absent from session_part), so
        // every projected dialogue and every compact was user-less. Assistant
        // content prefers session_part, which persists output per
        // (message_id, ordinal); a message without parts falls back to inline
        // text so stores whose parts were never written stay readable.
        Ok(format!(
            "SELECT json_object({SPINE_BODY}) FROM session_message m WHERE m.session_id='{id}' ORDER BY m.seq{paging}"
        ))
    } else if session_generation(path, id)? == Generation::PartsOnly {
        // Assistant-only fallback for stores that persist parts without the
        // message spine: the part rows carry no role, so the group is
        // projected with the role the store actually holds.
        Ok(format!(
            "SELECT json_object('id',p.message_id,'message',json_object('role','assistant'),'parts',json(json_group_array(json(p.data) ORDER BY p.ordinal))) FROM session_part p WHERE p.session_id='{id}' GROUP BY p.message_id ORDER BY p.message_id{paging}"
        ))
    } else {
        // Generation 1: messages in `message` with parts in the sibling
        // `part` table and the role inside `message.data`.
        Ok(format!(
            "SELECT json_object({V1_BODY}) FROM message m WHERE m.session_id='{id}' ORDER BY m.time_created,m.id{paging}"
        ))
    }
}

pub fn load_database(located: &Located, id: &str, offset: usize) -> Result<Vec<Value>, ReadError> {
    let sql = message_sql(&located.path, id, &format!(" LIMIT 100 OFFSET {offset}"))?;
    sqlite(&located.path, &sql)
}

/// The streaming read used by compaction: keyset pagination on rowid. OFFSET
/// re-scans the skipped prefix on every page, so a giant session's read was
/// O(n²) in its message count (a 438 MB session took the better part of an
/// hour per archive). Each returned envelope carries `rowid` — the caller
/// feeds the maximum back as the next cursor. Rowid order is insertion order,
/// which is the chronology these tables encode. The generation dispatch is
/// the same per-session [`session_generation`] the paged path uses: the
/// streaming copy once dispatched on table presence alone, and the v1
/// sessions living beside v2 tables in a migrated store read as empty —
/// 321 archives were refused by the coverage gate on 2026-12-06.
pub fn load_database_after(
    located: &Located,
    id: &str,
    after_rowid: i64,
) -> Result<Vec<Value>, ReadError> {
    let path = database_path(&located.path);
    let sql = match session_generation(&path, id)? {
        Generation::Spine => format!(
            "SELECT json_object('rowid',m.rowid,{SPINE_BODY}) FROM session_message m WHERE m.session_id='{id}' AND m.rowid > {after_rowid} ORDER BY m.rowid LIMIT 200"
        ),
        Generation::PartsOnly => format!(
            "SELECT json_object('rowid',p.rowid,'id',p.message_id,'message',json_object('role','assistant'),'parts',json(p.data)) FROM session_part p WHERE p.session_id='{id}' AND p.rowid > {after_rowid} ORDER BY p.rowid LIMIT 200"
        ),
        Generation::V1 => format!(
            "SELECT json_object('rowid',m.rowid,{V1_BODY}) FROM message m WHERE m.session_id='{id}' AND m.rowid > {after_rowid} ORDER BY m.rowid LIMIT 200"
        ),
        Generation::Empty => return Ok(Vec::new()),
    };
    sqlite(&path, &sql)
}

/// The v2 spine envelope, shared by the paged and streaming reads so the two
/// paths cannot drift apart again — the drift was the v1-invisible bug.
/// `parts` is marked as JSON at the outermost level: SQLite does not promise
/// that the mark survives `COALESCE` or a subquery, and without it the parts
/// arrive as one string.
const SPINE_BODY: &str = "'id',m.id,'message',json_object('role',m.type,'time',json_extract(m.data,'$.time'),'agent',json_extract(m.data,'$.agent'),'model',json_extract(m.data,'$.model'),'status',json_extract(m.data,'$.status'),'summary',json_extract(m.data,'$.summary')),'parts',json(CASE WHEN m.type='user' THEN json(json_array(json_object('type','text','text',json_extract(m.data,'$.text')))) ELSE COALESCE(NULLIF((SELECT json(json_group_array(json(p.data) ORDER BY p.ordinal)) FROM session_part p WHERE p.message_id=m.id),'[]'),json(json_array(json_object('type','text','text',COALESCE(json_extract(m.data,'$.text'),json_extract(m.data,'$.summary')))))) END)";

/// The v1 envelope (role inside `message.data`), shared by both read paths.
const V1_BODY: &str = "'id',m.id,'message',json(m.data),'parts',json((SELECT json_group_array(json(p.data)) FROM (SELECT data FROM part WHERE message_id=m.id ORDER BY time_created,id) p))";

pub(crate) fn database_path(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join("opencode.db")
    } else {
        path.to_owned()
    }
}

/// OpenCode generations present in one file, newest first. v1 rows stopped
/// being written on 2026-09-09 and were never copied into v2 — on real stores
/// the two generations do not overlap — so enumerating only the newest table
/// made a whole generation invisible to retention.
pub(crate) fn session_tables(path: &Path) -> Result<Vec<&'static str>, ReadError> {
    let mut tables = Vec::new();
    if has_table(path, "session_v2")? {
        tables.push("session_v2");
    }
    if has_table(path, "session")? {
        tables.push("session");
    }
    Ok(tables)
}

/// Retention export for one session from whichever generation holds its row.
/// v2 keeps parts in `session_part`; v1 keeps messages in `message` with parts
/// in `part`. A session with no parts exports its own row, so the attestation
/// hash still covers a real byte basis even for an empty session.
pub(crate) fn export_session_rows(path: &Path, id: &str) -> Result<Vec<Value>, ReadError> {
    let path = database_path(path);
    for table in session_tables(&path)? {
        let rows = sqlite(
            &path,
            &format!(
                "SELECT json_object('id',id,'directory',directory,'time_created',datetime(time_created/1000,'unixepoch'),'time_updated',datetime(time_updated/1000,'unixepoch')) FROM {table} WHERE id='{id}'"
            ),
        )?;
        if rows.is_empty() {
            continue;
        }
        let parts = match table {
            "session_v2" => {
                let parts = sqlite(
                    &path,
                    &format!(
                        "SELECT json_object('message_id',p.message_id,'ordinal',p.ordinal,'type',p.type,'time_created',datetime(p.time_created/1000,'unixepoch'),'data',json(p.data)) FROM session_part p WHERE p.session_id='{id}' ORDER BY p.message_id,p.ordinal"
                    ),
                )?;
                // The message spine carries every role — export it with the
                // parts so the attested digest covers user input too. The
                // 2026-12-05 digest covered assistant output only, which let a
                // user-less compact attest as complete.
                let messages = sqlite(
                    &path,
                    &format!(
                        "SELECT json_object('id',m.id,'type',m.type,'seq',m.seq,'time_created',datetime(m.time_created/1000,'unixepoch'),'data',json(m.data)) FROM session_message m WHERE m.session_id='{id}' ORDER BY m.seq"
                    ),
                )?;
                let mut exported = messages;
                exported.extend(parts);
                exported
            }
            _ => sqlite(
                &path,
                &format!(
                    "SELECT json_object('id',m.id,'data',m.data,'parts',json((SELECT json_group_array(json(p.data)) FROM (SELECT data FROM part WHERE message_id=m.id ORDER BY time_created,id) p))) FROM message m WHERE m.session_id='{id}' ORDER BY m.time_created,m.id"
                ),
            )?,
        };
        if parts.is_empty() {
            return Ok(rows);
        }
        return Ok(rows.into_iter().chain(parts).collect());
    }
    Ok(Vec::new())
}

/// How many user messages the store itself holds for one session: the floor
/// the compaction coverage gate compares the extracted dialogue against. The
/// 2026-12-05 reader regression hid every user message while the store held
/// 56; the gate turns that regression into a refused compact instead of a
/// destroyed session. Only messages with extractable text count, matching
/// what the reader can project.
pub(crate) fn native_user_message_count(path: &Path, id: &str) -> Result<Option<u64>, ReadError> {
    let path = database_path(path);
    match session_generation(&path, id)? {
        Generation::Spine => {
            let rows = sqlite(
                &path,
                &format!(
                    "SELECT json_object('n',count(*)) FROM session_message WHERE session_id='{id}' AND type='user' AND json_extract(data,'$.text') IS NOT NULL AND json_extract(data,'$.text') <> ''"
                ),
            )?;
            Ok(Some(count_of(&rows)))
        }
        Generation::V1 => {
            let rows = sqlite(
                &path,
                &format!(
                    "SELECT json_object('n',count(*)) FROM message WHERE session_id='{id}' AND json_extract(data,'$.role')='user'"
                ),
            )?;
            Ok(Some(count_of(&rows)))
        }
        // Parts-only stores persist no user rows; an empty id has nothing to
        // count. Both floors are zero, which the coverage gate always meets.
        Generation::PartsOnly | Generation::Empty => Ok(Some(0)),
    }
}

fn count_of(rows: &[Value]) -> u64 {
    rows.first()
        .and_then(|row| row.get("n"))
        .and_then(Value::as_i64)
        .unwrap_or(0) as u64
}

pub(crate) fn database_child_sessions(path: &Path, id: &str) -> Result<Vec<String>, ReadError> {
    let path = database_path(path);
    sqlite(
        &path,
        &format!(
            "SELECT json_object('id',id) FROM {0} WHERE parent_id='{id}' ORDER BY id",
            session_table(&path)?
        ),
    )
    .map(|rows| {
        rows.into_iter()
            .filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect()
    })
}

pub(crate) fn sqlite(path: &Path, sql: &str) -> Result<Vec<Value>, ReadError> {
    // Process-free database access. The old helper spawned `sqlite3` per
    // query: a retention sweep issued >16,000 spawns, each reopening a large
    // database and re-reading its pages — 750 MB/s of I/O, 27k tps, process
    // state U. A single in-process connection keeps the page cache warm and
    // lets WAL readers run in parallel across the sweep's worker threads.
    // One read connection per store per worker thread: the sweep issues
    // thousands of small queries, and opening a connection per query kept the
    // schema parse and header reads on the hot path.
    thread_local! {
        static CONNECTIONS: RefCell<HashMap<PathBuf, rusqlite::Connection>> =
            RefCell::new(HashMap::new());
    }
    CONNECTIONS.with(|cell| {
        let mut cache = cell.borrow_mut();
        if !cache.contains_key(path) {
            let conn = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(|e| err(path, e))?;
            cache.insert(path.to_path_buf(), conn);
        }
        let conn = &cache[path];
        let mut stmt = conn.prepare(sql).map_err(|e| err(path, e))?;
        let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
        let rows = stmt
            .query_map([], |row| {
                let mut object = serde_json::Map::new();
                for (index, name) in names.iter().enumerate() {
                    let value: rusqlite::types::Value = row.get(index)?;
                    let value = match value {
                        rusqlite::types::Value::Null => Value::Null,
                        rusqlite::types::Value::Integer(n) => serde_json::json!(n),
                        rusqlite::types::Value::Real(f) => serde_json::json!(f),
                        // SQL json_object() returns a JSON string in the C API.
                        rusqlite::types::Value::Text(text) => {
                            serde_json::from_str(&text).unwrap_or(Value::String(text))
                        }
                        rusqlite::types::Value::Blob(bytes) => serde_json::json!(bytes),
                    };
                    // The CLI's -json mode flattened a lone json_object(...) into
                    // the row itself; rusqlite uses the full expression as the
                    // column name. Restore that shape: callers read d/n/t.
                    if names.len() == 1 && name.starts_with("json_object(") {
                        if let Value::Object(inner) = value {
                            object.extend(inner);
                            continue;
                        }
                    }
                    object.insert(name.clone(), value);
                }
                Ok(Value::Object(object))
            })
            .map_err(|e| err(path, e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| err(path, e))
    })
}

fn err(path: &Path, e: impl std::fmt::Display) -> ReadError {
    ReadError(format!("read {}: {e}", path.display()))
}

#[cfg(test)]
mod opencode_schema_tests {
    use super::*;
    use crate::conversation::sources::locate;
    use std::fs;

    fn create(db: &Path, sql: &str) {
        let status = std::process::Command::new("sqlite3")
            .arg(db)
            .arg(sql)
            .status()
            .expect("sqlite3 available");
        assert!(status.success(), "fixture schema applies");
    }

    #[test]
    fn v2_schema_reads_part_rows_and_groups_them_by_message() {
        // The live OpenCode layout: session_v2 metadata + session_part rows
        // keyed by (message_id, ordinal). The part rows carry no role — the
        // store persists assistant output only — so every message group is
        // projected as assistant. Non-dialogue part types stay addressable in
        // the events view.
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("opencode.db");
        create(
            &db,
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);\
             CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,time_created INTEGER,data TEXT);\
             INSERT INTO session_v2 VALUES('ses_v2only','ses_parent','/tmp/p',100,200);\
             INSERT INTO session_v2 VALUES('ses_parent',NULL,'/tmp/p',1,2);\
             INSERT INTO session_part VALUES('m1','ses_v2only',0,'text',100,'{\"type\":\"text\",\"text\":\"岡山的問題\"}');\
             INSERT INTO session_part VALUES('m2','ses_v2only',0,'reasoning',110,'{\"type\":\"reasoning\",\"text\":\"internal\"}');\
             INSERT INTO session_part VALUES('m2','ses_v2only',1,'text',111,'{\"type\":\"text\",\"text\":\"已上架\"}');\
             INSERT INTO session_part VALUES('m3','ses_v2only',0,'tool',120,'{\"type\":\"tool\",\"name\":\"shell\"}');",
        );
        let before = fs::read(&db).unwrap();

        let page =
            crate::conversation::read(Some(&db), "opencode", "ses_v2only", "dialogue", 0, 20)
                .unwrap();
        assert_eq!(
            page.records.len(),
            3,
            "every part group with content survives"
        );
        assert_eq!(page.records[0].event["role"], "assistant");
        assert_eq!(page.records[0].event["content"], "岡山的問題");
        assert_eq!(page.records[1].event["role"], "assistant");
        let reasoning_plus_text = page.records[1].event["content"].as_str().unwrap();
        assert!(
            reasoning_plus_text.starts_with("[reasoning sha256=")
                && reasoning_plus_text.ends_with("已上架"),
            "reasoning stays attached to its answer as a digest: {reasoning_plus_text}"
        );
        assert!(
            page.records[2].event["content"]
                .as_str()
                .unwrap()
                .starts_with("[tool sha256="),
            "tool calls stay in the dialogue record as evidence digests"
        );

        let events =
            crate::conversation::read(Some(&db), "opencode", "ses_v2only", "events", 0, 3).unwrap();
        assert_eq!(events.records.len(), 3);
        assert_eq!(
            events.records[1].event["parts"][0]["type"], "reasoning",
            "inline content parts stay addressable in events view"
        );

        assert_eq!(
            database_child_sessions(&db, "ses_parent").unwrap(),
            vec!["ses_v2only".to_string()]
        );
        assert_eq!(fs::read(&db).unwrap(), before, "reads must not mutate");
    }

    #[test]
    fn v2_message_spine_reads_user_messages_with_real_roles() {
        // The live OpenCode layout since the storage split: session_message
        // holds EVERY message with its real role — user input included; user
        // input is absent from session_part. The 2026-12-05 reader regression
        // read parts only, so every projected dialogue and compact was
        // user-less while the store held the user's words.
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("opencode.db");
        create(
            &db,
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);\
              CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);\
              CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,time_created INTEGER,data TEXT);\
              INSERT INTO session_v2 VALUES('ses_live',NULL,'/tmp/p',10,20);\
              INSERT INTO session_message VALUES('m1','ses_live','user',1,100,100,'{\"time\":{\"created\":100},\"text\":\"請看一下柏守學長的群組\"}');\
              INSERT INTO session_message VALUES('m2','ses_live','assistant',2,110,110,'{\"time\":{\"created\":110}}');\
              INSERT INTO session_part VALUES('m2','ses_live',0,'text',110,'{\"type\":\"text\",\"text\":\"找到了，雲端硬碟在這裡\"}');",
        );
        let before = fs::read(&db).unwrap();

        let page = crate::conversation::read(Some(&db), "opencode", "ses_live", "dialogue", 0, 20)
            .unwrap();
        assert_eq!(page.records.len(), 2, "user and assistant both project");
        assert_eq!(page.records[0].event["role"], "user");
        assert_eq!(page.records[0].event["content"], "請看一下柏守學長的群組");
        assert_eq!(page.records[1].event["role"], "assistant");
        assert_eq!(page.records[1].event["content"], "找到了，雲端硬碟在這裡");

        assert_eq!(
            native_user_message_count(&db, "ses_live").unwrap(),
            Some(1),
            "the store-side user floor sees the user message"
        );
        assert_eq!(fs::read(&db).unwrap(), before, "reads must not mutate");
    }

    #[test]
    fn v1_session_inside_a_v2_database_reads_from_its_own_generation() {
        // Both generations share one file. A session whose rows live only in
        // the v1 tables must be read from them — a table-presence check
        // routes it to the empty spine and refuses it unread (the
        // 2026-12-05 sweep failed 325 sessions this way; refusing is the
        // safe failure mode, but the reader should simply see them).
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("opencode.db");
        create(
            &db,
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);\
              CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);\
              CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,time_created INTEGER,data TEXT);\
              CREATE TABLE session(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);\
              CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,data TEXT);\
              CREATE TABLE part(id TEXT PRIMARY KEY,message_id TEXT,time_created INTEGER,data TEXT);\
              INSERT INTO session_v2 VALUES('ses_live',NULL,'/tmp/p',10,20);\
              INSERT INTO session_message VALUES('m1','ses_live','user',1,100,100,'{\"time\":{\"created\":100},\"text\":\"spine question\"}');\
              INSERT INTO session VALUES('ses_legacy',NULL,'/tmp/p',1,2);\
              INSERT INTO message VALUES('mo1','ses_legacy',1,'{\"role\":\"user\"}');\
              INSERT INTO part VALUES('p1','mo1',1,'{\"type\":\"text\",\"text\":\"legacy question\"}');",
        );
        let before = fs::read(&db).unwrap();

        let legacy =
            crate::conversation::read(Some(&db), "opencode", "ses_legacy", "dialogue", 0, 20)
                .unwrap();
        assert_eq!(legacy.records.len(), 1, "the v1 session is visible");
        assert_eq!(legacy.records[0].event["role"], "user");
        assert_eq!(legacy.records[0].event["content"], "legacy question");

        let live = crate::conversation::read(Some(&db), "opencode", "ses_live", "dialogue", 0, 20)
            .unwrap();
        assert_eq!(live.records[0].event["content"], "spine question");

        assert_eq!(
            native_user_message_count(&db, "ses_legacy").unwrap(),
            Some(1),
            "the v1 floor counts the legacy user message"
        );
        assert_eq!(fs::read(&db).unwrap(), before, "reads must not mutate");
    }

    #[test]
    fn streaming_reads_follow_the_per_session_generation_too() {
        // The compaction stream once dispatched on table presence alone: a
        // v1 session living beside v2 tables in a migrated store read as
        // empty, and its archive was refused by the coverage gate (321
        // sessions on the 2026-12-06 measurement store). The stream must use
        // the same per-session dispatch the paged path uses.
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("opencode.db");
        create(
            &db,
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);\
              CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);\
              CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,time_created INTEGER,data TEXT);\
              CREATE TABLE session(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);\
              CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,data TEXT);\
              CREATE TABLE part(id TEXT PRIMARY KEY,message_id TEXT,time_created INTEGER,data TEXT);\
              INSERT INTO session_v2 VALUES('ses_live',NULL,'/tmp/p',10,20);\
              INSERT INTO session_message VALUES('m1','ses_live','user',1,100,100,'{\"time\":{\"created\":100},\"text\":\"spine question\"}');\
              INSERT INTO session VALUES('ses_legacy',NULL,'/tmp/p',1,2);\
              INSERT INTO message VALUES('mo1','ses_legacy',1,'{\"role\":\"user\"}');\
              INSERT INTO part VALUES('p1','mo1',1,'{\"type\":\"text\",\"text\":\"legacy question\"}');",
        );
        let located = Located {
            source: crate::conversation::sources::Source::Opencode,
            path: db,
        };

        let legacy = load_database_after(&located, "ses_legacy", 0).unwrap();
        assert_eq!(legacy.len(), 1, "the v1 session streams its message");
        assert_eq!(legacy[0]["message"]["role"], "user");
        assert_eq!(
            legacy[0]["parts"][0]["text"], "legacy question",
            "the v1 user text survives the streaming envelope"
        );

        let live = load_database_after(&located, "ses_live", 0).unwrap();
        assert_eq!(live[0]["message"]["role"], "user");
        assert_eq!(live[0]["parts"][0]["text"], "spine question");

        let last_rowid = legacy[0]["rowid"].as_i64().unwrap();
        assert!(
            load_database_after(&located, "ses_legacy", last_rowid)
                .unwrap()
                .is_empty(),
            "the rowid cursor terminates the stream"
        );
        assert!(
            load_database_after(&located, "ses_absent", 0)
                .unwrap()
                .is_empty(),
            "an empty session streams nothing instead of erroring"
        );
    }

    #[test]
    fn v1_schema_still_reads_sibling_parts_when_no_v2_table_exists() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("opencode.db");
        create(
            &db,
            "CREATE TABLE session(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_updated INTEGER);\
             CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,data TEXT);\
             CREATE TABLE part(id TEXT PRIMARY KEY,message_id TEXT,time_created INTEGER,data TEXT);\
             INSERT INTO session VALUES('ses_legacy',NULL,'/tmp/p',1);\
             INSERT INTO message VALUES('m1','ses_legacy',1,'{\"role\":\"user\"}');\
             INSERT INTO part VALUES('p1','m1',1,'{\"type\":\"text\",\"text\":\"legacy\"}');",
        );
        let page =
            crate::conversation::read(Some(&db), "opencode", "ses_legacy", "dialogue", 0, 20)
                .unwrap();
        assert_eq!(page.records[0].event["content"], "legacy");
    }

    #[test]
    fn discovery_and_message_loading_follow_one_schema_decision() {
        // A mismatch here would report live sessions as missing: locate() must
        // query the same table that message_sql() reads. The v1 rows were never
        // copied into v2 (0 of 321 ids overlap on real stores), so both
        // generations are enumerated and each is read from its own tables.
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("opencode.db");
        create(
            &db,
            "CREATE TABLE session(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);\
             CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);\
             CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,data TEXT);\
             INSERT INTO session VALUES('ses_legacy','/tmp/p','/tmp/p',1,2);\
             INSERT INTO session_v2 VALUES('ses_live',NULL,'/tmp/p',10,20);\
             INSERT INTO session_part VALUES('m1','ses_live',0,'text','{\"type\":\"text\",\"text\":\"live\"}');",
        );
        let located = locate(Some(&db), "opencode", "ses_live").unwrap();
        assert_eq!(located.path, db.canonicalize().unwrap());
        let page = crate::conversation::read(Some(&db), "opencode", "ses_live", "dialogue", 0, 20)
            .unwrap();
        assert_eq!(page.records[0].event["content"], "live");
    }
}

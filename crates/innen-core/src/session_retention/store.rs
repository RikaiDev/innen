//! The store-adapter port: per-source knowledge of how to enumerate, hash and
//! relate a native session store.
//!
//! Schema evolution — OpenCode's `session_v2`/`session` table split, file-based
//! message storage, per-tool quirks — is the adapter's own concern. The
//! retention policy consumes the [`StoreAdapter`] port and never matches on
//! [`Source`]. Adding a source means implementing the trait and registering it
//! in [`adapter_for`]; a source whose storage layout changes fixes it inside
//! its own adapter.
//!
//! Deletion is intentionally NOT part of this port: it has its own adapter
//! module (`delete_adapter`) with CLI runners and guarded SQL mutations.

use super::archive::{antigravity_targets, hash_file, hash_targets, Bundle};
use super::Error;
use crate::conversation::resume::{
    scan_antigravity_sessions, scan_codex_sessions, scan_copilot_sessions,
    scan_dash_named_projects, scan_grok_sessions, scan_kilo_sessions, scan_kiro_sessions,
    scan_mcode_sessions, scan_opencode_sessions, Candidate,
};
use crate::conversation::sources::{self, Source};
use crate::conversation::ReadError;
use crate::ids::sha256_hex;
use std::path::{Path, PathBuf};

/// One adapter per storage layout. Unit structs: adapters are stateless —
/// every fact they need comes from the candidate or the store root.
pub(super) struct DashNamedStore;
pub(super) struct CodexStore;
pub(super) struct AntigravityStore;
pub(super) struct OpencodeStore;
pub(super) struct McodeStore;
pub(super) struct CopilotStore;
pub(super) struct GrokStore;
pub(super) struct KiloStore;
pub(super) struct KiroStore;

pub(crate) trait StoreAdapter: Sync {
    /// Every native session in the store, across all storage generations the
    /// source has ever used. Generation and schema evolution live here. The
    /// source being scanned is passed in: shared-layout adapters stamp it on
    /// the candidates they emit.
    fn candidates(&self, _source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError>;
    /// The content basis for retention attestation: bytes covering the
    /// session's real data, plus the deletion targets.
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error>;
    /// Sessions a delete would also remove (subagents, forks).
    fn child_sessions(&self, candidate: &Candidate) -> Result<Vec<String>, Error>;
}

macro_rules! hash_file_bundle {
    ($candidate:expr) => {{
        let (sha256, bytes) = hash_file(&$candidate.path)?;
        Ok(Bundle {
            sha256,
            bytes,
            targets: vec![$candidate.path.clone()],
        })
    }};
}

impl StoreAdapter for DashNamedStore {
    fn candidates(&self, source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError> {
        let mut candidates = Vec::new();
        let empty: [PathBuf; 0] = [];
        scan_dash_named_projects(source, root, &empty, &mut candidates)?;
        Ok(candidates)
    }
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error> {
        hash_file_bundle!(candidate)
    }
    fn child_sessions(&self, _candidate: &Candidate) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }
}

impl StoreAdapter for CodexStore {
    fn candidates(&self, _source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError> {
        let mut candidates = Vec::new();
        let empty: [PathBuf; 0] = [];
        scan_codex_sessions(root, &empty, &mut candidates)?;
        Ok(candidates)
    }
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error> {
        hash_file_bundle!(candidate)
    }
    fn child_sessions(&self, _candidate: &Candidate) -> Result<Vec<String>, Error> {
        // Codex children are handled by purge's own live-children check so a
        // parent and its subagent are refused together.
        Ok(Vec::new())
    }
}

impl StoreAdapter for AntigravityStore {
    fn candidates(&self, _source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError> {
        let mut candidates = Vec::new();
        let empty: [PathBuf; 0] = [];
        scan_antigravity_sessions(root, &empty, &mut candidates)?;
        Ok(candidates)
    }
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error> {
        let targets = antigravity_targets(&candidate.path, &candidate.id);
        hash_targets(&targets)
    }
    fn child_sessions(&self, _candidate: &Candidate) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }
}

impl StoreAdapter for OpencodeStore {
    fn candidates(&self, _source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError> {
        let mut candidates = Vec::new();
        let empty: [PathBuf; 0] = [];
        scan_opencode_sessions(root, &empty, &mut candidates)?;
        Ok(candidates)
    }
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error> {
        // The adapter owns the generation split: v2 rows carry their parts in
        // `session_part`, v1 rows in `message`/`part`, and one generation was
        // never copied into the other. See `export_session_rows`.
        let rows = sources::export_session_rows(&candidate.path, &candidate.id)
            .map_err(|error| Error::Conversation(error.to_string()))?;
        let bytes = serde_json::to_vec(&rows).expect("database export serializes");
        Ok(Bundle {
            sha256: sha256_hex(&bytes),
            bytes: bytes.len() as u64,
            targets: vec![candidate.path.clone()],
        })
    }
    fn child_sessions(&self, candidate: &Candidate) -> Result<Vec<String>, Error> {
        sources::database_child_sessions(&candidate.path, &candidate.id)
            .map_err(|error| Error::Conversation(error.to_string()))
    }
}

impl StoreAdapter for McodeStore {
    fn candidates(&self, _source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError> {
        let mut candidates = Vec::new();
        let empty: [PathBuf; 0] = [];
        scan_mcode_sessions(root, &empty, &mut candidates)?;
        Ok(candidates)
    }
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error> {
        hash_file_bundle!(candidate)
    }
    fn child_sessions(&self, _candidate: &Candidate) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }
}

impl StoreAdapter for CopilotStore {
    fn candidates(&self, _source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError> {
        let mut candidates = Vec::new();
        let empty: [PathBuf; 0] = [];
        scan_copilot_sessions(root, &empty, &mut candidates)?;
        Ok(candidates)
    }
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error> {
        hash_file_bundle!(candidate)
    }
    fn child_sessions(&self, _candidate: &Candidate) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }
}

impl StoreAdapter for GrokStore {
    fn candidates(&self, _source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError> {
        let mut candidates = Vec::new();
        let empty: [PathBuf; 0] = [];
        scan_grok_sessions(root, &empty, &mut candidates)?;
        Ok(candidates)
    }
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error> {
        hash_file_bundle!(candidate)
    }
    fn child_sessions(&self, _candidate: &Candidate) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }
}

impl StoreAdapter for KiloStore {
    fn candidates(&self, _source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError> {
        let mut candidates = Vec::new();
        let empty: [PathBuf; 0] = [];
        scan_kilo_sessions(root, &empty, &mut candidates)?;
        Ok(candidates)
    }
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error> {
        let rows = sources::kilo_db::load_database_session(&candidate.path, &candidate.id)
            .map_err(|error| Error::Conversation(error.to_string()))?;
        let bytes = serde_json::to_vec(&rows).expect("database export serializes");
        Ok(Bundle {
            sha256: sha256_hex(&bytes),
            bytes: bytes.len() as u64,
            targets: vec![candidate.path.clone()],
        })
    }
    fn child_sessions(&self, candidate: &Candidate) -> Result<Vec<String>, Error> {
        sources::kilo_db::database_child_sessions(&candidate.path, &candidate.id)
            .map_err(|error| Error::Conversation(error.to_string()))
    }
}

impl StoreAdapter for KiroStore {
    fn candidates(&self, _source: Source, root: &Path) -> Result<Vec<Candidate>, ReadError> {
        let mut candidates = Vec::new();
        let empty: [PathBuf; 0] = [];
        scan_kiro_sessions(root, &empty, &mut candidates)?;
        Ok(candidates)
    }
    fn bundle(&self, candidate: &Candidate) -> Result<Bundle, Error> {
        hash_file_bundle!(candidate)
    }
    fn child_sessions(&self, _candidate: &Candidate) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }
}

/// The registry: `Source` → adapter. Sources without a native session store
/// (no scan) return `None` and contribute no candidates.
pub(crate) fn adapter_for(source: Source) -> Option<&'static dyn StoreAdapter> {
    match source {
        Source::Claude | Source::Qwen => Some(&DashNamedStore),
        Source::Codex => Some(&CodexStore),
        Source::Antigravity => Some(&AntigravityStore),
        Source::Opencode => Some(&OpencodeStore),
        Source::Mcode => Some(&McodeStore),
        Source::Copilot => Some(&CopilotStore),
        Source::Grok => Some(&GrokStore),
        Source::Kilo => Some(&KiloStore),
        Source::Kiro => Some(&KiroStore),
        Source::Cursor | Source::Gemini | Source::Vscode | Source::Freebuff => None,
    }
}

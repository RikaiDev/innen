//! Evidence-gated retention for native coding-tool conversations.
//!
//! innen exists to save tokens: continuing work from innen must cost less than
//! rereading a native transcript. Age alone never authorizes deletion. A session
//! becomes eligible once a proof binds its current native bytes to knowledge
//! nodes linked to the canonical conversation node: either an explicit
//! attestation, or the compact transcript `sweep` writes for a closed session
//! (user/assistant dialogue with source line numbers; tool output and
//! attachments dropped). Raw native bundles and duplicate archives are never
//! retention outputs.

use crate::conversation::resume::{find_all_candidates, Candidate};
use crate::conversation::sources::{self, Source};
use crate::journal::{observed_utc_now, Journal};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

mod activity;
mod archive;
mod attest;
mod compact;
mod delete_adapter;
mod facts;
mod idle;
mod injected;
mod inventory;
mod layers;
mod plan;
mod policy;
mod purge;
mod receipt;
mod store;
mod support;
mod sweep;
mod types;
mod upkeep;
mod value;

pub use attest::attest;
pub use compact::{CompactRecord, COMPACT_DIR};
pub use delete_adapter::retention_source_names;
pub use inventory::{inventory, summarize_inventory};
pub use purge::purge;
pub(crate) use store::adapter_for;
pub use sweep::{sweep, SweepItem, SweepReceipt};
pub use types::{
    Assessment, Attestation, Error, InventorySourceSummary, InventorySummary, PurgeReceipt,
};
pub use upkeep::StoreUpkeep;

pub use injected::read_injected_context;
#[cfg(test)]
use inventory::inventory_of;
use inventory::inventory_with_graph;
use purge::{purge_candidate, JournalScope};
pub use support::record_query_telemetry;
pub(crate) use support::SessionEventIndex;
use support::{hard_links, io, load_graph};
use types::{
    TargetIdentity, BLOCKER_ACTIVITY_UNKNOWN, BLOCKER_ASSESSMENT_ERROR,
    BLOCKER_ATTESTATION_MISSING, BLOCKER_CHILD_SESSIONS, BLOCKER_KNOWLEDGE_MISSING, SCHEMA,
};

#[cfg(test)]
use activity::session_activity;
use activity::{assess_activity, Activity};
use archive::{
    bundle, candidate_targets, find_candidate, measured_bytes, source_fingerprint, Bundle,
};
use compact::compact_and_attest;
use delete_adapter::delete_candidate;
use facts::SharedFacts;
use policy::{assess_candidate_with_graph, build_hash_index, AssessmentIndex};
use receipt::{record_purge_attempt, record_purge_failure};

#[cfg(test)]
mod tests;

//! The sweep's plan: what happens to every session, decided once and before
//! anything is deleted.
//!
//! Classification used to read the store as it was at each invocation, and the
//! sweep itself changes the store. Purging the subagent sessions of a
//! conversation made the conversation look childless, so the next slice
//! treated a kept parent as deletable; purging most runs of a template left
//! the last two looking like conversations. The plan therefore covers whole
//! families, and what earlier sweeps removed is read back from the journal.

use super::facts::SharedFacts;
use super::types::BLOCKER_NEEDS_COMPRESSION;
use super::*;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    /// Left alone, with the reason the receipt reports.
    Keep(&'static str),
    /// Dispatch noise: removed under the aggregate record.
    Drop,
    /// Stored in the journal first, then removed.
    Store,
}

pub(super) const KEEP_IN_PROGRESS: &str = "in progress";
pub(super) const KEEP_CLEANED: &str = "already cleaned";
const KEEP_UNVERIFIED: &str = "state could not be verified";
const KEEP_BLOCKED: &str = "blocked by a retention gate";
const KEEP_FAMILY: &str = "a child session is kept";

pub(super) type Key = (String, String);

pub(super) fn key(source: &str, id: &str) -> Key {
    (source.to_string(), id.to_string())
}

/// What earlier sweeps removed, as far as it decides about what is left.
#[derive(Default)]
pub(super) struct Memory {
    parents: HashSet<String>,
    pub(super) templates: HashSet<String>,
}

impl Memory {
    pub(super) fn from_events(events: &[Value]) -> Self {
        let mut memory = Self::default();
        for event in events {
            let payload = &event["payload"];
            if event["op"] == "retention.aggregate_purge" {
                let strings = |field: &str| {
                    payload[field]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|value| value.as_str().map(str::to_owned))
                        .collect::<Vec<_>>()
                };
                memory.parents.extend(strings("parents"));
                memory.templates.extend(strings("templates"));
            } else if payload["type"] == "SessionPurgeReceipt" {
                memory
                    .parents
                    .extend(payload["parent_id"].as_str().map(str::to_owned));
            }
        }
        memory
    }
}

pub(super) struct Plan {
    actions: HashMap<Key, Action>,
    parent_of: HashMap<Key, Key>,
}

impl Plan {
    pub(super) fn build(
        candidates: &BTreeMap<(String, String), &Candidate>,
        assessments: &[Assessment],
        facts: &SharedFacts,
        memory: &Memory,
    ) -> Self {
        let mut parent_of = HashMap::new();
        for candidate in candidates.values() {
            if let Some(parent) = facts.parent_of(candidate) {
                let source = candidate.source.as_str();
                parent_of.insert(key(source, &candidate.id), key(source, &parent));
            }
        }
        let parents: HashSet<&Key> = parent_of.values().collect();
        let mut actions = HashMap::new();
        for item in assessments {
            let own = key(&item.source, &item.session_id);
            let Some(candidate) = candidates.get(&(item.session_id.clone(), item.source.clone()))
            else {
                continue;
            };
            let led_others = !parent_of.contains_key(&own)
                && (parents.contains(&own) || memory.parents.contains(&item.session_id));
            actions.insert(own, decide(candidate, item, facts, led_others));
        }
        // Removing a parent can remove its children, and a kept child without
        // its parent loses its context: a kept session keeps its ancestors.
        let kept: Vec<Key> = actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Keep(reason) if *reason != KEEP_CLEANED))
            .map(|(id, _)| id.clone())
            .collect();
        for mut id in kept {
            for _ in 0..64 {
                let Some(parent) = parent_of.get(&id) else {
                    break;
                };
                if let Some(action) = actions.get_mut(parent) {
                    if !matches!(action, Action::Keep(_)) {
                        *action = Action::Keep(KEEP_FAMILY);
                    }
                }
                id = parent.clone();
            }
        }
        Self { actions, parent_of }
    }

    pub(super) fn action(&self, item: &Assessment) -> Action {
        self.actions
            .get(&key(&item.source, &item.session_id))
            .copied()
            .unwrap_or(Action::Keep(KEEP_UNVERIFIED))
    }

    pub(super) fn parent(&self, source: &str, id: &str) -> Option<&str> {
        self.parent_of
            .get(&key(source, id))
            .map(|(_, parent)| parent.as_str())
    }

    pub(super) fn depth(&self, source: &str, id: &str) -> usize {
        let mut depth = 0;
        let mut current = key(source, id);
        // The bound ends a malformed cycle; the purge still guards.
        while let Some(parent) = self.parent_of.get(&current) {
            depth += 1;
            if depth > 64 {
                break;
            }
            current = parent.clone();
        }
        depth
    }

    /// Drop from `scheduled` every session with a child this slice leaves for
    /// a later one, so a parent never goes before its children.
    pub(super) fn defer_parents(&self, scheduled: &mut HashSet<Key>) {
        loop {
            let waiting: Vec<Key> = self
                .parent_of
                .iter()
                .filter(|(child, parent)| {
                    scheduled.contains(*parent)
                        && !scheduled.contains(*child)
                        && matches!(self.actions.get(*child), Some(Action::Drop | Action::Store))
                })
                .map(|(_, parent)| parent.clone())
                .collect();
            if waiting.is_empty() {
                return;
            }
            for id in waiting {
                scheduled.remove(&id);
            }
        }
    }
}

fn decide(
    candidate: &Candidate,
    item: &Assessment,
    facts: &SharedFacts,
    led_others: bool,
) -> Action {
    if item.in_progress {
        return Action::Keep(KEEP_IN_PROGRESS);
    }
    if item.already_cleaned {
        return Action::Keep(KEEP_CLEANED);
    }
    // Children are the plan's own business: they go first or keep the parent.
    let gates: BTreeSet<&str> = item
        .blocker_codes
        .iter()
        .map(String::as_str)
        .filter(|code| *code != BLOCKER_CHILD_SESSIONS)
        .collect();
    if gates.contains(BLOCKER_ACTIVITY_UNKNOWN) || gates.contains(BLOCKER_ASSESSMENT_ERROR) {
        return Action::Keep(KEEP_UNVERIFIED);
    }
    let db = super::activity::shared_store_db(candidate);
    // A session that dispatched others is a conversation, however short.
    if facts.is_empty(candidate)
        || (!led_others && value::is_dispatch_noise_with(candidate, db.as_deref(), Some(facts)))
    {
        return Action::Drop;
    }
    let needs_only_storing = gates.is_empty()
        || gates == BTreeSet::from([BLOCKER_ATTESTATION_MISSING])
        || gates == BTreeSet::from([BLOCKER_NEEDS_COMPRESSION]);
    if needs_only_storing {
        Action::Store
    } else {
        Action::Keep(KEEP_BLOCKED)
    }
}

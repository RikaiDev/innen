//! Write-path preflight for CLI `graph node` and `graph relate`.

// CLI write-path helpers, extracted from `src/main.rs`.
//
// Placement choice: graph write-path rules live in the core crate, not the
// binary, to reuse `NodeType`/`EdgeType`/`validate`/`materialize` without
// widening visibility; config persistence lives in `config.rs`. `src/main.rs`
// calls these thinly. Behavior is byte-identical to the former inline code —
// existing CLI golden tests are the lock and pass unchanged.

use super::adjacency::{
    has_valid_provenance, validate, AdjacencyError, EdgeType, Endpoint, NodeType,
};
use super::materialize::{is_uri_shape, Folder};
use super::replay::{replay, Fields};
use std::path::Path;

/// Why [`check_node_provenance`] rejected a `node.upsert` write.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NodeProvenanceError {
    #[error("custom node kind requires non-empty --provenance")]
    MissingProvenance,
}

/// CLI `graph node` custom-provenance rule (mirrors [`validate`] open-world
/// rule for the single-node case): a [`NodeType::Custom`] kind needs
/// `provenance = Some(non-empty)`, else [`NodeProvenanceError::MissingProvenance`].
/// Error string is pinned to the former binary message.
pub fn check_node_provenance(
    kind: &NodeType,
    provenance: Option<&str>,
) -> Result<(), NodeProvenanceError> {
    if matches!(kind, NodeType::Custom(_)) && provenance.is_none_or(|p| p.trim().is_empty()) {
        return Err(NodeProvenanceError::MissingProvenance);
    }
    Ok(())
}

/// CLI `graph relate` validation: resolve endpoint kinds from current
/// materialized state, then run [`validate`] plus the dangling-node fallback.
///
/// Mirrors the former binary `cmd_graph_relate` lines byte-for-byte:
/// * Best-effort [`crate::journal::Journal::open`] + `read_all` + [`materialize`];
///   open/read failures fall through to the fallback below (journal permits
///   dangling; doctor reports).
/// * Missing nodes skip table validation; the fallback still enforces URI
///   legality (non-`LOCATED_AT`/`ORIGINATED_AT`/custom edge under a URI target
///   fails as `IllegalPair` with `from: "?"`) and the custom-party provenance
///   rule (fails as [`AdjacencyError::MissingProvenance`]).
/// * Both messages match the former `eprintln!` strings exactly when the caller
///   prints `error: {e}`.
pub fn validate_relate_request(
    root: &Path,
    from: &str,
    edge: &EdgeType,
    to: &str,
    provenance: Option<&str>,
) -> Result<(), AdjacencyError> {
    let mut from_ty_opt: Option<NodeType> = None;
    let mut to_ep_opt: Option<Endpoint> = None;
    if let Ok(m) = replay(root, Fields::Only(&["type"]), None, true) {
        let node_type = |id: &str| {
            m.nodes.get(id).map(|node| {
                node.get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Custom")
                    .parse::<NodeType>()
                    .unwrap()
            })
        };
        from_ty_opt = node_type(from);
        to_ep_opt = if is_uri_shape(to) {
            Some(Endpoint::Uri(to.to_string()))
        } else {
            node_type(to).map(Endpoint::Node)
        };
    }
    if let (Some(from_ty), Some(to_ep)) = (from_ty_opt, to_ep_opt) {
        validate(&from_ty, edge, &to_ep, provenance)
    } else {
        let edge_is_custom = matches!(edge, EdgeType::Custom(_));
        let to_is_uri = is_uri_shape(to);
        if edge_is_custom || to_is_uri {
            if to_is_uri
                && !matches!(
                    edge,
                    EdgeType::LocatedAt | EdgeType::OriginatedAt | EdgeType::Custom(_)
                )
            {
                return Err(AdjacencyError::IllegalPair {
                    from: "?".to_string(),
                    edge: edge.to_string(),
                    to: to.to_string(),
                });
            }
            if edge_is_custom && provenance.is_none_or(|p| p.trim().is_empty()) {
                return Err(AdjacencyError::MissingProvenance);
            }
        }
        Ok(())
    }
}

/// Why a strict CLI `graph relate` preflight failed before any journal write.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RelateRequestError {
    #[error("cannot read graph journal {path}: {detail}")]
    JournalRead { path: String, detail: String },
    #[error("invalid graph journal {path} at line {line}: {detail}")]
    InvalidJournal {
        path: String,
        line: usize,
        detail: String,
    },
    #[error("missing graph endpoint: {role} {id:?}")]
    MissingEndpoint { role: &'static str, id: String },
    #[error(transparent)]
    Adjacency(#[from] AdjacencyError),
}

/// Strict CLI `graph relate` validation over exact node IDs.
///
/// Unlike [`validate_relate_request`], this preflight reads the journal
/// without opening it through [`crate::journal::Journal`], so corrupt input is
/// reported without quarantine or repair. Missing journals represent an empty
/// graph. Every non-empty line must deserialize as a complete journal entry.
///
/// `allow_dangling` permits missing node endpoints for intentional migrations
/// and out-of-order ingestion. It does not bypass URI legality, custom-party
/// provenance, or adjacency validation when both endpoint kinds are known.
pub fn validate_relate_request_strict(
    root: &Path,
    from: &str,
    edge: &EdgeType,
    to: &str,
    provenance: Option<&str>,
    allow_dangling: bool,
) -> Result<(), RelateRequestError> {
    let journal_path = root.join(".innen/journal.jsonl");
    let read_error = |error: std::io::Error| RelateRequestError::JournalRead {
        path: journal_path.display().to_string(),
        detail: error.to_string(),
    };
    let mut folder = Folder::new(Fields::Only(&["type"]));
    let mut invalid = None;
    crate::journal::for_each_line(root, |line| {
        match serde_json::from_slice::<crate::journal::JournalEntry>(line.bytes) {
            Ok(entry) => folder.apply(&entry.op, &entry.payload, Some(&entry.observed_utc)),
            Err(error) if invalid.is_none() => invalid = Some((line.number, error.to_string())),
            Err(_) => {}
        }
        Ok::<(), std::io::Error>(())
    })
    .map_err(read_error)?;
    if let Some((line, detail)) = invalid {
        return Err(RelateRequestError::InvalidJournal {
            path: journal_path.display().to_string(),
            line,
            detail,
        });
    }
    let graph = folder.finish(None, true);
    let from_ty = graph.nodes.get(from).map(|node| {
        node.get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("Custom")
            .parse::<NodeType>()
            .unwrap()
    });
    let to_endpoint = if is_uri_shape(to) {
        Some(Endpoint::Uri(to.to_string()))
    } else {
        graph.nodes.get(to).map(|node| {
            let kind = node
                .get("type")
                .and_then(|value| value.as_str())
                .unwrap_or("Custom")
                .parse::<NodeType>()
                .unwrap();
            Endpoint::Node(kind)
        })
    };

    if from_ty.is_none() && !allow_dangling {
        return Err(RelateRequestError::MissingEndpoint {
            role: "--from",
            id: from.to_string(),
        });
    }
    if to_endpoint.is_none() && !allow_dangling {
        return Err(RelateRequestError::MissingEndpoint {
            role: "--to",
            id: to.to_string(),
        });
    }

    if let (Some(from_ty), Some(to_endpoint)) = (&from_ty, &to_endpoint) {
        return validate(from_ty, edge, to_endpoint, provenance).map_err(Into::into);
    }

    if let Some(Endpoint::Uri(uri)) = &to_endpoint {
        if !matches!(
            edge,
            EdgeType::LocatedAt | EdgeType::OriginatedAt | EdgeType::Custom(_)
        ) {
            return Err(AdjacencyError::IllegalPair {
                from: "?".to_string(),
                edge: edge.to_string(),
                to: uri.clone(),
            }
            .into());
        }
    }

    let custom_party = matches!(from_ty, Some(NodeType::Custom(_)))
        || matches!(edge, EdgeType::Custom(_))
        || matches!(to_endpoint, Some(Endpoint::Node(NodeType::Custom(_))));
    if custom_party && !has_valid_provenance(provenance) {
        return Err(AdjacencyError::MissingProvenance.into());
    }
    Ok(())
}

//! The shape an event must have before it is written.

use serde_json::Value;

use super::{JournalError, ALLOWED_OPS};

/// Minimal per-op shape check. Unknown ops are rejected before any disk
/// write; full type validation is not enforced.
pub(super) fn validate(op: &str, payload: &Value) -> Result<(), JournalError> {
    if !ALLOWED_OPS.contains(&op) {
        return Err(JournalError::UnknownOp(op.to_string()));
    }
    let obj = payload.as_object().ok_or_else(|| {
        JournalError::SchemaViolation(format!("{op}: payload must be a JSON object"))
    })?;
    let need = |key: &str| match obj.get(key) {
        Some(Value::String(_)) => Ok(()),
        _ => Err(JournalError::SchemaViolation(format!(
            "{op}: requires string field `{key}`"
        ))),
    };
    match op {
        "node.upsert" => need("id")?,
        "edge.assert" | "edge.retract" => {
            need("from")?;
            need("to")?;
            need("type")?;
        }
        "config.set" => need("key")?,
        // The aggregate record names its own schema so a reader can tell one
        // sweep's bulk removal from the next without knowing the op history.
        "retention.aggregate_purge" => need("schema")?,
        _ => unreachable!("op membership checked above"),
    }
    Ok(())
}

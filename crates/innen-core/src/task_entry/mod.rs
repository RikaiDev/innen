//! Task-context entry: evidence-backed resolution of intent, assets, projects,
//! and baselines without requiring project IDs or falling back to cwd.

mod admission;
mod budget;
mod compress;
mod coverage;
mod entry;
mod expansion;
mod fallback;
mod fts;
mod node_identity;
mod output;
mod query_terms;
mod render;
mod resolution;
mod traversal;
mod types;

pub use entry::task_entry;
pub use node_identity::node_searchable_text;
pub use query_terms::{extract_query_terms, has_asset_edit_intent};
pub use render::render;
pub use types::TaskEntryOptions;

#[cfg(test)]
mod tests;

//! Durable v0.2 state and operation-progress ownership.
//!
//! The state repository is the only layer that serializes Known facts, owns the exclusive lock, and advances operation status.  It does not inspect resource targets or select lifecycle actions.

mod codec;
pub(crate) mod directory_copy;
pub(crate) use codec::{validate_current_state_bytes, validate_schema_seven_file_state_bytes};
pub(crate) mod operation;
pub(crate) mod repository;
pub(crate) mod task_artifact;
pub(crate) mod task_document;
pub(crate) mod task_record;

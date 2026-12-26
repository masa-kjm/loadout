//! Lifecycle coordination without resource-policy or persistence shortcuts.

pub(crate) mod adoption;
pub(crate) mod apply;
mod dispatch;
pub(crate) mod queries;
pub(crate) mod task;
pub(crate) mod task_backend;
pub(crate) mod task_builder;
pub(crate) mod update;

#[allow(dead_code)]
mod directory_copy;

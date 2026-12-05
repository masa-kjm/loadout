//! Read-only filesystem observations used at lifecycle boundaries.

pub(crate) mod file_link;
pub(crate) mod source;
#[allow(dead_code)]
pub(crate) mod task;
#[allow(dead_code)]
pub(crate) mod task_approval;

#[allow(dead_code)]
pub(crate) mod directory_copy;

#[allow(dead_code)]
pub(crate) mod path_claims;

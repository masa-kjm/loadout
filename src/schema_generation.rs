//! Current generation shared by normal profile and state documents.

pub(crate) const CURRENT_MANAGED_GENERATION: u32 = 10;

#[cfg(test)]
#[allow(unused_macros)]
macro_rules! current_profile {
    ($body:literal) => {
        concat!("schema_version: 10", $body)
    };
}

#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use current_profile;

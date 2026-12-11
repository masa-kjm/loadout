//! Current generation shared by normal profile and state documents.

pub(crate) const CURRENT_MANAGED_GENERATION: u32 = 8;

#[cfg(test)]
#[allow(unused_macros)]
macro_rules! current_profile {
    ($body:literal) => {
        if $crate::schema_generation::CURRENT_MANAGED_GENERATION == 8 {
            concat!("schema_version: 8", $body)
        } else {
            concat!("schema_version: 7", $body)
        }
    };
}

#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use current_profile;

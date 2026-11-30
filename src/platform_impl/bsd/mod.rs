mod bind;

#[allow(clippy::module_inception)]
pub(crate) mod bsd;

pub(crate) use bsd::Handle;

pub use bsd::ifname_to_index;

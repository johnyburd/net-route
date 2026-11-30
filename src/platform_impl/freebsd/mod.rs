mod bind;

#[allow(clippy::module_inception)]
pub(crate) mod freebsd;

pub(crate) use freebsd::Handle;

pub use freebsd::ifname_to_index;

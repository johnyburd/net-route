// Unified macOS / FreeBSD routing-socket backend.
#[cfg(all(any(target_os = "macos", target_os = "freebsd"), not(doc)))]
mod bsd;
#[cfg(all(any(target_os = "macos", target_os = "freebsd"), not(doc)))]
pub use bsd::ifname_to_index;
#[cfg(all(any(target_os = "macos", target_os = "freebsd"), not(doc)))]
pub(crate) use bsd::Handle as PlatformHandle;

#[cfg(all(target_os = "linux", not(doc)))]
mod linux;
#[cfg(all(target_os = "linux", not(doc)))]
pub(crate) use linux::Handle as PlatformHandle;

#[cfg(all(target_os = "windows", not(doc)))]
mod windows;
#[cfg(all(target_os = "windows", not(doc)))]
pub(crate) use self::windows::Handle as PlatformHandle;

#[cfg(doc)]
pub(crate) struct PlatformHandle;

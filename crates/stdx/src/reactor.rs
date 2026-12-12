//! Level-triggered readiness.

#[cfg(all(target_os = "linux", feature = "live"))]
mod linux;
#[cfg(all(target_os = "linux", feature = "live"))]
pub use linux::Poll;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interest {
    Read,
    Write,
    Both,
}

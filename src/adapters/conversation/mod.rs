//! The conversation receiver, its scheduler and the operator policy that gates them.
//!
//! Transport- and daemon-neutral: nothing here names the daemon or the peer transport.

pub mod policy;
pub mod receiver;
pub mod scheduler;
#[cfg(test)]
pub(crate) mod test_support;

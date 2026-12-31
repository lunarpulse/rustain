//! The conversation receiver, its scheduler and the operator policy that gates them.
//!
//! Transport- and daemon-neutral: nothing here names the daemon or the peer transport.

pub mod attempts;
pub mod consent;
#[cfg(test)]
mod local_tests;
#[cfg(test)]
mod owned_tests;
pub mod policy;
pub mod receiver;
#[cfg(unix)]
pub mod room_input;
#[cfg(all(test, unix))]
mod room_input_tests;
pub mod scheduler;
pub mod scope;
#[cfg(test)]
pub(crate) mod test_support;
pub mod words;

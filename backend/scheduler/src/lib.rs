//! Generic interview scheduling.
//!
//! This crate holds the pure scheduling logic: given people, groups, their
//! availability and existing commitments, it works out which meeting windows
//! can be offered and who sits on each panel. It performs no I/O and knows
//! nothing about chaos; the server's `service::interview_scheduling` module
//! adapts chaos data to and from these types.
//!
//! The types and functions arrive in Phase 2 of the interview scheduling plan.

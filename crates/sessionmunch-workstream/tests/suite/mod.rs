//! This crate's integration tests. Included from `src/lib.rs` under
//! `#[cfg(test)]`, so they compile into the crate's own harness and cost no
//! extra binary. A new file must be declared below.

mod artifact_storage;
mod digest;
mod digest_eval;
// The capture host is Unix-only (fails closed elsewhere), so its
// regression suite is too.
#[cfg(unix)]
mod capture_host_regressions;

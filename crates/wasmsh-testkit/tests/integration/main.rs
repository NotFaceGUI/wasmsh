//! Consolidated non-suite integration tests for `wasmsh-testkit`.
//!
//! `suite_runner` remains a standalone integration test target because CI,
//! release workflows, and docs invoke `cargo test -p wasmsh-testkit --test suite_runner`.

mod etl_acceptance;
mod invariants;

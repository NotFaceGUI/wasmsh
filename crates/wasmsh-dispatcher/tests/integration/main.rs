//! Consolidated integration tests for `wasmsh-dispatcher`.
//!
//! Grouping integration tests into a single binary avoids linking separate
//! `axum`/`reqwest`/`tokio` executables and `.pdb` files per test file.

mod drain_mode;
mod health_contract;
mod router_order;
mod service_http;
mod session_affinity;

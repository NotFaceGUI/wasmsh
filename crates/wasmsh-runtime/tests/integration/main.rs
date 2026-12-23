//! Consolidated integration tests for `wasmsh-runtime`.
//!
//! Grouping integration tests into a single binary avoids duplicating full
//! runtime link outputs and `.pdb` files across multiple test executables.

mod common;
mod output_process_substitution;
mod runtime_protocol;
mod shared_io;

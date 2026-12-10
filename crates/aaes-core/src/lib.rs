//! AAES core: pure, synchronous building blocks with no I/O.
//!
//! - [`command`]: shell command → command family (shared with `aaes mine`).
//! - [`outline`]: deterministic structural outlines with exact line ranges (ADR-022).
//! - [`mcp`]: loss-aware shaping of large MCP tool results (prototype, off by default).
//! - [`shape`]: large-file read shaping and search-result shaping (FUN-025, FUN-026).

pub mod command;
pub mod mcp;
pub mod outline;
pub mod shape;

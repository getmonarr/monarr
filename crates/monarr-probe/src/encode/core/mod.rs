//! Codec-agnostic video encoding primitives shared across native backends.
//! All routines are safe Rust designed for LLVM auto-vectorization and
//! zero per-frame heap allocation on steady-state encoding paths.

pub(crate) mod bits;
pub(crate) mod me;
pub(crate) mod metrics;
pub(crate) mod plane;
pub(crate) mod rc;
pub(crate) mod threads;

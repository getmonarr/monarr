//! Codec-agnostic decode primitives shared across native video decoders:
//! padded reference picture pool, NEON-friendly motion compensation, and
//! loop-filter edge kernels.

pub(crate) mod deblock;
pub(crate) mod dpb;
pub(crate) mod mc;

//! Synthetic signed input for scripts/verify_mycelium_m1.py. No profile,
//! supplied files, networking, persistent signing key or operator endpoint.
#![forbid(unsafe_code)]

#[path = "../tests/support/reader_catalog.rs"]
mod reader_catalog;

fn main() {
    println!(
        "{}",
        serde_json::to_string(&reader_catalog::manifests()).unwrap()
    );
}

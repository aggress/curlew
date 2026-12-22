#![allow(dead_code, unused_imports)] // re-exported production items are only partly used per test crate

// Re-exports the real source module so integration tests can use the
// production types instead of re-implementations.
#[path = "../../src/burn.rs"]
mod inner;
pub use inner::*;

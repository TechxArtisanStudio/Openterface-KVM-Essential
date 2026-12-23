//! Benchmark suites grouped by crate / subsystem.

pub mod audio;
pub mod input;
#[cfg(all(debug_assertions, feature = "mcp"))]
pub mod mcp;
pub mod protocol;
pub mod video;

use crate::harness::Case;

/// Build every registered benchmark case.
pub fn all() -> Vec<Case> {
    let mut cases = Vec::new();
    protocol::register(&mut cases);
    input::register(&mut cases);
    video::register(&mut cases);
    audio::register(&mut cases);
    #[cfg(all(debug_assertions, feature = "mcp"))]
    mcp::register(&mut cases);
    cases
}

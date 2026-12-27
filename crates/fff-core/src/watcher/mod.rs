mod background_watcher;
pub use background_watcher::*;

mod watch;
pub use watch::*;

// The harness reads rescan counters, which release builds compile out.
#[cfg(all(test, any(debug_assertions, feature = "rescan-stats")))]
mod rescan_tests;

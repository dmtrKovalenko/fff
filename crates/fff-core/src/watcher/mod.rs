mod background_watcher;
pub use background_watcher::*;

mod watch;
pub use watch::*;

// The harness reads rescan counters, which are compiled only with the feature.
#[cfg(all(test, feature = "rescan-stats"))]
mod rescan_tests;

use heed::EnvOpenOptions;
use std::sync::{Mutex, mpsc};

#[cfg(windows)]
#[link(name = "advapi32")]
unsafe extern "C" {}

#[test]
fn raised_max_readers_admits_more_than_126_live_readers() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = EnvOpenOptions::new();
    options.map_size(10 * 1024 * 1024).max_readers(1024);
    // SAFETY: only LMDB writes this private directory, which outlives all transactions.
    let env = unsafe { options.open(dir.path()) }.unwrap();
    with_live_threads(|| env.read_txn());
}

#[test]
fn notls_releases_slots_of_live_threads() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = EnvOpenOptions::new().read_txn_without_tls();
    options.map_size(10 * 1024 * 1024);
    // SAFETY: only LMDB writes this private directory, which outlives all transactions.
    let env = unsafe { options.open(dir.path()) }.unwrap();

    // Keep threads alive but allow only one transaction at a time to use the 126-slot table.
    let gate = Mutex::new(());
    with_live_threads(|| {
        let _guard = gate.lock().unwrap();
        env.read_txn().map(drop)
    });
}

fn with_live_threads<T>(read: impl Fn() -> heed::Result<T> + Sync) {
    const THREADS: usize = 200;
    let exit = Mutex::new(());
    let (ready, started) = mpsc::channel();
    std::thread::scope(|scope| {
        // Unwinding also releases the readers if a thread fails to start.
        let hold = exit.lock().unwrap();
        for _ in 0..THREADS {
            let (read, exit, ready) = (&read, &exit, ready.clone());
            scope.spawn(move || {
                let result = read();
                ready.send(()).unwrap();
                drop(ready);
                drop(exit.lock());
                drop(result.expect("all 200 reader threads should acquire a slot"));
            });
        }
        drop(ready);
        assert_eq!(started.iter().count(), THREADS);
        drop(hold);
    });
}

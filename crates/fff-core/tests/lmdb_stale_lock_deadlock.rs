#![cfg(unix)]

use fff_search::{frecency::FrecencyTracker, query_tracker::QueryTracker};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PROJECT: &str = "/test/project";
const CHILD_DB: &str = "FFF_TEST_LMDB_DIR";
const CHILD_ROLE: &str = "FFF_TEST_LMDB_ROLE";
const CHILD_ID: &str = "FFF_TEST_LMDB_ID";

#[test]
fn lmdb_reopen_finds_existing_databases() {
    let dir = tempfile::tempdir().unwrap();
    write_query(dir.path(), "hello");
    assert_eq!(last_query(dir.path()).as_deref(), Some("hello"));
}

#[test]
fn query_tracker_many_parallel_open_close_same_path_readers() {
    let dir = tempfile::tempdir().unwrap();
    write_query(dir.path(), "seed");
    run_workers(dir.path(), "read", 8);
    assert_eq!(last_query(dir.path()).as_deref(), Some("seed"));
}

#[test]
fn query_tracker_parallel_open_write_close_same_path() {
    let dir = tempfile::tempdir().unwrap();
    write_query(dir.path(), "seed");
    run_workers(dir.path(), "write", 4);
    assert!(last_query(dir.path()).is_some());
}

#[test]
fn query_tracker_sequential_reopen_loop_same_path() {
    let dir = tempfile::tempdir().unwrap();
    write_query(dir.path(), "seed");
    for i in 0..64 {
        write_query(dir.path(), &format!("iter_{i}"));
    }
    assert!(last_query(dir.path()).is_some());
}

#[test]
fn frecency_write_resumes_after_another_process_releases_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = heed::EnvOpenOptions::new();
    options.map_size(10 * 1024 * 1024);
    // SAFETY: both processes access data and lock files only through LMDB.
    let env = unsafe { options.open(dir.path()) }.unwrap();
    let transaction = env.write_txn().unwrap();

    let mut worker = Worker::spawn(dir.path(), "frecency", 0);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !dir.path().join("ready").exists() {
        assert!(
            worker.0.try_wait().unwrap().is_none(),
            "worker exited before opening"
        );
        assert!(Instant::now() < deadline, "worker did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        worker.0.try_wait().unwrap().is_none(),
        "a second writer bypassed the lock"
    );
    drop(transaction);
    worker.wait_until(deadline);
    assert!(dir.path().join("done-0").exists());
}

#[test]
#[ignore = "entry point for LMDB subprocesses"]
fn lmdb_worker() {
    let Some(dir) = std::env::var_os(CHILD_DB) else {
        return;
    };
    let db = Path::new(&dir);
    let role = std::env::var(CHILD_ROLE).unwrap();
    let id = std::env::var(CHILD_ID).unwrap();
    match role.as_str() {
        "frecency" => {
            std::fs::write(db.join("ready"), []).unwrap();
            // Opening an unnamed database can succeed without a write transaction.
            let tracker = FrecencyTracker::open(db).unwrap();
            let file = Path::new("/test/project/src/main.rs");
            tracker.track_access(file).unwrap();
            assert_eq!(tracker.access_count(file).unwrap(), 1);
        }
        "read" => {
            for _ in 0..4 {
                assert!(last_query(db).is_some());
            }
        }
        "write" => {
            for i in 0..3 {
                assert!(last_query(db).is_some());
                write_query(db, &format!("q{id}_{i}"));
            }
        }
        _ => panic!("unknown worker role"),
    }
    std::fs::write(db.join(format!("done-{id}")), []).unwrap();
}

struct Worker(Child);

impl Worker {
    fn spawn(db: &Path, role: &str, id: usize) -> Self {
        // Re-exec the test binary so no thread or allocator state survives from the parent.
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lmdb_worker", "--ignored", "--nocapture"])
            .env(CHILD_DB, db)
            .env(CHILD_ROLE, role)
            .env(CHILD_ID, id.to_string())
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }

    fn wait_until(&mut self, deadline: Instant) {
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "worker failed with {status}");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "worker {} timed out",
                self.0.id()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_workers(db: &Path, role: &str, count: usize) {
    let mut workers: Vec<_> = (0..count).map(|id| Worker::spawn(db, role, id)).collect();
    let deadline = Instant::now() + Duration::from_secs(30);
    for (id, worker) in workers.iter_mut().enumerate() {
        worker.wait_until(deadline);
        // A stale libtest filter can exit successfully without running the worker.
        assert!(db.join(format!("done-{id}")).exists());
    }
}

fn write_query(db: &Path, query: &str) {
    let file = Path::new(PROJECT).join(format!("src/{query}.rs"));
    QueryTracker::open(db)
        .unwrap()
        .track_query_completion(query, Path::new(PROJECT), &file)
        .unwrap();
}

fn last_query(db: &Path) -> Option<String> {
    QueryTracker::open(db)
        .unwrap()
        .get_historical_query(Path::new(PROJECT), 0)
        .unwrap()
}

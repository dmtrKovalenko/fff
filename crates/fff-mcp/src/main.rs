mod cursor;
mod file_search;
mod handshake;
mod healthcheck;
mod output;
mod parent;
mod scope;
mod server;
#[cfg(unix)]
mod shared;
mod update_check;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use clap::Parser;
use fff::file_picker::FilePicker;
use fff::frecency::FrecencyTracker;
use fff::{FFFMode, SharedFilePicker, SharedFrecency};
use git2::Repository;
use handshake::ProbeTolerantTransport;
use mimalloc::MiMalloc;
use rmcp::ServiceExt;
use rmcp::transport::async_rw::AsyncRwTransport;
use server::FffServer;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

// Runs at load time, before mimalloc maps its first arena.
#[used]
#[cfg_attr(
    any(target_os = "linux", target_os = "android"),
    unsafe(link_section = ".init_array")
)]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(windows, unsafe(link_section = ".CRT$XCU"))]
static TUNE_MIMALLOC: extern "C" fn() = fff::tune_mimalloc;

pub const MCP_INSTRUCTIONS: &str = include_str!("instructions.md");

/// FFF MCP Server - a high performance & accuracy file finder for AI code assistants.
#[derive(Parser)]
#[command(name = "fff-mcp", version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("FFF_GIT_HASH"), ")"))]
pub(crate) struct Args {
    /// Base directory to index. Defaults to the current working directory.
    #[arg(value_name = "PATH")]
    base_path: Option<String>,

    /// Path to the frecency database.
    #[arg(long = "frecency-db")]
    frecency_db_path: Option<String>,

    /// Path to the query history database.
    #[arg(long = "history-db")]
    #[allow(dead_code)]
    history_db_path: Option<String>,

    /// Path-shape hint for per-session log files.
    /// Each fff-mcp startup writes a fresh sibling file `<stem>+<UTC-timestamp>+<pid>.<ext>`
    /// Defaults to `$XDG_STATE_HOME/fff/fff_mcp.log` (`~/.local/state/fff/fff_mcp.log`),
    /// on Windows to `%LOCALAPPDATA%\fff\fff_mcp.log` (`~\AppData\Local\fff\fff_mcp.log`).
    #[arg(long = "log-file")]
    log_file: Option<PathBuf>,

    /// Log level (e.g. trace, debug, info, warn, error).
    #[arg(long = "log-level")]
    log_level: Option<String>,

    /// Disable automatic update checks on startup.
    #[arg(long = "no-update-check")]
    no_update_check: bool,

    /// Disable eager mmap warmup after the initial scan. Grep results will
    /// still work (files are mmap'd lazily on first access), but the first
    /// search may be slightly slower. Useful on very large repos where the
    /// warmup would consume too many kernel resources.
    #[arg(long = "no-warmup")]
    no_warmup: bool,

    /// Disable the content index built after the initial scan.
    /// This makes grep calls slower but consumes less RAM (recommended to not turn off)
    #[arg(long = "no-content-indexing")]
    no_content_indexing: bool,

    /// Explicitly enable content indexing even when `--no-warmup` is set.
    #[arg(long = "content-indexing")]
    content_indexing: bool,

    /// Disable the background file-system watcher. Files are scanned once
    /// at startup but not monitored for changes.
    #[arg(long = "no-watch")]
    no_watch: bool,

    /// Index with all cores (performance cores on macOS) instead of half of them.
    /// Faster startup on very large repos, but uses more CPU and searches made
    /// while indexing wait for it. Also settable via FFF_FULL_PARALLEL_INDEXING=1.
    #[arg(
        long = "full-parallel-indexing",
        env = "FFF_FULL_PARALLEL_INDEXING",
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    full_parallel_indexing: bool,

    /// Maximum number of files whose content is kept persistently in memory.
    /// Files beyond this limit are still searchable via temporary mmaps that
    /// are released after each grep. `0` disables persistent caching entirely.
    /// Unset: auto-sized from the scanned file count.
    /// Also settable via the FFF_MAX_CACHED_FILES environment variable.
    #[arg(long = "max-cached-files", env = "FFF_MAX_CACHED_FILES")]
    max_cached_files: Option<usize>,

    /// Follow symlinks during scan and watcher walks. Off by default —
    /// enabling on cyclic symlink layouts can wedge the watcher.
    #[arg(long = "follow-symlinks")]
    follow_symlinks: bool,

    /// Allow indexing the user's home directory. FFF refuses to init in `~`
    /// unless this is set. Also settable via FFF_ENABLE_HOME_SCAN=1.
    #[arg(
        long = "enable-home-scan",
        env = "FFF_ENABLE_HOME_SCAN",
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    enable_home_scan: bool,

    /// Allow indexing the filesystem root, off by default for the same reason.
    /// Also settable via FFF_ENABLE_ROOT_SCAN=1.
    #[arg(
        long = "enable-root-scan",
        env = "FFF_ENABLE_ROOT_SCAN",
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    enable_root_scan: bool,

    /// Run a health check and print diagnostic information, then exit.
    #[arg(long = "healthcheck")]
    pub(crate) healthcheck: bool,

    /// Timeout of inactivity after which fff mcp will be exited. Even if the parent process
    /// is alive we don't want to occupy resources on index and file watches if fff is unused
    #[arg(
        long = "idle-timeout-secs",
        env = "FFF_MCP_IDLE_TIMEOUT_SECS",
        default_value_t = 60 * 60
    )]
    idle_timeout_secs: u64,

    /// Share one server per repository and options between agent sessions.
    /// Each session talks to it through this process; Unix only.
    /// Also settable via FFF_MCP_SHARED=1.
    #[arg(
        long = "shared",
        env = "FFF_MCP_SHARED",
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    shared: bool,

    /// Use the base path as given, without looking for an enclosing Git repository.
    /// The shared supervisor passes it so a restarted child indexes the same root.
    #[arg(long = "exact-base-path", hide = true)]
    exact_base_path: bool,

    #[arg(long = "shared-supervise", hide = true)]
    shared_supervise: Option<PathBuf>,
}

/// Resolve default paths for the log file.
/// Database paths (frecency, history) must be explicitly provided via flags.
impl Args {
    // The effective options as explicit flags with absolute paths, so the shared
    // server and its key do not depend on each session's directory or environment.
    #[cfg(unix)]
    fn shared_child_args(&self, base_path: &Path) -> Vec<std::ffi::OsString> {
        let cwd = std::env::current_dir().unwrap_or_default();
        let mut out: Vec<std::ffi::OsString> = vec![base_path.into(), "--exact-base-path".into()];
        let paths = [
            (
                "--frecency-db",
                self.frecency_db_path.as_deref().map(Path::new),
            ),
            (
                "--history-db",
                self.history_db_path.as_deref().map(Path::new),
            ),
            ("--log-file", self.log_file.as_deref()),
        ];
        for (flag, path) in paths {
            if let Some(path) = path {
                out.extend([flag.into(), cwd.join(path).into()]);
            }
        }
        if let Some(level) = &self.log_level {
            out.extend(["--log-level".into(), level.into()]);
        }
        let switches = [
            ("--no-update-check", self.no_update_check),
            ("--no-warmup", self.no_warmup),
            ("--no-content-indexing", self.no_content_indexing),
            ("--content-indexing", self.content_indexing),
            ("--no-watch", self.no_watch),
            ("--follow-symlinks", self.follow_symlinks),
        ];
        out.extend(
            switches
                .into_iter()
                .filter(|(_, on)| *on)
                .map(|(flag, _)| flag.into()),
        );
        let values = [
            (
                "--full-parallel-indexing",
                self.full_parallel_indexing.to_string(),
            ),
            ("--enable-home-scan", self.enable_home_scan.to_string()),
            ("--enable-root-scan", self.enable_root_scan.to_string()),
            ("--idle-timeout-secs", self.idle_timeout_secs.to_string()),
        ];
        out.extend(
            values
                .into_iter()
                .map(|(flag, value)| format!("{flag}={value}").into()),
        );
        if let Some(files) = self.max_cached_files {
            out.push(format!("--max-cached-files={files}").into());
        }
        out
    }
}

fn resolve_defaults(args: &mut Args) {
    // Ensure parent directories exist for database paths when provided
    for path in [&args.frecency_db_path, &args.history_db_path]
        .into_iter()
        .flatten()
    {
        if let Some(parent) = Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    if args.log_file.is_none() {
        args.log_file = Some(default_log_file());
    }
}

// Own subdirectory: log rotation read_dir's the parent on every startup, and the
// per-session `<stem>+<ts>+<pid>.log` files otherwise pile up in its root.
#[cfg(not(windows))]
fn default_log_file() -> PathBuf {
    let base =
        absolute_env("XDG_STATE_HOME").unwrap_or_else(|| dirs_home().join(".local").join("state"));
    base.join("fff").join("fff_mcp.log")
}

#[cfg(windows)]
fn default_log_file() -> PathBuf {
    let base =
        absolute_env("LOCALAPPDATA").unwrap_or_else(|| dirs_home().join("AppData").join("Local"));
    base.join("fff").join("fff_mcp.log")
}

// XDG spec: a non-absolute value must be ignored as if unset.
fn absolute_env(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .map(PathBuf::from)
        .filter(|value| value.is_absolute())
}

// Relative homes would break the absolute-path contract of the default above,
// and TMPDIR can be relative too, so every fallback is filtered for absoluteness.
fn dirs_home() -> PathBuf {
    absolute_env("HOME")
        .or_else(|| absolute_env("USERPROFILE"))
        .or_else(|| {
            let tmp = std::env::temp_dir();
            tmp.is_absolute().then_some(tmp)
        })
        .unwrap_or_else(|| PathBuf::from(FALLBACK_ROOT))
}

#[cfg(not(windows))]
const FALLBACK_ROOT: &str = "/tmp";
#[cfg(windows)]
const FALLBACK_ROOT: &str = "C:\\Windows\\Temp";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = Args::parse();
    resolve_defaults(&mut args);

    if args.healthcheck {
        return healthcheck::run_healthcheck(&args);
    }

    // init_tracing takes &str (stable across fff-c/-python/-nvim), so reject a
    // non-UTF-8 --log-file rather than let to_string_lossy retarget the file.
    let log_file = args.log_file.as_deref().unwrap_or(Path::new(""));
    match log_file.to_str() {
        Some(log_file) => {
            if let Err(e) = fff::log::init_tracing(log_file, args.log_level.as_deref(), None) {
                eprintln!("Warning: Failed to init tracing: {}", e);
            }
        }
        None => eprintln!(
            "Warning: --log-file is not valid UTF-8, file logging disabled: {}",
            log_file.display()
        ),
    }

    let base_path = args.base_path.take().unwrap_or_else(|| {
        std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string()
    });

    // The shared supervisor already resolved the root; discovery would only repeat it.
    let base_path = if args.exact_base_path {
        base_path
    } else {
        match Repository::discover(&base_path) {
            Ok(repo) => {
                if let Some(workdir) = repo.workdir() {
                    let git_root = workdir.to_string_lossy().to_string();
                    tracing::info!("Discovered git root: {}", git_root);
                    git_root
                } else {
                    tracing::info!("Git repository is bare, using base path: {}", base_path);
                    base_path
                }
            }
            Err(_) => {
                tracing::info!(
                    "No git repository found, indexing from base path: {}",
                    base_path
                );
                base_path
            }
        }
    };

    #[cfg(unix)]
    if let Some(dir) = args.shared_supervise.take() {
        return shared::supervise(&dir);
    }
    #[cfg(unix)]
    if args.shared {
        let base_path =
            std::fs::canonicalize(&base_path).unwrap_or_else(|_| base_path.clone().into());
        // The child gets the resolved root, while the home guard compares paths as written.
        // Compared here in one representation, so shared mode never indexes a home the
        // local server would refuse; serving locally then applies its own check.
        let home = dirs::home_dir().and_then(|home| std::fs::canonicalize(home).ok());
        let refused_home = !args.enable_home_scan && home.as_deref() == Some(base_path.as_path());
        if !refused_home && shared::proxy_to_daemon(&base_path, args.shared_child_args(&base_path))
        {
            return Ok(());
        }
    }
    #[cfg(not(unix))]
    if args.shared || args.shared_supervise.is_some() {
        tracing::warn!("--shared is only supported on Unix, serving locally");
    }

    let shared_picker = SharedFilePicker::default();
    let shared_frecency = SharedFrecency::default();
    if let Some(frecency_db_path) = args.frecency_db_path {
        match FrecencyTracker::open(&frecency_db_path) {
            Ok(tracker) => {
                let _ = shared_frecency.init(tracker);
            }
            Err(e) => {
                eprintln!("Warning: Failed to init frecency db: {}", e);
            }
        }
    }

    // Content indexing follows warmup by default (backward compat), unless
    // the user explicitly opts in via --content-indexing or out via
    // --no-content-indexing.
    let enable_content_indexing = if args.content_indexing {
        true
    } else if args.no_content_indexing {
        false
    } else {
        !args.no_warmup
    };

    fff::set_full_parallel_indexing(args.full_parallel_indexing);

    // Initialize file picker (spawns background scan + watcher)
    FilePicker::new_with_shared_state(
        shared_picker.clone(),
        shared_frecency,
        fff::FilePickerOptions {
            base_path,
            enable_mmap_cache: !args.no_warmup,
            enable_content_indexing,
            watch: !args.no_watch,
            mode: FFFMode::Ai,
            cache_budget: args
                .max_cached_files
                .map(fff::ContentCacheBudget::with_max_files),
            follow_symlinks: args.follow_symlinks,
            enable_home_dir_scanning: args.enable_home_scan,
            enable_fs_root_scanning: args.enable_root_scan,
            git_recency: Default::default(),
        },
    )
    .map_err(|e| format!("Failed to init file picker: {}", e))?;

    if !args.no_update_check {
        update_check::spawn_update_check();
    }

    // Create and start the MCP server
    let server = FffServer::new(shared_picker.clone());
    let last_activity = server.last_activity();
    let idle_timeout_secs = args.idle_timeout_secs;

    // Wait for initial scan in background — don't block server startup
    let picker_clone_for_scan = shared_picker.clone();
    tokio::task::spawn_blocking(move || {
        let start = std::time::Instant::now();
        loop {
            let is_scanning = picker_clone_for_scan
                .read()
                .ok()
                .and_then(|g| g.as_ref().map(|p| p.is_scan_active()))
                .unwrap_or(true);

            if !is_scanning {
                tracing::info!("Initial scan completed in {:?}", start.elapsed());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });

    const STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
    let stdio = AsyncRwTransport::new_server(tokio::io::stdin(), tokio::io::stdout());
    let transport = ProbeTolerantTransport::new(stdio);
    let service = match tokio::time::timeout(STARTUP_TIMEOUT, server.serve(transport)).await {
        Ok(res) => res.map_err(|e| format!("Failed to start MCP server: {}", e))?,
        Err(_) => {
            return Err("MCP initialize handshake did not complete within 60s".into());
        }
    };

    let parent_watcher = parent::ParentWatcher::new();
    match &parent_watcher {
        Some(watcher) => tracing::info!(
            "Watching parent process (pid {}); will exit when it dies",
            watcher.parent_pid()
        ),
        None => tracing::warn!(
            "Parent process liveness detection unavailable; idle timeout will exit unconditionally"
        ),
    }

    if idle_timeout_secs > 0 || parent_watcher.is_some() {
        last_activity.store(
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            std::sync::atomic::Ordering::Relaxed,
        );

        let last_activity_for_watchdog = last_activity.clone();
        tokio::spawn(async move {
            let tick = watchdog_interval();
            loop {
                tokio::time::sleep(tick).await;

                if let Some(ref watcher) = parent_watcher {
                    if !watcher.parent_alive() {
                        tracing::info!(
                            "Parent process (pid {}) exited, shutting down",
                            watcher.parent_pid()
                        );
                        flush_logs_and_exit().await;
                    }
                    // Parent is alive: it owns our lifecycle, never exit on idle
                    // Clients like Codex do not restart MCP servers @see #703
                    continue;
                }

                if idle_timeout_secs == 0 {
                    continue;
                }

                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);

                let last = last_activity_for_watchdog.load(std::sync::atomic::Ordering::Relaxed);
                if now.saturating_sub(last) >= idle_timeout_secs {
                    tracing::info!(?idle_timeout_secs, "Exiting due to inactivity",);
                    flush_logs_and_exit().await;
                }
            }
        });
    }

    let picker_for_shutdown = shared_picker.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();
        if let Ok(mut guard) = picker_for_shutdown.write()
            && let Some(ref mut picker) = *guard
        {
            picker.stop_background_monitor();
        }
        std::process::exit(0);
    });

    service.waiting().await?;

    if let Ok(mut guard) = shared_picker.write()
        && let Some(ref mut picker) = *guard
    {
        picker.stop_background_monitor();
    }

    Ok(())
}

// Tracing appender is non blocking, to get full log give it some time before hard exit
async fn flush_logs_and_exit() -> ! {
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    std::process::exit(0);
}

fn watchdog_interval() -> Duration {
    if cfg!(debug_assertions)
        && let Some(milliseconds) = std::env::var("FFF_MCP_TEST_WATCHDOG_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse().ok())
    {
        return Duration::from_millis(milliseconds);
    }
    Duration::from_secs(60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn shared_child_args_are_absolute_and_explicit() {
        let mut args = Args::parse_from([
            "fff-mcp",
            "--log-file",
            "rel.log",
            "--max-cached-files",
            "3",
        ]);
        args.base_path = None;
        // Options the environment can also set get fixed values, so FFF_* variables in
        // the test environment cannot change what is expected.
        args.full_parallel_indexing = true;
        args.enable_home_scan = false;
        args.enable_root_scan = true;
        args.idle_timeout_secs = 7;
        let child = args.shared_child_args(Path::new("/repo"));
        let cwd = std::env::current_dir().unwrap();
        let text: Vec<_> = child
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(text[0], "/repo");
        let log = text.iter().position(|a| a == "--log-file").unwrap();
        assert_eq!(Path::new(&text[log + 1]), cwd.join("rel.log"));
        for flag in [
            "--max-cached-files=3",
            "--full-parallel-indexing=true",
            "--enable-home-scan=false",
            "--enable-root-scan=true",
            "--idle-timeout-secs=7",
        ] {
            assert!(
                text.contains(&flag.to_owned()),
                "{flag} missing from {text:?}"
            );
        }
    }

    #[test]
    fn default_log_file_lives_in_own_dir() {
        let path = default_log_file();
        assert!(path.is_absolute(), "{}", path.display());
        assert_eq!(path.file_name().unwrap(), "fff_mcp.log");
        assert_eq!(path.parent().unwrap().file_name().unwrap(), "fff");
    }
}

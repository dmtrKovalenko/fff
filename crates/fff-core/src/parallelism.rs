use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// Dedicated pool for scans, warmup and indexing.
pub static BACKGROUND_THREAD_POOL: LazyLock<rayon::ThreadPool> =
    LazyLock::new(|| thread_pool("bg", background_thread_count()));

/// Use non-efficiency cores on macOS and full parallelism elsewhere.
pub static SEARCH_THREAD_POOL: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    #[cfg(target_os = "macos")]
    let threads = non_efficiency_core_count();
    #[cfg(not(target_os = "macos"))]
    let threads = logical_threads();
    thread_pool("search", threads)
});

pub fn background_thread_count() -> usize {
    (logical_threads() / 2).max(2)
}

static FULL_PARALLEL_INDEXING: AtomicBool = AtomicBool::new(false);

/// Index on the search pool (all cores, performance cores on macOS) instead of half the
/// cores. Faster on large repos, but searches queue behind indexing. Applies to later scans.
pub fn set_full_parallel_indexing(enabled: bool) {
    FULL_PARALLEL_INDEXING.store(enabled, Ordering::Relaxed);
}

pub(crate) fn indexing_pool() -> &'static rayon::ThreadPool {
    if FULL_PARALLEL_INDEXING.load(Ordering::Relaxed) {
        &SEARCH_THREAD_POOL
    } else {
        &BACKGROUND_THREAD_POOL
    }
}

pub(crate) fn logical_threads() -> usize {
    std::thread::available_parallelism().map_or(4, usize::from)
}

fn thread_pool(name: &'static str, threads: usize) -> rayon::ThreadPool {
    let builder = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(move |i| format!("fff-{name}-{i}"));
    #[cfg(target_os = "macos")]
    let builder = builder.start_handler(|_| {
        // SAFETY: sets the calling thread's QoS with a valid relative priority.
        #[expect(unsafe_code)]
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0);
        }
    });
    builder.build().expect("failed to create fff thread pool")
}

#[cfg(target_os = "macos")]
fn non_efficiency_core_count() -> usize {
    let detected = sysctl_count(c"hw.nperflevels").and_then(|levels| {
        count_non_efficiency_cores((0..levels).map(|level| {
            let name = std::ffi::CString::new(format!("hw.perflevel{level}.name")).ok()?;
            let count = std::ffi::CString::new(format!("hw.perflevel{level}.physicalcpu")).ok()?;
            Some((sysctl_name(&name)?, sysctl_count(&count)?))
        }))
    });

    // Unknown topology falls back to all logical cores, never to a single thread.
    detected
        .or_else(|| sysctl_count(c"hw.perflevel0.physicalcpu").filter(|&count| count > 0))
        .unwrap_or_else(logical_threads)
}

#[cfg(any(target_os = "macos", test))]
fn count_non_efficiency_cores(
    levels: impl IntoIterator<Item = Option<(String, usize)>>,
) -> Option<usize> {
    let count = levels.into_iter().try_fold(0usize, |total, level| {
        let (name, count) = level?;
        if name.eq_ignore_ascii_case("Efficiency") {
            Some(total)
        } else if ["Super", "Performance", "Standard"]
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
        {
            total.checked_add(count)
        } else {
            None
        }
    })?;
    (count > 0).then_some(count)
}

#[cfg(target_os = "macos")]
fn sysctl_count(name: &std::ffi::CStr) -> Option<usize> {
    let mut bytes = [0; size_of::<libc::c_int>()];
    let count = libc::c_int::from_ne_bytes(read_sysctl(name, &mut bytes)?.try_into().ok()?);
    usize::try_from(count).ok()
}

#[cfg(target_os = "macos")]
fn sysctl_name(name: &std::ffi::CStr) -> Option<String> {
    let mut bytes = [0; 64];
    std::ffi::CStr::from_bytes_with_nul(read_sysctl(name, &mut bytes)?)
        .ok()?
        .to_str()
        .ok()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

#[cfg(target_os = "macos")]
fn read_sysctl<'a>(name: &std::ffi::CStr, bytes: &'a mut [u8]) -> Option<&'a [u8]> {
    let mut size = bytes.len();
    // SAFETY: NUL-terminated name, writable buffer and its exact capacity, no new value.
    #[expect(unsafe_code)]
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    bytes.get(..size)
}

#[cfg(test)]
mod tests {
    use super::count_non_efficiency_cores;

    #[test]
    fn includes_super_and_performance_cores() {
        assert_eq!(count(&[("Super", 6), ("Performance", 12)]), Some(18));
        assert_eq!(count(&[("Performance", 12), ("Super", 6)]), Some(18));
    }

    #[test]
    fn excludes_efficiency_cores_in_every_position() {
        assert_eq!(count(&[("Performance", 12), ("Efficiency", 4)]), Some(12));
        assert_eq!(count(&[("Efficiency", 4), ("Performance", 4)]), Some(4));
        assert_eq!(
            count(&[("Super", 6), ("Efficiency", 4), ("Performance", 12)]),
            Some(18)
        );
        assert_eq!(count(&[("Performance", 8), ("efficiency", 4)]), Some(8));
    }

    #[test]
    fn accepts_standard_cores() {
        assert_eq!(count(&[("Performance", 8)]), Some(8));
        assert_eq!(count(&[("Standard", 8)]), Some(8));
    }

    #[test]
    fn unknown_core_types_fall_back() {
        assert_eq!(count(&[("Faster", 6), ("Performance", 12)]), None);
        assert_eq!(count(&[("Super", 6), ("PowerSaving", 4)]), None);
    }

    #[test]
    fn incomplete_or_unusable_topology_falls_back() {
        assert_eq!(count(&[]), None);
        assert_eq!(count(&[("Efficiency", 4)]), None);
        assert_eq!(count(&[("Performance", 0)]), None);
        assert_eq!(
            count_non_efficiency_cores([Some(("Super".into(), 6)), None]),
            None
        );
        assert_eq!(count(&[("Super", usize::MAX), ("Performance", 1)]), None);
    }

    fn count(levels: &[(&str, usize)]) -> Option<usize> {
        count_non_efficiency_cores(
            levels
                .iter()
                .map(|&(name, count)| Some((name.to_owned(), count))),
        )
    }
}

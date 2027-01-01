use std::ffi::{c_char, c_void};
use std::ptr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicPtr;

use fff::{WatchEvent, WatchId, WatchOptions};

use crate::accessors::element_at;
use crate::ffi_types::FffResult;
use crate::storage::{Owned, Storage};
use crate::{FfiStr, InstanceRef};

/// Current version of [`FffWatchOptions`].
pub const FFF_WATCH_OPTIONS_VERSION: u32 = 1;

/// Options for `fff_watch`. Versioned: new fields are only appended.
#[repr(C)]
pub struct FffWatchOptions {
    /// Set to [`FFF_WATCH_OPTIONS_VERSION`] when allocating.
    pub version: u32,
    /// Per-subscription excludes (parcel-watcher style): entries with wildcards
    /// are base-relative globs, entries without are path prefixes. NULL when
    /// `ignore_count` is 0.
    pub ignore: *const *const c_char,
    pub ignore_count: u32,
    // ----- new version 2+ fields go here, ALWAYS appended -----
}

/// A single watch event. `kind`: 0 = created, 1 = modified, 2 = removed,
/// 3 = rescan (events were lost; re-stat what you care about),
/// 4 = renamed (`path` is the destination; read the source with
/// `fff_watch_events_get_from_path`).
///
/// Layout is frozen: this is an array element, so growing it would change the
/// stride every existing binding compiled against.
#[repr(C)]
pub struct FffWatchEvent {
    /// Absolute path (heap C string owned by the parent batch).
    pub path: *mut c_char,
    pub kind: u8,
}

/// A batch of watch events. Free with `fff_free_watch_events`.
/// Versioned by append only: existing field offsets never move.
#[repr(C)]
pub struct FffWatchEventBatch {
    pub events: *mut FffWatchEvent,
    pub count: u32,
    /// Parallel to `events`, `count` long: the pre-rename path for entries
    /// with `kind == 4`, null for every other entry. Null when the batch holds
    /// no renames at all.
    pub rename_sources: *mut *mut c_char,
}

/// Instance-wide callback invoked with `(watch_id, batch)` for every `fff_watch`
/// subscription. The callee owns and frees `batch` via `fff_free_watch_events`.
pub type FffWatchCallback =
    unsafe extern "C" fn(watch_id: u64, batch: *mut FffWatchEventBatch, user_data: *mut c_void);

fn batch_into_raw(events: &[WatchEvent]) -> *mut FffWatchEventBatch {
    Storage::build(|storage| FffWatchEventBatch {
        events: storage.array(events.iter().map(|ev| FffWatchEvent {
            path: storage.string(&ev.path.to_string_lossy()),
            kind: ev.kind as u8,
        })),
        count: events.len() as u32,
        rename_sources: if events.iter().any(|ev| ev.from.is_some()) {
            storage.array(events.iter().map(|ev| {
                ev.from
                    .as_ref()
                    .map_or(ptr::null_mut(), |p| storage.string(&p.to_string_lossy()))
            }))
        } else {
            ptr::null_mut()
        },
    })
}

unsafe fn watch_options_from_ffi(
    opts: Option<&FffWatchOptions>,
) -> Result<WatchOptions, *mut FffResult> {
    let Some(opts) = opts else {
        return Ok(WatchOptions::default());
    };
    if opts.version == 0 || opts.version > FFF_WATCH_OPTIONS_VERSION {
        return Err(FffResult::err(&format!(
            "Unsupported FffWatchOptions version {} (library understands up to {})",
            opts.version, FFF_WATCH_OPTIONS_VERSION
        )));
    }

    if opts.ignore_count == 0 {
        return Ok(WatchOptions::default());
    }
    if opts.ignore.is_null() {
        return Err(FffResult::err("ignore_count > 0 but ignore is NULL"));
    }
    if opts.ignore_count as usize > isize::MAX as usize / size_of::<*const c_char>() {
        return Err(FffResult::err("ignore_count is too large"));
    }
    // SAFETY: the caller supplies ignore_count consecutive string pointers.
    let entries = unsafe {
        std::slice::from_raw_parts(opts.ignore.cast::<FfiStr<'_>>(), opts.ignore_count as usize)
    };
    let mut ignore = Vec::new();
    for entry in entries {
        let Some(path) = entry.as_str() else {
            return Err(FffResult::err("ignore entry is NULL or invalid UTF-8"));
        };
        if !path.is_empty() {
            ignore.push(path.to_owned());
        }
    }
    Ok(WatchOptions { ignore })
}

// AtomicPtr carries the opaque pointer across threads. Publish the pair under one lock.
#[derive(Default)]
pub(crate) struct WatchCallbackSlot(Mutex<Option<(FffWatchCallback, AtomicPtr<c_void>)>>);

impl WatchCallbackSlot {
    fn get(&self) -> Option<(FffWatchCallback, *mut c_void)> {
        let mut slot = self.0.lock().ok()?;
        let (callback, user_data) = slot.as_mut()?;
        Some((*callback, *user_data.get_mut()))
    }

    fn set(&self, callback: FffWatchCallback, user_data: *mut c_void) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = Some((callback, AtomicPtr::new(user_data)));
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = None;
        }
    }
}

/// Register the instance-wide watch callback used by all `fff_watch`
/// subscriptions; call before the first `fff_watch`, calling again replaces it.
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `callback` and `user_data` must be safe to use on the dispatch thread
///   until `fff_destroy(fff_handle)` returns, including calls already in flight.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_set_watch_callback(
    fff_handle: InstanceRef<'_>,
    callback: FffWatchCallback,
    user_data: *mut c_void,
) -> *mut FffResult {
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };
    inst.watch_callback.set(callback, user_data);
    FffResult::ok_empty()
}

/// Subscribe to filesystem changes, delivered through the instance callback
/// registered by `fff_set_watch_callback`.
///
/// Returns the watch id, pass it to `fff_unwatch` to stop.
///
/// `pattern` if non `NULL` can be wildcard pattern, absolute, or relative path
/// that will be used to filter the events triggering exact subscription.
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `pattern` must be NULL or valid null-terminated UTF-8.
/// * `opts` must be NULL or a valid `FffWatchOptions` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_watch(
    fff_handle: InstanceRef<'_>,
    pattern: FfiStr<'_>,
    opts: Option<&FffWatchOptions>,
) -> *mut FffResult {
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };
    // NULL pattern = watch the entire indexed tree ("" in core).
    let pattern_str = if pattern.is_null() {
        ""
    } else {
        match pattern.as_str() {
            Some(s) => s,
            None => return FffResult::err("Pattern is not valid UTF-8"),
        }
    };
    let options = match unsafe { watch_options_from_ffi(opts) } {
        Ok(o) => o,
        Err(e) => return e,
    };
    if inst.watch_callback.get().is_none() {
        return FffResult::err("No watch callback registered. Call fff_set_watch_callback first.");
    }

    let slot = Arc::clone(&inst.watch_callback);
    let result = inst.picker.watch(pattern_str, options, move |id, events| {
        if let Some((cb, user_data)) = slot.get() {
            let batch = batch_into_raw(events);
            // SAFETY: registration covers in-flight calls and the callback owns this batch.
            unsafe { cb(id.0, batch, user_data) };
        }
    });

    match result {
        Ok(id) => FffResult::ok_int(id.0 as i64),
        Err(e) => FffResult::err(&format!("Failed to subscribe: {}", e)),
    }
}

/// [`fff_watch`] adapter with flattened options, for FFI libraries that cannot
/// marshal pointer arrays inside structs (e.g. Node's `ffi-rs`).
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `pattern` must be NULL (watch everything) or valid null-terminated UTF-8.
/// * `ignore` must be NULL or point to `ignore_count` valid C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_watch_args(
    fff_handle: InstanceRef<'_>,
    pattern: FfiStr<'_>,
    ignore: *const *const c_char,
    ignore_count: u32,
) -> *mut FffResult {
    let opts = FffWatchOptions {
        version: FFF_WATCH_OPTIONS_VERSION,
        ignore,
        ignore_count,
    };
    unsafe { fff_watch(fff_handle, pattern, Some(&opts)) }
}

/// Remove a watch subscription. `int_value` = 1 if the id existed, 0 otherwise.
///
/// ## Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_unwatch(fff_handle: InstanceRef<'_>, watch_id: u64) -> *mut FffResult {
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };
    FffResult::ok_int(inst.picker.unwatch(WatchId(watch_id)) as i64)
}

/// Number of events in a batch, 0 if `batch` is null.
///
/// ## Safety
/// `batch` must be a valid `FffWatchEventBatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_watch_events_count(batch: Option<&FffWatchEventBatch>) -> u32 {
    batch.map_or(0, |b| b.count)
}

/// Absolute path of event `index`, will be null when out of bounds
///
/// ## Safety
/// `batch` must be a valid `FffWatchEventBatch` pointer or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_watch_events_get_path(
    batch: Option<&FffWatchEventBatch>,
    index: u32,
) -> *const c_char {
    match unsafe { watch_event_at(batch, index) } {
        Some(ev) => ev.path,
        None => ptr::null(),
    }
}

/// Pre-rename path of event `index`, null unless its kind is 4 (renamed).
/// Owned by the batch; do not free separately.
///
/// ## Safety
/// `batch` must be a valid `FffWatchEventBatch` pointer or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_watch_events_get_from_path(
    batch: Option<&FffWatchEventBatch>,
    index: u32,
) -> *const c_char {
    let Some(batch) = batch else {
        return ptr::null();
    };
    let source = element_at(batch.rename_sources, batch.count, index);
    unsafe { source.as_ref() }.map_or(ptr::null(), |p| *p)
}

/// Kind of event `index` (0 = created, 1 = modified, 2 = removed, 3 = rescan,
/// 4 = renamed).
/// 3 (rescan aka "re-stat something" kind) returned when OS based buffer
/// has been overflown and some events might be loss. Paths will contain a list of
/// directories that needs to be rescanned to ensure consistency.
/// 4 reports a move: `path` is the destination and
/// `fff_watch_events_get_from_path` yields the source.
///
/// ## Safety
/// `batch` must be a valid `FffWatchEventBatch` pointer or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_watch_events_get_kind(
    batch: Option<&FffWatchEventBatch>,
    index: u32,
) -> u8 {
    match unsafe { watch_event_at(batch, index) } {
        Some(ev) => ev.kind,
        None => 3,
    }
}

unsafe fn watch_event_at(batch: Option<&FffWatchEventBatch>, index: u32) -> Option<&FffWatchEvent> {
    let batch = batch?;
    unsafe { element_at(batch.events, batch.count, index).as_ref() }
}

/// Free a watch event batch delivered to the instance callback.
///
/// ## Safety
/// `batch` must be a pointer produced by this library, or null (no-op).
#[unsafe(no_mangle)]
pub extern "C" fn fff_free_watch_events(batch: Option<Box<Owned<FffWatchEventBatch>>>) {
    drop(batch);
}

// THESE TESTS MUST NEVER BE UPDATED, ONLY EXTENDED WITH NEW FIELDS —
// bindings hardcode these offsets (ABI stability).
#[cfg(test)]
mod layout_tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn watch_ffi_layouts_are_stable_64bit() {
        assert_eq!(size_of::<FffWatchOptions>(), 24);
        assert_eq!(offset_of!(FffWatchOptions, version), 0);
        assert_eq!(offset_of!(FffWatchOptions, ignore), 8);
        assert_eq!(offset_of!(FffWatchOptions, ignore_count), 16);

        assert_eq!(size_of::<FffWatchEvent>(), 16);
        assert_eq!(offset_of!(FffWatchEvent, path), 0);
        assert_eq!(offset_of!(FffWatchEvent, kind), 8);

        assert_eq!(offset_of!(FffWatchEventBatch, events), 0);
        assert_eq!(offset_of!(FffWatchEventBatch, count), 8);
        // Appended in the renamed-event release. The batch is a single
        // library-allocated struct reached only through a pointer, so growing
        // its tail leaves every previously published offset valid.
        assert_eq!(size_of::<FffWatchEventBatch>(), 24);
        assert_eq!(offset_of!(FffWatchEventBatch, rename_sources), 16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fff::WatchEventKind;
    use std::ffi::CStr;

    #[test]
    fn destroy_clears_the_replaced_watch_callback() {
        extern "C" fn callback(_: u64, _: *mut FffWatchEventBatch, _: *mut c_void) {}

        let instance = Box::<crate::FffInstance>::default();
        let slot = Arc::clone(&instance.watch_callback);
        let mut data = 42;
        let ptr = std::ptr::from_mut(&mut data).cast();
        assert!(slot.get().is_none());
        slot.set(callback, ptr);
        assert_eq!(slot.get().unwrap().1, ptr);
        slot.set(callback, std::ptr::null_mut());
        assert!(slot.get().unwrap().1.is_null());
        std::thread::spawn(move || crate::fff_destroy(crate::OwnedInstance(Some(instance))))
            .join()
            .unwrap();
        assert!(slot.get().is_none());
    }

    #[test]
    fn watch_options_check_null_before_using_the_count() {
        let mut opts = FffWatchOptions {
            version: FFF_WATCH_OPTIONS_VERSION,
            ignore: ptr::null(),
            ignore_count: u32::MAX,
        };
        unsafe {
            let error = watch_options_from_ffi(Some(&opts)).unwrap_err();
            crate::fff_free_result(Some(Box::from_raw(error.cast())));
            opts.ignore_count = 0;
            assert!(
                watch_options_from_ffi(Some(&opts))
                    .unwrap()
                    .ignore
                    .is_empty()
            );

            let strings = [c"src/*.rs".as_ptr(), c"".as_ptr(), c"target".as_ptr()];
            opts.ignore = strings.as_ptr();
            opts.ignore_count = strings.len() as u32;
            assert_eq!(
                watch_options_from_ffi(Some(&opts)).unwrap().ignore,
                ["src/*.rs", "target"]
            );
        }
    }

    #[test]
    fn batch_owns_paths_and_sparse_rename_sources() {
        let raw = batch_into_raw(&[
            WatchEvent {
                path: "a".into(),
                kind: WatchEventKind::Created,
                from: None,
            },
            WatchEvent {
                path: "b".into(),
                kind: WatchEventKind::Renamed,
                from: Some("old".into()),
            },
        ]);
        unsafe {
            let batch = raw.as_ref();
            assert_eq!(fff_watch_events_count(batch), 2);
            assert!(fff_watch_events_get_from_path(batch, 0).is_null());
            assert_eq!(CStr::from_ptr(fff_watch_events_get_path(batch, 1)), c"b");
            assert_eq!(
                CStr::from_ptr(fff_watch_events_get_from_path(batch, 1)),
                c"old"
            );
            assert_eq!(fff_watch_events_get_kind(batch, 1), 4);
            assert!(fff_watch_events_get_path(batch, 2).is_null());
            fff_free_watch_events(Some(Box::from_raw(raw.cast())));
            fff_free_watch_events(Some(Box::from_raw(batch_into_raw(&[]).cast())));
            fff_free_watch_events(None);
        }
    }
}

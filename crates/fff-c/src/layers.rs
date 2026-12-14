use std::ffi::{c_char, c_void};

use fff::LayerSnapshot;
use fff::file_picker::FilePicker;

use crate::ffi_types::FffResult;
use crate::{cstr_to_str, instance_ref, optional_cstr};

/// Return the number of live files in the layer (0 for the base scan).
/// # Safety
/// Provide a live instance.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_layer_file_count(
    fff_handle: *mut c_void,
    layer: u8,
) -> *mut FffResult {
    unsafe {
        with_picker(fff_handle, |picker| {
            let count = picker
                .files_in_layer(layer)
                .iter()
                .filter(|f| !f.is_deleted())
                .count();
            FffResult::ok_int(count as i64)
        })
    }
}

/// Return overlay metadata as a JSON array in `handle`. Free it with `fff_free_string`.
/// # Safety
/// Provide a live instance.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_layer_list(fff_handle: *mut c_void) -> *mut FffResult {
    unsafe {
        with_picker(fff_handle, |picker| {
            let layers: Vec<serde_json::Value> = picker
                .layers()
                .iter()
                .map(|l| {
                    serde_json::json!({
                        "id": l.id,
                        "label": l.label,
                        "file_count": l.file_count,
                        "live_file_count": l.live_file_count,
                        "dir_count": l.dir_count,
                        "arena_bytes": l.arena_bytes,
                    })
                })
                .collect();
            FffResult::ok_string(&serde_json::Value::Array(layers).to_string())
        })
    }
}

/// Save a layer (0 for the base scan) and return the number of bytes written.
/// # Safety
/// Provide a live instance and a NUL-terminated UTF-8 path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_layer_save(
    fff_handle: *mut c_void,
    layer: u8,
    path: *const c_char,
) -> *mut FffResult {
    let Some(path) = (unsafe { cstr_to_str(path) }) else {
        return FffResult::err("Path is null or invalid UTF-8");
    };

    // Export under the read lock, write to disk with no lock held.
    let snapshot = unsafe {
        with_picker_value(fff_handle, |picker| {
            picker
                .export_layer(layer)
                .ok_or_else(|| FffResult::err("No such layer"))
        })
    };
    match snapshot.and_then(|s| {
        s.save(path)
            .map_err(|e| FffResult::err(&format!("Failed to save layer: {}", e)))
    }) {
        Ok(written) => FffResult::ok_int(written as i64),
        Err(e) => e,
    }
}

/// Open a saved directory index for immediate search without walking or watching the root.
/// # Safety
/// Supply two NUL-terminated UTF-8 paths. Only map intact snapshots saved by this build
/// on this platform. Replace the file atomically while readers hold it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_open_mapped_index(
    base_path: *const c_char,
    index_path: *const c_char,
) -> *mut FffResult {
    let Some(root) = (unsafe { optional_cstr(base_path) }) else {
        return FffResult::err("Invalid base path");
    };
    let Some(path) = (unsafe { optional_cstr(index_path) }) else {
        return FffResult::err("Invalid index path");
    };
    let instance = crate::FffInstance::default();
    let result = unsafe { LayerSnapshot::map(path) }.and_then(|snapshot| {
        FilePicker::new_from_snapshot(
            instance.picker.clone(),
            &instance.frecency,
            fff::FilePickerOptions {
                base_path: root.to_owned(),
                ..Default::default()
            },
            snapshot,
        )
    });
    match result {
        Ok(()) => FffResult::ok_handle(Box::into_raw(Box::new(instance)).cast()),
        Err(e) => FffResult::err(&e.to_string()),
    }
}

/// Attach an immutable memory-mapped layer and return its id.
/// # Safety
/// Provide a live handle and NUL-terminated UTF-8 path. Only map intact snapshots saved by
/// this build on this platform. Replace the file atomically while readers hold it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_layer_map(
    fff_handle: *mut c_void,
    path: *const c_char,
) -> *mut FffResult {
    let Some(path) = (unsafe { cstr_to_str(path) }) else {
        return FffResult::err("Path is null or invalid UTF-8");
    };
    unsafe { import_layer(fff_handle, LayerSnapshot::map(path)) }
}

/// Load a sealed overlay and return its layer ID. Fails when every layer ID is in use.
/// # Safety
/// Provide a live instance and a NUL-terminated UTF-8 path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_layer_load(
    fff_handle: *mut c_void,
    path: *const c_char,
) -> *mut FffResult {
    let Some(path) = (unsafe { cstr_to_str(path) }) else {
        return FffResult::err("Path is null or invalid UTF-8");
    };
    unsafe { import_layer(fff_handle, LayerSnapshot::load(path)) }
}

/// Start a base scan from a snapshot and return its file count.
/// Use `fff_wait_for_scan` before searching.
/// Use `fff_wait_for_indexing_complete` before changing layers.
/// # Safety
/// Provide a live instance and a NUL-terminated UTF-8 path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_base_load(
    fff_handle: *mut c_void,
    path: *const c_char,
) -> *mut FffResult {
    let inst = match unsafe { instance_ref(fff_handle) } {
        Ok(i) => i,
        Err(e) => return e,
    };
    let Some(path) = (unsafe { cstr_to_str(path) }) else {
        return FffResult::err("Path is null or invalid UTF-8");
    };
    let snapshot = match LayerSnapshot::load(path) {
        Ok(s) => s,
        Err(e) => return FffResult::err(&format!("Failed to load layer: {}", e)),
    };
    let file_count = snapshot.file_count();

    match inst.picker.import_base(snapshot, &inst.frecency) {
        Ok(()) => FffResult::ok_int(file_count as i64),
        Err(e) => FffResult::err(&format!("Failed to import base: {}", e)),
    }
}

unsafe fn import_layer(
    fff_handle: *mut c_void,
    snapshot: Result<LayerSnapshot, fff::Error>,
) -> *mut FffResult {
    let snapshot = match snapshot {
        Ok(s) => s,
        Err(e) => return FffResult::err(&format!("Failed to load layer: {}", e)),
    };

    unsafe {
        with_picker_mut(fff_handle, |picker| match picker.import_layer(snapshot) {
            Ok(id) => FffResult::ok_int(id as i64),
            Err(e) => FffResult::err(&format!("Failed to import layer: {}", e)),
        })
    }
}

unsafe fn with_picker(
    fff_handle: *mut c_void,
    f: impl FnOnce(&FilePicker) -> *mut FffResult,
) -> *mut FffResult {
    match unsafe { with_picker_value(fff_handle, |picker| Ok(f(picker))) } {
        Ok(r) | Err(r) => r,
    }
}

unsafe fn with_picker_value<T>(
    fff_handle: *mut c_void,
    f: impl FnOnce(&FilePicker) -> Result<T, *mut FffResult>,
) -> Result<T, *mut FffResult> {
    let inst = unsafe { instance_ref(fff_handle) }?;
    let guard = inst
        .picker
        .read()
        .map_err(|e| FffResult::err(&format!("Failed to acquire file picker lock: {}", e)))?;
    match guard.as_ref() {
        Some(picker) => f(picker),
        None => Err(FffResult::err("File picker not initialized")),
    }
}

unsafe fn with_picker_mut(
    fff_handle: *mut c_void,
    f: impl FnOnce(&mut FilePicker) -> *mut FffResult,
) -> *mut FffResult {
    let inst = match unsafe { instance_ref(fff_handle) } {
        Ok(i) => i,
        Err(e) => return e,
    };
    let mut guard = match inst.picker.write() {
        Ok(g) => g,
        Err(e) => return FffResult::err(&format!("Failed to acquire file picker lock: {}", e)),
    };
    match guard.as_mut() {
        Some(picker) => f(picker),
        None => FffResult::err("File picker not initialized"),
    }
}

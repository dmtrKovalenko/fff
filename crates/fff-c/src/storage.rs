#![forbid(unsafe_code)]

use bumpalo::Bump;
use std::ffi::c_char;
use std::ptr;

#[doc = "cbindgen:no-export"]
#[derive(Default)]
pub(super) struct Storage(Bump);

// Expose only the first field to C. The second owns every string and array in the result.
/// cbindgen:no-export
#[repr(C)]
pub struct Owned<T> {
    result: T,
    storage: Storage,
}

impl Storage {
    pub(super) fn build<T>(make: impl FnOnce(&Self) -> T) -> *mut T {
        let storage = Self::default();
        let result = make(&storage);
        Box::into_raw(Box::new(Owned { result, storage })).cast()
    }

    pub(super) fn string(&self, text: &str) -> *mut c_char {
        // Preserve the ABI's empty-string fallback for embedded NULs.
        let bytes = if text.as_bytes().contains(&0) {
            &[][..]
        } else {
            text.as_bytes()
        };
        let output = self.0.alloc_slice_fill_copy(bytes.len() + 1, 0u8);
        output[..bytes.len()].copy_from_slice(bytes);
        output.as_mut_ptr().cast()
    }

    pub(super) fn array<T>(&self, items: impl ExactSizeIterator<Item = T>) -> *mut T {
        const { assert!(!std::mem::needs_drop::<T>()) };
        if items.len() == 0 {
            return ptr::null_mut();
        }
        self.0.alloc_slice_fill_iter(items).as_mut_ptr()
    }

    pub(super) fn strings(&self, strings: &[String]) -> *mut *mut c_char {
        self.array(strings.iter().map(|s| self.string(s)))
    }
}

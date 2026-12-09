//! Resolve optional NDK entry points at runtime.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr::NonNull;

const RTLD_NOW: c_int = 2;
#[cfg(target_arch = "x86_64")]
const RTLD_NODELETE: c_int = 0x1000;

pub(super) enum LibraryLifetime {
    Scoped,
    #[cfg(target_arch = "x86_64")]
    Process,
}

#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

struct Library(NonNull<c_void>);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this guard owns a reference from dlopen.
        unsafe { dlclose(self.0.as_ptr()) };
    }
}

pub(super) fn with_symbol<T>(
    library: &CStr,
    name: &CStr,
    lifetime: LibraryLifetime,
    use_symbol: impl FnOnce(NonNull<c_void>) -> T,
) -> Option<T> {
    let flags = match lifetime {
        LibraryLifetime::Scoped => RTLD_NOW,
        #[cfg(target_arch = "x86_64")]
        LibraryLifetime::Process => RTLD_NOW | RTLD_NODELETE,
    };
    // SAFETY: the library name is NUL-terminated and the loader flags are valid.
    let library = Library(NonNull::new(unsafe { dlopen(library.as_ptr(), flags) })?);
    // SAFETY: the name is NUL-terminated and the library guard remains live
    // until the callback returns.
    let symbol = NonNull::new(unsafe { dlsym(library.0.as_ptr(), name.as_ptr()) })?;
    Some(use_symbol(symbol))
}

//! Overlap initial graphics mapper setup with codec creation on x86-64 emulators.

use core::ffi::{CStr, c_char, c_int, c_void};
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

use super::{
    ndk,
    ndk_symbols::{LibraryLifetime, with_symbol},
};

unsafe extern "C" {
    fn __system_property_get(name: *const c_char, value: *mut c_char) -> c_int;
}

fn property_is(name: &CStr, expected: &[u8]) -> bool {
    const PROP_VALUE_MAX: usize = 92;
    let mut value = [0u8; PROP_VALUE_MAX];
    // SAFETY: the NDK accepts a NUL-terminated name and a PROP_VALUE_MAX-byte output.
    let len = unsafe { __system_property_get(name.as_ptr(), value.as_mut_ptr().cast()) };
    usize::try_from(len).ok().and_then(|len| value.get(..len)) == Some(expected)
}

pub(super) fn is_emulator() -> bool {
    static RANCHU: OnceLock<bool> = OnceLock::new();
    *RANCHU.get_or_init(|| {
        property_is(c"ro.kernel.qemu", b"1") && property_is(c"ro.hardware", b"ranchu")
    })
}

pub(super) fn during_mapper_setup<T>(
    width: u32,
    height: u32,
    create_codec: impl FnOnce() -> T,
) -> T {
    static STARTED: AtomicBool = AtomicBool::new(false);

    if STARTED.load(Ordering::Relaxed) || !is_emulator() || STARTED.swap(true, Ordering::Relaxed) {
        return create_codec();
    }

    // The first YUV buffer otherwise initializes the process-local graphics
    // mapper while the decoder waits. The support query initializes it
    // while the codec is being created, without retaining an extra buffer.
    std::thread::scope(|scope| {
        if std::thread::Builder::new()
            .spawn_scoped(scope, move || prepare_mapper(width, height))
            .is_err()
        {
            STARTED.store(false, Ordering::Relaxed);
        }
        create_codec()
    })
}

fn prepare_mapper(width: u32, height: u32) {
    const YUV_420_888: u32 = ndk::AIMAGE_FORMATS::AIMAGE_FORMAT_YUV_420_888.0;
    const CPU_READ_OFTEN: u64 = 3; // AHARDWAREBUFFER_USAGE_CPU_READ_OFTEN
    let desc = ndk::AHardwareBuffer_Desc {
        width,
        height,
        layers: 1,
        format: YUV_420_888,
        usage: CPU_READ_OFTEN,
        stride: 0,
        rfu0: 0,
        rfu1: 0,
    };
    // AHardwareBuffer_isSupported starts at API 29. The mapper registers
    // thread-exit callbacks, so keep its library mapped after the query.
    let _ = with_symbol(
        c"libandroid.so",
        c"AHardwareBuffer_isSupported",
        LibraryLifetime::Process,
        |symbol| {
            type IsSupported = unsafe extern "C" fn(*const ndk::AHardwareBuffer_Desc) -> c_int;
            // SAFETY: the symbol has the signature declared in the NDK and
            // the valid descriptor lives for the duration of the call.
            unsafe {
                let query = core::mem::transmute::<*mut c_void, IsSupported>(symbol.as_ptr());
                query(&desc);
            }
        },
    );
}

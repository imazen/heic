//! Bounded MediaCodec input and output notifications.

use super::{BackendError, FormatHandle, NonNull, ndk, read_int};
use core::{
    ffi::{c_char, c_int, c_void},
    ptr,
};
use std::{
    io::Write,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::Duration,
};

pub(super) type Register = unsafe extern "C" fn(
    *mut ndk::AMediaCodec,
    ndk::AMediaCodecOnAsyncNotifyCallback,
    *mut c_void,
) -> ndk::media_status_t;

#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

pub(super) fn registration() -> Option<Register> {
    static REGISTER: OnceLock<Option<Register>> = OnceLock::new();
    *REGISTER.get_or_init(|| {
        const RTLD_NOW: c_int = 2;
        // SAFETY: these are static C strings and a valid Android loader flag.
        // The crate's other MediaCodec calls link libmediandk, keeping it loaded
        // after this temporary handle is closed.
        let symbol = unsafe {
            let library = NonNull::new(dlopen(c"libmediandk.so".as_ptr(), RTLD_NOW))?;
            let symbol = dlsym(
                library.as_ptr(),
                c"AMediaCodec_setAsyncNotifyCallback".as_ptr(),
            );
            dlclose(library.as_ptr());
            NonNull::new(symbol)?
        };
        // SAFETY: the named symbol has the signature declared in NdkMediaCodec.h.
        Some(unsafe { core::mem::transmute::<*mut c_void, Register>(symbol.as_ptr()) })
    })
}

pub(super) enum Output {
    Buffer(i32, ndk::AMediaCodecBufferInfo),
    Format {
        color_format: Option<i32>,
        stride: Option<i32>,
        slice_height: Option<i32>,
    },
}

struct Callbacks {
    input: SyncSender<i32>,
    output: SyncSender<Output>,
    failed: AtomicBool,
}

pub(super) struct AsyncIo {
    callbacks: Box<Callbacks>,
    input: Receiver<i32>,
    output: Receiver<Output>,
    trace: bool,
}

impl AsyncIo {
    pub(super) fn new() -> Self {
        // Each buffer is announced at most once before the client returns it.
        // An unexpected overflow aborts the stream instead of blocking the looper.
        let (send_input, input) = sync_channel(64);
        let (send_output, output) = sync_channel(64);
        Self {
            callbacks: Box::new(Callbacks {
                input: send_input,
                output: send_output,
                failed: AtomicBool::new(false),
            }),
            input,
            output,
            trace: std::env::var_os("HEIC_MEDIACODEC_CALLBACK_TRACE").is_some(),
        }
    }

    /// The caller keeps this state alive until it deletes the codec.
    pub(super) unsafe fn register(
        &self,
        codec: NonNull<ndk::AMediaCodec>,
        register: Register,
    ) -> bool {
        // SAFETY: the codec is live and the boxed state remains at a stable
        // address until deletion, when the NDK stops invoking callbacks.
        let status = unsafe {
            register(
                codec.as_ptr(),
                ndk::AMediaCodecOnAsyncNotifyCallback {
                    onAsyncInputAvailable: Some(on_input),
                    onAsyncOutputAvailable: Some(on_output),
                    onAsyncFormatChanged: Some(on_format),
                    onAsyncError: Some(on_error),
                },
                ptr::from_ref(self.callbacks.as_ref()).cast_mut().cast(),
            )
        };
        if self.trace {
            let _ = writeln!(
                std::io::stderr(),
                "MediaCodec callback registration: {status:?}"
            );
        }
        status == ndk::media_status_t::AMEDIA_OK
    }

    pub(super) fn input(&self, timeout_us: i64) -> Result<Option<i32>, BackendError> {
        let index = if timeout_us == 0 {
            self.input.try_recv().ok()
        } else {
            self.input
                .recv_timeout(Duration::from_micros(timeout_us as u64))
                .ok()
        };
        self.checked(index)
    }

    pub(super) fn output(&self, timeout_us: i64) -> Result<Option<Output>, BackendError> {
        let output = self.checked(
            self.output
                .recv_timeout(Duration::from_micros(timeout_us as u64))
                .ok(),
        )?;
        if self.trace {
            match &output {
                Some(Output::Buffer(index, info)) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "MediaCodec available output {index}, timestamp {}",
                        info.presentationTimeUs
                    );
                }
                Some(Output::Format { .. }) => {
                    let _ = writeln!(std::io::stderr(), "MediaCodec output format changed");
                }
                None => {}
            }
        }
        Ok(output)
    }

    fn checked<T>(&self, value: Option<T>) -> Result<Option<T>, BackendError> {
        if self.callbacks.failed.load(Ordering::Acquire) {
            return Err(BackendError::Decode(
                "MediaCodec asynchronous callback failed".into(),
            ));
        }
        Ok(value)
    }
}

unsafe extern "C" fn on_input(_: *mut ndk::AMediaCodec, userdata: *mut c_void, index: i32) {
    // SAFETY: the client retains this callback state until codec deletion.
    let callbacks = unsafe { &*userdata.cast::<Callbacks>() };
    if index < 0 || callbacks.input.try_send(index).is_err() {
        callbacks.failed.store(true, Ordering::Release);
    }
}

unsafe extern "C" fn on_output(
    _: *mut ndk::AMediaCodec,
    userdata: *mut c_void,
    index: i32,
    info: *mut ndk::AMediaCodecBufferInfo,
) {
    // SAFETY: both records are valid for the duration of the NDK callback.
    let callbacks = unsafe { &*userdata.cast::<Callbacks>() };
    // SAFETY: the NDK supplies the buffer information until the callback returns.
    let info = unsafe { info.as_ref() };
    if index >= 0
        && let Some(info) = info
        && callbacks
            .output
            .try_send(Output::Buffer(index, *info))
            .is_ok()
    {
        return;
    }
    callbacks.failed.store(true, Ordering::Release);
}

unsafe extern "C" fn on_format(
    _: *mut ndk::AMediaCodec,
    userdata: *mut c_void,
    format: *mut ndk::AMediaFormat,
) {
    // SAFETY: the client retains this callback state until codec deletion.
    let callbacks = unsafe { &*userdata.cast::<Callbacks>() };
    if let Some(format) = NonNull::new(format) {
        // The NDK hands the allocated format to the callback. Copy the
        // properties here and free the handle before leaving the looper.
        let format = FormatHandle(format);
        let event = Output::Format {
            color_format: read_int(format.as_ptr(), b"color-format\0"),
            stride: read_int(format.as_ptr(), b"stride\0"),
            slice_height: read_int(format.as_ptr(), b"slice-height\0"),
        };
        if callbacks.output.try_send(event).is_ok() {
            return;
        }
    }
    callbacks.failed.store(true, Ordering::Release);
}

unsafe extern "C" fn on_error(
    _: *mut ndk::AMediaCodec,
    userdata: *mut c_void,
    _error: ndk::media_status_t,
    _action: i32,
    _detail: *const c_char,
) {
    // SAFETY: the client retains this callback state until codec deletion.
    let callbacks = unsafe { &*userdata.cast::<Callbacks>() };
    callbacks.failed.store(true, Ordering::Release);
}

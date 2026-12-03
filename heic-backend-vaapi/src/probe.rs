//! Select and own an initialized VA display for both probing and decoding.

use std::ffi::{c_char, c_int, c_void};
use std::fs::File;
use std::os::fd::AsRawFd;

use libloading::Library;

use crate::ffi::*;

type XCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;

pub(crate) struct Display {
    pub(crate) handle: VaDisplay,
    pub(crate) sym: LibvaSymbols,
    // libva borrows the native display until vaTerminate.
    _connection: Connection,
}

enum Connection {
    Drm {
        _render_node: File,
        _libva_drm: Library,
    },
    X11 {
        _display: X11Display,
        _libva_x11: Library,
    },
}

struct X11Display {
    handle: *mut c_void,
    close: XCloseDisplay,
    _libx11: Library,
}

impl Drop for X11Display {
    fn drop(&mut self) {
        // SAFETY: handle and close come from the same live X11 library.
        unsafe { (self.close)(self.handle) };
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: the handle and native connection are still live.
        unsafe { (self.sym.va_terminate)(self.handle) };
    }
}

impl Display {
    pub(crate) fn open(formats: &[(i32, u32)]) -> Option<Self> {
        let sym = LibvaSymbols::load().ok()?;
        let (handle, connection) = open_drm(&sym, formats).or_else(|| open_x11(&sym, formats))?;
        Some(Self {
            handle,
            sym,
            _connection: connection,
        })
    }
}

fn open_drm(sym: &LibvaSymbols, formats: &[(i32, u32)]) -> Option<(VaDisplay, Connection)> {
    let libva_drm = open_lib("libva-drm.so.2").ok()?;
    // SAFETY: this is the documented vaGetDisplayDRM signature.
    let get_display: libloading::Symbol<unsafe extern "C" fn(c_int) -> VaDisplay> =
        unsafe { libva_drm.get(b"vaGetDisplayDRM\0") }.ok()?;

    for node in 128..=191 {
        let path = format!("/dev/dri/renderD{node}");
        let Ok(render_node) = File::options().read(true).write(true).open(path) else {
            continue;
        };
        // SAFETY: the render node will stay open until after vaTerminate.
        let handle = unsafe { get_display(render_node.as_raw_fd()) };
        if initialize(sym, handle, formats) {
            return Some((
                handle,
                Connection::Drm {
                    _render_node: render_node,
                    _libva_drm: libva_drm,
                },
            ));
        }
    }
    None
}

fn open_x11(sym: &LibvaSymbols, formats: &[(i32, u32)]) -> Option<(VaDisplay, Connection)> {
    std::env::var_os("DISPLAY")?;
    let libx11 = open_lib("libX11.so.6").ok()?;
    let libva_x11 = open_lib("libva-x11.so.2").ok()?;
    // SAFETY: these symbols have the documented X11 and libva signatures.
    let open: libloading::Symbol<unsafe extern "C" fn(*const c_char) -> *mut c_void> =
        unsafe { libx11.get(b"XOpenDisplay\0") }.ok()?;
    // SAFETY: XCloseDisplay pairs with XOpenDisplay.
    let close: XCloseDisplay = *unsafe { libx11.get(b"XCloseDisplay\0") }.ok()?;
    // SAFETY: vaGetDisplay accepts an X11 Display pointer.
    let get_display: libloading::Symbol<unsafe extern "C" fn(*mut c_void) -> VaDisplay> =
        unsafe { libva_x11.get(b"vaGetDisplay\0") }.ok()?;
    // SAFETY: a null name asks Xlib to use DISPLAY.
    let handle = unsafe { open(core::ptr::null()) };
    if handle.is_null() {
        return None;
    }
    let display = X11Display {
        handle,
        close,
        _libx11: libx11,
    };
    // SAFETY: display owns a live X11 connection.
    let handle = unsafe { get_display(display.handle) };
    initialize(sym, handle, formats).then_some((
        handle,
        Connection::X11 {
            _display: display,
            _libva_x11: libva_x11,
        },
    ))
}

fn initialize(sym: &LibvaSymbols, display: VaDisplay, formats: &[(i32, u32)]) -> bool {
    if display.is_null() {
        return false;
    }
    let mut major = 0;
    let mut minor = 0;
    // SAFETY: display is non-null and both version out-pointers are valid.
    let status = unsafe { (sym.va_initialize)(display, &mut major, &mut minor) };
    if status == VA_STATUS_SUCCESS
        && formats.iter().any(|&(profile, format)| {
            let mut attr = VaConfigAttrib::rt_format(0);
            // SAFETY: display is initialized and attr is a writable one-element array.
            let status = unsafe {
                (sym.va_get_config_attributes)(display, profile, VA_ENTRYPOINT_VLD, &mut attr, 1)
            };
            status == VA_STATUS_SUCCESS && attr.value & format != 0
        })
    {
        return true;
    }
    // SAFETY: release the display allocated by vaGetDisplay or vaGetDisplayDRM.
    unsafe { (sym.va_terminate)(display) };
    false
}

fn open_lib(name: &str) -> Result<Library, libloading::Error> {
    // SAFETY: names supplied here are stable system library SONAMEs.
    unsafe { Library::new(name) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn open_lib_missing_returns_error() {
        assert!(super::open_lib("libva-does-not-exist.so.999").is_err());
    }
}

//! macOS hook layer: `DYLD_INSERT_LIBRARIES` + dyld `__interpose`.
//!
//! macOS has no EGL/GLX. kitty (GLFW) and Alacritty (glutin) both present
//! frames through `-[NSOpenGLContext flushBuffer]`, which ends up in
//! `CGLFlushDrawable`. We interpose `CGLFlushDrawable` and additionally
//! swizzle `-[NSOpenGLContext flushBuffer]` as a fallback. A thread-local
//! guard makes sure the effect runs only once per presented frame.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

#[link(name = "OpenGL", kind = "framework")]
extern "C" {
    /// The real symbol. Inside the interposing image this is not interposed,
    /// so calling it reaches the original implementation.
    pub fn CGLFlushDrawable(ctx: *mut c_void) -> i32;
}

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const libc::c_char) -> *mut c_void;
    fn sel_registerName(name: *const libc::c_char) -> *mut c_void;
    fn class_getInstanceMethod(cls: *mut c_void, sel: *mut c_void) -> *mut c_void;
    fn method_getImplementation(m: *mut c_void) -> *mut c_void;
    fn method_setImplementation(m: *mut c_void, imp: *mut c_void) -> *mut c_void;
}

extern "C" {
    fn _dyld_register_func_for_add_image(
        f: extern "C" fn(header: *const c_void, slide: isize),
    );
}

type FlushBufferImp = unsafe extern "C" fn(*mut c_void, *mut c_void);

static REAL_FLUSH_BUFFER: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
static SWIZZLED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IN_FLUSH: Cell<bool> = const { Cell::new(false) };
}

/// Resolve a symbol from already loaded images (OpenGL.framework etc.).
pub(crate) unsafe fn real_dlsym(
    handle: *mut c_void,
    symbol: *const libc::c_char,
) -> *mut c_void {
    libc::dlsym(handle, symbol)
}

pub(crate) unsafe fn get_real_gl_proc(name: *const libc::c_char) -> *mut c_void {
    libc::dlsym(libc::RTLD_DEFAULT, name)
}

fn run_pass() {
    if let Some(f) = crate::__PASS_FN.get() {
        f();
    }
}

/// Body of the `CGLFlushDrawable` interposer.
pub unsafe fn cgl_flush_direct(ctx: *mut c_void) -> i32 {
    if IN_FLUSH.with(|g| g.replace(true)) {
        // Nested call (e.g. from our swizzled flushBuffer): pass already done.
        return CGLFlushDrawable(ctx);
    }
    run_pass();
    let r = CGLFlushDrawable(ctx);
    IN_FLUSH.with(|g| g.set(false));
    r
}

unsafe extern "C" fn crtty_flush_buffer(this: *mut c_void, sel: *mut c_void) {
    let real = REAL_FLUSH_BUFFER.get().copied().unwrap_or(0);
    let nested = IN_FLUSH.with(|g| g.replace(true));
    if !nested {
        run_pass();
    }
    if real != 0 {
        let f: FlushBufferImp = std::mem::transmute(real);
        f(this, sel);
    }
    if !nested {
        IN_FLUSH.with(|g| g.set(false));
    }
}

unsafe fn try_swizzle() {
    if SWIZZLED.load(Ordering::Acquire) {
        return;
    }
    let cls = objc_getClass(c"NSOpenGLContext".as_ptr());
    if cls.is_null() {
        return;
    }
    let sel = sel_registerName(c"flushBuffer".as_ptr());
    let m = class_getInstanceMethod(cls, sel);
    if m.is_null() {
        return;
    }
    if SWIZZLED.swap(true, Ordering::AcqRel) {
        return;
    }
    let orig = method_getImplementation(m);
    let _ = REAL_FLUSH_BUFFER.set(orig as usize);
    method_setImplementation(m, crtty_flush_buffer as *mut c_void);
    eprintln!("[CRTty] swizzled -[NSOpenGLContext flushBuffer]");
}

extern "C" fn on_image_added(_header: *const c_void, _slide: isize) {
    unsafe { try_swizzle() };
}

/// Called from the dylib's module initializer (see `crtty::main!`).
pub unsafe fn install() {
    _dyld_register_func_for_add_image(on_image_added);
}

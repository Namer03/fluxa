//! GL compatibility and tracing for mpv sharing wgpu's GLES context on Tizen.
//!
//! Tizen TVs ship old GLES drivers. mpv (and libplacebo under it) asks for GL
//! functions by their core names, and some drivers only export the EXT/OES/KHR
//! variant. `proc_address` tries those suffixes when the core name is missing
//! and logs every name it resolves that way, and every name it cannot resolve,
//! once, to fluxa.log. `log_info` writes the driver's version and extensions
//! once. `reset_after_mpv` puts the GL state mpv changes back to the defaults
//! wgpu's GLES backend assumes (the same reset the Nuvio Tizen app does after
//! every mpv render), and `check_errors` logs GL errors per stage, so a broken
//! frame names the side that caused it.

use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use glow::HasContext;

type EglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type EglGet = unsafe extern "C" fn() -> *mut c_void;
type EglGetSurface = unsafe extern "C" fn(i32) -> *mut c_void;
type EglGetError = unsafe extern "C" fn() -> i32;
type EglQueryContext = unsafe extern "C" fn(*mut c_void, *mut c_void, i32, *mut i32) -> u32;
type EglQueryString = unsafe extern "C" fn(*mut c_void, i32) -> *const c_char;

struct Gl {
    egl: EglGetProcAddress,
    current_context: EglGet,
    current_display: EglGet,
    current_surface: EglGetSurface,
    get_error: EglGetError,
    query_context: EglQueryContext,
    gles: libloading::Library,
    /// EGL_KHR_client_get_all_proc_addresses: eglGetProcAddress returns every
    /// function, core ones included, and its address is the one that works
    /// in the context wgpu made (wgpu loads its own GL functions that way).
    /// On the Tizen 9 S95C the GLESv2 library's own export of glGetString
    /// crashes on its first call in that context.
    egl_all: bool,
}

static GL: OnceLock<Gl> = OnceLock::new();
static SEEN: Mutex<Option<HashSet<Vec<u8>>>> = Mutex::new(None);
static REQUESTED: AtomicU32 = AtomicU32::new(0);

const SUFFIXES: &[&str] = &["OES", "EXT", "KHR"];
/// Vendor suffixes: a name ending in one is an extension function.
const VENDORS: &[&str] = &[
    "OES", "EXT", "KHR", "ARB", "ANGLE", "NV", "APPLE", "IMG", "ARM", "QCOM", "INTEL", "AMD",
    "MESA", "OVR",
];

fn symbol<T: Copy>(library: &libloading::Library, name: &[u8]) -> Result<T, String> {
    unsafe { library.get::<T>(name) }
        .map(|symbol| *symbol)
        .map_err(|e| format!("{}: {e}", String::from_utf8_lossy(name)))
}

pub fn load() -> Result<(), String> {
    if GL.get().is_some() {
        return Ok(());
    }
    let egl = unsafe { libloading::Library::new("libEGL.so.1") }.map_err(|e| e.to_string())?;
    let mut gles = None;
    let mut errors = Vec::new();
    for name in ["libGLESv2.so.2", "libGLESv2.so"] {
        match unsafe { libloading::Library::new(name) } {
            Ok(library) => {
                eprintln!("fluxa-gl: GLES library {name}");
                gles = Some(library);
                break;
            }
            Err(error) => errors.push(format!("{name}: {error}")),
        }
    }
    let gles = gles.ok_or_else(|| format!("no GLES library ({})", errors.join("; ")))?;
    let query_string: EglQueryString = symbol(&egl, b"eglQueryString")?;
    const EGL_EXTENSIONS: i32 = 0x3055;
    let client = unsafe { query_string(std::ptr::null_mut(), EGL_EXTENSIONS) };
    let client = if client.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(client) }
            .to_string_lossy()
            .into_owned()
    };
    let egl_all = client
        .split_ascii_whitespace()
        .any(|ext| ext == "EGL_KHR_client_get_all_proc_addresses");
    let loaded = Gl {
        egl: symbol(&egl, b"eglGetProcAddress")?,
        current_context: symbol(&egl, b"eglGetCurrentContext")?,
        current_display: symbol(&egl, b"eglGetCurrentDisplay")?,
        current_surface: symbol(&egl, b"eglGetCurrentSurface")?,
        get_error: symbol(&egl, b"eglGetError")?,
        query_context: symbol(&egl, b"eglQueryContext")?,
        gles,
        egl_all,
    };
    eprintln!(
        "fluxa-gl: GL names through {}",
        if egl_all {
            "eglGetProcAddress (EGL_KHR_client_get_all_proc_addresses), library export as fallback"
        } else {
            "the GLES library's exports, eglGetProcAddress only for extensions"
        }
    );
    {
        let lib = unsafe { loaded.gles.get::<*mut c_void>(b"glGetString") }
            .map_or(std::ptr::null_mut(), |symbol| *symbol);
        let egl_address = unsafe { (loaded.egl)(c"glGetString".as_ptr()) };
        eprintln!("fluxa-gl: glGetString egl {egl_address:?} lib {lib:?}");
    }
    std::mem::forget(egl);
    let _ = GL.set(loaded);
    Ok(())
}

fn is_extension(name: &[u8]) -> bool {
    VENDORS
        .iter()
        .any(|vendor| name.ends_with(vendor.as_bytes()))
}

/// With EGL_KHR_client_get_all_proc_addresses (Tizen 9): eglGetProcAddress
/// first, as wgpu does, and the library export only when it returns NULL.
///
/// Without it (older drivers): a core name only from the GLES library's own
/// exports, and an extension name from there or from eglGetProcAddress.
/// There eglGetProcAddress may return a non-NULL stub for a core function the
/// driver does not implement, and mpv calls whatever it gets (KhooLy saw mpv
/// die inside ra_init_gl). A missing core function stays NULL, which mpv
/// checks for.
fn lookup(gl: &Gl, name: &[u8]) -> (*mut c_void, &'static str) {
    if gl.egl_all {
        if let Ok(c_name) = CString::new(name) {
            let address = unsafe { (gl.egl)(c_name.as_ptr()) };
            if !address.is_null() {
                return (address, "egl");
            }
        }
        let exported = unsafe { gl.gles.get::<*mut c_void>(name) }
            .map_or(std::ptr::null_mut(), |symbol| *symbol);
        return (exported, "lib");
    }
    let exported =
        unsafe { gl.gles.get::<*mut c_void>(name) }.map_or(std::ptr::null_mut(), |symbol| *symbol);
    if !exported.is_null() {
        return (exported, "lib");
    }
    if !is_extension(name) {
        return (std::ptr::null_mut(), "");
    }
    let Ok(c_name) = CString::new(name) else {
        return (std::ptr::null_mut(), "");
    };
    (unsafe { (gl.egl)(c_name.as_ptr()) }, "egl")
}

/// The EGL context current on this thread (mpv runs in wgpu's): display,
/// context, draw/read surface, client version, EGL error. Logged at each
/// mpv GL stage's start, so a missing or wrong context shows next to the
/// failing call.
pub fn log_context(stage: &str) {
    let Some(gl) = GL.get() else {
        return;
    };
    const EGL_DRAW: i32 = 0x3059;
    const EGL_READ: i32 = 0x305A;
    const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;
    unsafe {
        let display = (gl.current_display)();
        let context = (gl.current_context)();
        let draw = (gl.current_surface)(EGL_DRAW);
        let read = (gl.current_surface)(EGL_READ);
        let mut version = 0;
        if !context.is_null() {
            (gl.query_context)(display, context, EGL_CONTEXT_CLIENT_VERSION, &mut version);
        }
        let error = (gl.get_error)();
        eprintln!(
            "fluxa-gl: [{stage}] thread {:?} egl display {display:?} context {context:?} \
             draw {draw:?} read {read:?} client version {version} egl error 0x{error:04x}",
            std::thread::current().name().unwrap_or("?"),
        );
    }
}

fn note_once(name: &[u8], line: impl FnOnce() -> String) {
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.get_or_insert_with(HashSet::new).insert(name.to_vec()) {
        eprintln!("{}", line());
    }
}

/// mpv's get_proc_address: core name, then the extension suffixes.
pub unsafe extern "C" fn proc_address(_: *mut c_void, name: *const c_char) -> *mut c_void {
    let Some(gl) = GL.get() else {
        return std::ptr::null_mut();
    };
    REQUESTED.fetch_add(1, Ordering::Relaxed);
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    let (address, source) = lookup(gl, name);
    if !address.is_null() {
        // Every name once, in the order mpv asks: the last line before a
        // crash in mpv's GL setup is the function it was loading.
        note_once(name, || {
            format!(
                "fluxa-gl: {} {source} {address:?}",
                String::from_utf8_lossy(name)
            )
        });
        return address;
    }
    for suffix in SUFFIXES {
        if name.ends_with(suffix.as_bytes()) {
            continue;
        }
        let mut alt = name.to_vec();
        alt.extend_from_slice(suffix.as_bytes());
        let (address, source) = lookup(gl, &alt);
        if !address.is_null() {
            note_once(name, || {
                format!(
                    "fluxa-gl: {} -> {} {source} (compat)",
                    String::from_utf8_lossy(name),
                    String::from_utf8_lossy(&alt)
                )
            });
            return address;
        }
    }
    note_once(name, || {
        format!("fluxa-gl: {} missing", String::from_utf8_lossy(name))
    });
    std::ptr::null_mut()
}

/// Driver version, renderer and extensions, once per process.
pub fn log_info(gl: &glow::Context) {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| unsafe {
        eprintln!(
            "fluxa-gl: {} | {} | {} | GLSL {}",
            gl.get_parameter_string(glow::VENDOR),
            gl.get_parameter_string(glow::RENDERER),
            gl.get_parameter_string(glow::VERSION),
            gl.get_parameter_string(glow::SHADING_LANGUAGE_VERSION),
        );
        let mut extensions: Vec<_> = gl.supported_extensions().iter().cloned().collect();
        extensions.sort();
        eprintln!(
            "fluxa-gl: {} extensions: {}",
            extensions.len(),
            extensions.join(" ")
        );
    });
}

fn error_name(code: u32) -> &'static str {
    match code {
        glow::INVALID_ENUM => "INVALID_ENUM",
        glow::INVALID_VALUE => "INVALID_VALUE",
        glow::INVALID_OPERATION => "INVALID_OPERATION",
        glow::INVALID_FRAMEBUFFER_OPERATION => "INVALID_FRAMEBUFFER_OPERATION",
        glow::OUT_OF_MEMORY => "OUT_OF_MEMORY",
        _ => "?",
    }
}

/// Drains the GL error queue and logs it with the stage it was found after.
/// Logs the first 40 errors of the process, then one line every 600.
pub fn check_errors(gl: &glow::Context, stage: &str) -> bool {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let mut any = false;
    for _ in 0..16 {
        let code = unsafe { gl.get_error() };
        if code == glow::NO_ERROR {
            break;
        }
        any = true;
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        if n < 40 || n % 600 == 0 {
            eprintln!(
                "fluxa-gl: error {} (0x{code:04x}) after {stage} [#{n}, {} names asked by mpv]",
                error_name(code),
                REQUESTED.load(Ordering::Relaxed)
            );
        }
    }
    any
}

/// The GL state mpv's renderer leaves behind, back to GL defaults, before
/// wgpu records its next pass (it does not re-set what it assumes).
pub fn reset_after_mpv(gl: &glow::Context) {
    unsafe {
        gl.use_program(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
        gl.bind_buffer(glow::UNIFORM_BUFFER, None);
        gl.bind_renderbuffer(glow::RENDERBUFFER, None);
        for unit in (0..8).rev() {
            gl.active_texture(glow::TEXTURE0 + unit);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_sampler(unit, None);
        }
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);
        gl.pixel_store_i32(glow::UNPACK_IMAGE_HEIGHT, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_IMAGES, 0);
        gl.pixel_store_i32(glow::PACK_ROW_LENGTH, 0);
        gl.pixel_store_i32(glow::PACK_SKIP_ROWS, 0);
        gl.pixel_store_i32(glow::PACK_SKIP_PIXELS, 0);
        gl.color_mask(true, true, true, true);
        gl.depth_mask(true);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::STENCIL_TEST);
        gl.disable(glow::CULL_FACE);
        gl.disable(glow::POLYGON_OFFSET_FILL);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::BLEND);
        gl.enable(glow::DITHER);
        gl.front_face(glow::CCW);
        gl.blend_equation(glow::FUNC_ADD);
        gl.blend_func(glow::ONE, glow::ZERO);
    }
}

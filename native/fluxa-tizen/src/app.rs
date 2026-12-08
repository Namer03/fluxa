use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null, null_mut};

use fluxa_host::{FluxaHost, Key, KeyInput, NativeSurface};
use fluxa_renderer::platform::GraphicsBackend;
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};

use crate::ffi::{self, App, Ecore, KeyEvent, Lifecycle, Wl2};
use crate::video::TizenVideo;

const BACKENDS: &[GraphicsBackend] = &[GraphicsBackend::Gles];

struct Tv {
    app: App,
    host: FluxaHost,
}

thread_local! {
    static TV: RefCell<Option<Tv>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&Tv) -> R) -> Option<R> {
    TV.with(|tv| tv.borrow().as_ref().map(f))
}

fn target(display: usize, surface: usize) -> Result<wgpu::SurfaceTargetUnsafe, String> {
    let display = NonNull::new(display as *mut c_void).ok_or("no wl_display")?;
    let surface = NonNull::new(surface as *mut c_void).ok_or("no wl_surface")?;
    Ok(wgpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: Some(RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
            display,
        ))),
        raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(surface)),
    })
}

/// Startup steps, so a launch that stops somewhere shows where in the log.
fn step(message: &str) {
    log_line(&format!("[start] {message}"));
}

fn start(app: App) -> Result<Tv, String> {
    let data = unsafe { ffi::owned((app.app_get_data_path)()) }
        .map(PathBuf::from)
        .ok_or("no data directory")?;
    step(&format!("data {}", data.display()));
    if let Some(guess) = BOOT_DATA.get().filter(|guess| **guess != data) {
        // Not where the launcher guessed: the last session there becomes the
        // previous one, this session's lines so far move over, and the log
        // continues there.
        let log = data.join("fluxa.log");
        let _ = std::fs::create_dir_all(&data);
        if log.exists() {
            let _ = std::fs::rename(&log, data.join("fluxa-previous.log"));
        }
        let _ = std::fs::copy(guess.join("fluxa.log"), &log);
        boot_log(&data);
        step(&format!("log moved from {}", guess.display()));
    } else if BOOT_DATA.get().is_none() {
        boot_log(&data);
    }
    apply_mpv_env(
        option_env!("FLUXA_TIZEN_ENV").unwrap_or(""),
        Some(&data.join("mpv").join("tizen-env")),
    );

    let wl = Wl2::load()?;
    let ecore = Ecore::load()?;
    step("ecore_wl2 and ecore loaded");
    match crate::mainthread::install() {
        Some(runner) => step(&format!("main-thread runner for mpv at 0x{runner}")),
        None => step("no main-thread runner (mpv binds the video plane on its own thread)"),
    }
    unsafe { std::env::set_var("WGPU_GL_DIRECT_PRESENT", "1") };
    let (mut width, mut height) = (0, 0);
    let (window, display, surface) = unsafe {
        step(&format!("ecore_wl2_init -> {}", (wl.ecore_wl2_init)()));
        let connection = (wl.ecore_wl2_display_connect)(null());
        if connection.is_null() {
            return Err("no Wayland display".into());
        }
        (wl.ecore_wl2_sync)();
        (wl.ecore_wl2_display_screen_size_get)(connection, &mut width, &mut height);
        step(&format!("display connected, screen {width}x{height}"));
        let window = (wl.ecore_wl2_window_new)(connection, null_mut(), 0, 0, width, height);
        if window.is_null() {
            return Err("no window".into());
        }
        let video_has = ffi::window_video_has();
        // Retail Tizen 9 (plyn docs/tizen.md, Nuvio's own window on the
        // S95C): a translucent window shows the TV's home screen through
        // every transparent pixel, the whole screen until the first frame.
        // Opaque + video_has: the compositor punches the video plane through
        // alpha-0 pixels and hides what is below. Translucent only when
        // video_has is missing (Tizen < 6) or FLUXA_WINDOW=translucent.
        let translucent = video_has.is_none()
            || std::env::var("FLUXA_WINDOW").is_ok_and(|mode| mode == "translucent");
        (wl.ecore_wl2_window_alpha_set)(window, u8::from(translucent));
        (wl.ecore_wl2_window_show)(window);
        let surface = (wl.ecore_wl2_window_surface_get)(window);
        let mode = match (translucent, video_has) {
            (false, Some(video_has)) => {
                video_has(window, 1);
                "opaque + video_has"
            }
            (true, Some(_)) => "translucent (FLUXA_WINDOW)",
            (_, None) => "translucent (no ecore_wl2_window_video_has)",
        };
        step(&format!("window shown, {mode}, surface {surface:?}"));
        (
            window as usize,
            (wl.ecore_wl2_display_get)(connection) as usize,
            surface as usize,
        )
    };

    unsafe { libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr()) };
    prepare_mpv_config(&data.join("mpv"));
    let host = FluxaHost::new(1.0, Some(data.join("artwork-cache")));
    host.set_form_factor("tv");
    host.set_platform("tizen");
    host.set_video_backend(Box::new(TizenVideo::new(
        window,
        [width as u32, height as u32],
        data.join("mpv").join("tizen-env"),
    )));
    step("host created");
    host.start_session(data)?;
    step("session started");
    let native = unsafe { NativeSurface::new(BACKENDS, move || target(display, surface)) };
    host.surface_created(native, width as u32, height as u32);
    step("surface created (wgpu GLES)");

    let key_down = ffi::key_down_event()?;
    unsafe {
        (ecore.ecore_event_handler_add)(key_down, on_key, null());
        (ecore.ecore_timer_add)(0.004, on_tick, null());
    }
    step("keys and frame timer on");
    Ok(Tv { app, host })
}

static BOOT_DATA: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// The log from the first instruction: stdout and stderr (Fluxa, mpv through
/// `log_line`, C libraries) append to `<data>/fluxa.log`, which the launcher
/// (Program.cs) started and rotated; the log server serves it.
fn boot_log(data: &Path) {
    let _ = std::fs::create_dir_all(data);
    let log = data.join("fluxa.log");
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
    {
        unsafe {
            libc::dup2(file.as_raw_fd(), 1);
            libc::dup2(file.as_raw_fd(), 2);
        }
    }
    if BOOT_DATA.set(data.to_path_buf()).is_ok() {
        fluxa_host::set_logger(log_line);
        std::panic::set_hook(Box::new(|info| {
            log_line(&format!(
                "[panic] {info}\n{}",
                std::backtrace::Backtrace::force_capture()
            ));
        }));
    }
    crate::lanlog::start(data);
}

/// Fluxa's host and mpv messages, with the seconds since the app started.
fn log_line(message: &str) {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let since = START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f64();
    eprintln!("[{since:9.3}] {message}");
}

/// mpv's Tizen switches are environment variables, read per video. The
/// Settings > Tizen page sets them when a video opens (video.rs); before that,
/// FLUXA_TIZEN_ENV from the build ("K=V;K=V"). `<data>/mpv/tizen-env` (one K=V
/// per line, # comments) is applied after the settings at each open, to try a
/// switch without a rebuild.
pub(crate) fn apply_mpv_env(built: &str, file: Option<&Path>) {
    let local = file
        .and_then(|file| std::fs::read_to_string(file).ok())
        .unwrap_or_default();
    let pairs = built
        .split(';')
        .chain(local.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('='));
    for (key, value) in pairs {
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() || key.contains('\0') || value.contains('\0') {
            continue;
        }
        unsafe { std::env::set_var(key, value) };
        eprintln!("fluxa: env {key}={value}");
    }
}

fn prepare_mpv_config(directory: &Path) {
    let target = directory.join("subfont.ttf");
    if std::fs::create_dir_all(directory).is_ok() && !target.exists() {
        if let Err(error) = std::fs::copy("/usr/share/fonts/SamsungOneUI-400.ttf", &target) {
            eprintln!("fluxa: no subtitle font: {error}");
        }
    }
    fluxa_mpv::set_user_config_dir(directory.to_path_buf());
}

unsafe extern "C" fn on_key(_: *mut c_void, _: c_int, event: *mut c_void) -> u8 {
    let name = unsafe { CStr::from_ptr((*event.cast::<KeyEvent>()).keyname) };
    let key = match name.to_bytes() {
        b"Up" => Key::Up,
        b"Down" => Key::Down,
        b"Left" => Key::Left,
        b"Right" => Key::Right,
        b"Return" => Key::Enter,
        b"XF86Back" => Key::Back,
        _ => return 1,
    };
    with(|tv| tv.host.key_down(KeyInput::Key(key)));
    1
}

fn run_network_commands(tv: &Tv) {
    for command in crate::lanlog::take_commands() {
        match command {
            crate::lanlog::Command::Action(json) => {
                if let Err(error) = tv.host.push_action_json(&json) {
                    log_line(&format!("network command rejected: {error}"));
                }
            }
            crate::lanlog::Command::Key(name) => {
                let key = match name.as_str() {
                    "up" => Key::Up,
                    "down" => Key::Down,
                    "left" => Key::Left,
                    "right" => Key::Right,
                    "enter" => Key::Enter,
                    _ => Key::Back,
                };
                tv.host.key_down(KeyInput::Key(key));
            }
            crate::lanlog::Command::Exit => {
                log_line("network command: exit");
                unsafe { (tv.app.ui_app_exit)() };
            }
        }
    }
}

unsafe extern "C" fn on_tick(_: *mut c_void) -> u8 {
    with(|tv| {
        crate::mainthread::drain();
        run_network_commands(tv);
        tv.host.render_due();
        if tv.host.take_exit_request() {
            unsafe { (tv.app.ui_app_exit)() };
        }
    });
    1
}

unsafe extern "C" fn on_create(data: *mut c_void) -> bool {
    let app = unsafe { *data.cast::<App>() };
    step("app create");
    match start(app) {
        Ok(tv) => {
            TV.with(|slot| *slot.borrow_mut() = Some(tv));
            step("running");
            true
        }
        Err(error) => {
            // Stay open so the log server keeps serving why (Home closes it).
            step(&format!(
                "FAILED: {error} (staying open for the log server)"
            ));
            true
        }
    }
}

unsafe extern "C" fn on_pause(_: *mut c_void) {
    step("app pause");
    with(|tv| tv.host.media_command("pause", 0.0));
}

unsafe extern "C" fn on_resume(_: *mut c_void) {
    step("app resume");
}

unsafe extern "C" fn on_terminate(_: *mut c_void) {
    step("app terminate");
    if let Some(tv) = TV.with(|slot| slot.borrow_mut().take()) {
        tv.host.surface_destroyed();
    }
}

unsafe extern "C" fn on_control(_: *mut c_void, _: *mut c_void) {}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fluxa_run(count: c_int, args: *mut *mut c_char) -> c_int {
    let directory = library_directory();
    // <app>/bin/lib/libfluxa.so -> <app>/data, the same guess as the launcher;
    // start() moves the log if app_get_data_path says otherwise.
    if let Some(data) = directory
        .as_deref()
        .and_then(|lib| Some(lib.parent()?.parent()?.join("data")))
    {
        boot_log(&data);
    }
    step(&format!("fluxa_run, library dir {directory:?}"));
    let mut app = match App::load() {
        Ok(app) => app,
        Err(error) => {
            step(&format!("FAILED: libcapi-appfw-application: {error}"));
            return 1;
        }
    };
    if let Some(directory) = directory {
        fluxa_mpv::set_library_dir(directory);
    }
    let lifecycle = Lifecycle {
        create: on_create,
        pause: on_pause,
        resume: on_resume,
        terminate: on_terminate,
        control: on_control,
    };
    let main = app.ui_app_main;
    step("ui_app_main");
    let code = unsafe { main(count, args, &lifecycle, std::ptr::from_mut(&mut app).cast()) };
    step(&format!("ui_app_main returned {code}"));
    code
}

pub(crate) fn library_directory() -> Option<PathBuf> {
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    let symbol = fluxa_run as *const c_void;
    if unsafe { libc::dladdr(symbol, &mut info) } == 0 || info.dli_fname.is_null() {
        return None;
    }
    let path = unsafe { CStr::from_ptr(info.dli_fname) };
    Path::new(path.to_str().ok()?)
        .parent()
        .map(Path::to_path_buf)
}

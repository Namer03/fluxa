//! mpv's main-thread runner (`MPV_ESPLUS_RUNNER`): mpv binds the TV's video
//! plane to the app's Ecore window with `esplusplayer_set_ecore_display`,
//! which has to run on the app's main (Ecore) thread. Bound from mpv's own
//! thread, the first plane player of an app run killed Fluxa on the S95C
//! (Tizen 9, 2026-12-08); the Nuvio Tizen app hands mpv the same runner.
//!
//! mpv calls `run(fn, arg, timeout_ms)`: on the main thread it runs at once;
//! from another thread it is queued and waited for at most `timeout_ms`.
//! The main thread runs the queue at every tick and before each of its own
//! mpv calls (`drain`): mpv asks from its core thread while holding the core
//! lock, so a main thread that went on into mpv (a property read) would wait
//! for that lock while mpv waits for it (S95C: 3.2 s, then no picture). An
//! Ecore thread-safe call wakes the loop when it is idle. A call that timed
//! out is cancelled, so it never runs later with an argument its caller has
//! already dropped.

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

type Call = unsafe extern "C" fn(*mut c_void);
type PostAsync = unsafe extern "C" fn(Call, *mut c_void);

static MAIN_THREAD: AtomicI64 = AtomicI64::new(0);
static POST: OnceLock<PostAsync> = OnceLock::new();
static QUEUE: Mutex<Vec<Arc<Job>>> = Mutex::new(Vec::new());

const PENDING: u8 = 0;
const DONE: u8 = 1;
const CANCELLED: u8 = 2;

struct Job {
    call: Call,
    arg: usize,
    state: Mutex<u8>,
    finished: Condvar,
}

impl Job {
    fn run(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *state == PENDING {
            unsafe { (self.call)(self.arg as *mut c_void) };
            *state = DONE;
            self.finished.notify_all();
        }
    }
}

fn thread_id() -> i64 {
    unsafe { libc::syscall(libc::SYS_gettid) as i64 }
}

/// On the main thread, before mpv starts: the runner's address for
/// `MPV_ESPLUS_RUNNER`, or None when Ecore has no thread-safe call.
pub fn install() -> Option<String> {
    MAIN_THREAD.store(thread_id(), Ordering::Relaxed);
    if POST.get().is_none() {
        let library = unsafe { libloading::Library::new("libecore.so.1") }.ok()?;
        let post = unsafe {
            *library
                .get::<PostAsync>(b"ecore_main_loop_thread_safe_call_async")
                .ok()?
        };
        std::mem::forget(library);
        let _ = POST.set(post);
    }
    Some(runner())
}

/// The runner's address as mpv reads it (hex).
pub fn runner() -> String {
    format!("{:x}", run as usize)
}

pub fn installed() -> bool {
    POST.get().is_some()
}

/// On the main thread: runs the calls mpv is waiting for. Called at every
/// tick and before the main thread calls into mpv.
pub fn drain() {
    if thread_id() != MAIN_THREAD.load(Ordering::Relaxed) {
        return;
    }
    let jobs = std::mem::take(&mut *QUEUE.lock().unwrap_or_else(|e| e.into_inner()));
    for job in jobs {
        job.run();
    }
}

unsafe extern "C" fn wake(_: *mut c_void) {
    drain();
}

static IN_MPV: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Held by the main thread while it calls into mpv (video.rs): runs the
/// queue first, then marks the main thread as parked in mpv until dropped.
pub struct InMpv(());

impl Drop for InMpv {
    fn drop(&mut self) {
        IN_MPV.store(false, Ordering::SeqCst);
    }
}

pub fn enter_mpv() -> InMpv {
    drain();
    IN_MPV.store(true, Ordering::SeqCst);
    InMpv(())
}

/// 0 when `call` ran, 1 when it timed out (and will not run), -1 without
/// Ecore's thread-safe call.
///
/// While the main thread is parked inside an mpv call it may be waiting for
/// the very lock mpv holds while it asks; it is not using Ecore or Wayland
/// then, so the call runs on the asking thread instead.
pub unsafe extern "C" fn run(call: Call, arg: *mut c_void, timeout_ms: c_int) -> c_int {
    if thread_id() == MAIN_THREAD.load(Ordering::Relaxed) {
        unsafe { call(arg) };
        return 0;
    }
    let Some(post) = POST.get() else {
        return -1;
    };
    let job = Arc::new(Job {
        call,
        arg: arg as usize,
        state: Mutex::new(PENDING),
        finished: Condvar::new(),
    });
    QUEUE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(job.clone());
    unsafe { post(wake, std::ptr::null_mut()) };
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms.max(0) as u64);
    let mut state = job.state.lock().unwrap_or_else(|e| e.into_inner());
    while *state == PENDING && std::time::Instant::now() < deadline {
        if IN_MPV.load(Ordering::SeqCst) {
            unsafe { call(arg) };
            *state = DONE;
            eprintln!("fluxa: main thread parked in mpv; mpv's call ran on its own thread");
            break;
        }
        let slice = Duration::from_millis(10);
        state = job
            .finished
            .wait_timeout(state, slice)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    if *state == PENDING {
        *state = CANCELLED;
        eprintln!("fluxa: main-thread call for mpv timed out after {timeout_ms} ms");
        return 1;
    }
    0
}

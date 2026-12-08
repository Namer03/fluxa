//! mpv's main-thread runner (`MPV_ESPLUS_RUNNER`): mpv binds the TV's video
//! plane to the app's Ecore window with `esplusplayer_set_ecore_display`,
//! which has to run on the app's main (Ecore) thread. Bound from mpv's own
//! thread, the first plane player of an app run killed Fluxa on the S95C
//! (Tizen 9, 2026-12-08); the Nuvio Tizen app hands mpv the same runner.
//!
//! mpv calls `run(fn, arg, timeout_ms)`: on the main thread it runs at once;
//! from another thread it is posted to the Ecore loop and waited for at most
//! `timeout_ms`. A call that timed out is cancelled, so it never runs later
//! with an argument its caller has already dropped.

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

type Call = unsafe extern "C" fn(*mut c_void);
type PostAsync = unsafe extern "C" fn(Call, *mut c_void);

static MAIN_THREAD: AtomicI64 = AtomicI64::new(0);
static POST: OnceLock<PostAsync> = OnceLock::new();

const PENDING: u8 = 0;
const DONE: u8 = 1;
const CANCELLED: u8 = 2;

struct Job {
    call: Call,
    arg: usize,
    state: Mutex<u8>,
    finished: Condvar,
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

/// The runner's address as mpv reads it (hex), once `install` ran.
pub fn runner() -> String {
    format!("{:x}", run as usize)
}

pub fn installed() -> bool {
    POST.get().is_some()
}

unsafe extern "C" fn on_main(data: *mut c_void) {
    let job = unsafe { Arc::from_raw(data.cast_const().cast::<Job>()) };
    let mut state = job.state.lock().unwrap_or_else(|e| e.into_inner());
    if *state == PENDING {
        unsafe { (job.call)(job.arg as *mut c_void) };
        *state = DONE;
        job.finished.notify_all();
    }
}

/// 0 when `call` ran, 1 when it timed out (and will not run), -1 without
/// Ecore's thread-safe call.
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
    unsafe { post(on_main, Arc::into_raw(job.clone()).cast_mut().cast()) };
    let state = job.state.lock().unwrap_or_else(|e| e.into_inner());
    let timeout = Duration::from_millis(timeout_ms.max(0) as u64);
    let (mut state, _) = job
        .finished
        .wait_timeout_while(state, timeout, |state| *state == PENDING)
        .unwrap_or_else(|e| e.into_inner());
    if *state == PENDING {
        *state = CANCELLED;
        eprintln!("fluxa: main-thread call for mpv timed out after {timeout_ms} ms");
        return 1;
    }
    0
}

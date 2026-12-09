//! mpv's main-thread runner (`MPV_ESPLUS_RUNNER`): mpv binds the TV's video
//! plane to the app's Ecore window with `esplusplayer_set_ecore_display`,
//! which has to run on the app's main (Ecore) thread. Bound from mpv's own
//! thread, the first plane player of an app run killed Fluxa on the S95C
//! (Tizen 9, 2026-12-08); the Nuvio Tizen app hands mpv the same runner.
//!
//! mpv calls `run(fn, arg, timeout_ms)`: on the main thread it runs at once;
//! from another thread it is queued and waited for at most `timeout_ms`.
//! The main thread runs the queue at every tick (`drain`).
//!
//! mpv asks while its own threads wait for the answer, so the main thread
//! must never block inside mpv meanwhile: a property read would wait for
//! mpv, mpv for the main thread. On the S95C that was a 3 s timeout and no
//! picture, and running the bind on mpv's thread instead froze the app at
//! the first plane player (2026-12-09). So the main thread's mpv calls run
//! on a worker thread (`off_main`) while the main thread waits for them and
//! keeps running mpv's queued calls. A call that timed out is cancelled, so
//! it never runs later with an argument its caller has already dropped.

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, Sender};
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
        // Held during the call: a caller that gives up cannot free the
        // argument while the call still uses it.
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

fn on_main_thread() -> bool {
    thread_id() == MAIN_THREAD.load(Ordering::Relaxed)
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
/// tick and while the main thread waits for its own mpv calls.
pub fn drain() {
    if !on_main_thread() {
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

/// 0 when `call` ran, 1 when it timed out (and will not run), -1 without
/// Ecore's thread-safe call.
pub unsafe extern "C" fn run(call: Call, arg: *mut c_void, timeout_ms: c_int) -> c_int {
    if on_main_thread() {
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
    let started = std::time::Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms.max(0) as u64);
    let mut state = job.state.lock().unwrap_or_else(|e| e.into_inner());
    while *state == PENDING {
        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        state = job
            .finished
            .wait_timeout(state, deadline - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    if *state == PENDING {
        *state = CANCELLED;
        eprintln!("fluxa: main-thread call for mpv timed out after {timeout_ms} ms");
        return 1;
    }
    eprintln!(
        "fluxa: main-thread call for mpv ran after {} ms",
        started.elapsed().as_millis()
    );
    0
}

type Task = Box<dyn FnOnce() + Send + 'static>;

/// Moves a value to the worker; sound here because `off_main` waits until
/// the worker is done with it (mpv's client API is thread-safe).
struct AssertSend<T>(T);
unsafe impl<T> Send for AssertSend<T> {}
impl<T> AssertSend<T> {
    fn into_inner(self) -> T {
        self.0
    }
}

fn worker() -> &'static Mutex<Sender<Task>> {
    static WORKER: OnceLock<Mutex<Sender<Task>>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<Task>();
        std::thread::Builder::new()
            .name("fluxa-mpv-calls".into())
            .spawn(move || {
                for task in receiver {
                    task();
                }
            })
            .expect("mpv call thread");
        Mutex::new(sender)
    })
}

struct Finished {
    done: Mutex<bool>,
    signal: Condvar,
}

/// Runs `f` (mpv client calls, no GL) on the worker thread when called on the
/// main thread with the runner installed, running mpv's queued main-thread
/// calls while it waits; elsewhere it runs `f` here.
pub fn off_main<R>(f: impl FnOnce() -> R) -> R {
    if !installed() || !on_main_thread() {
        return f();
    }
    drain();
    let mut result: Option<std::thread::Result<R>> = None;
    let finished = Arc::new(Finished {
        done: Mutex::new(false),
        signal: Condvar::new(),
    });
    {
        let f = AssertSend(f);
        let out = AssertSend(&mut result as *mut Option<std::thread::Result<R>>);
        let finished = finished.clone();
        let task: Box<dyn FnOnce() + Send + '_> = Box::new(move || {
            let f = f.into_inner();
            let out = out.into_inner();
            let value = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            unsafe { *out = Some(value) };
            *finished.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
            finished.signal.notify_all();
        });
        // Safe: this function does not return before the task has run.
        let task: Task = unsafe { std::mem::transmute(task) };
        worker()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(task)
            .expect("mpv call thread alive");
    }
    let mut done = finished.done.lock().unwrap_or_else(|e| e.into_inner());
    while !*done {
        drop(done);
        drain();
        done = finished.done.lock().unwrap_or_else(|e| e.into_inner());
        if *done {
            break;
        }
        done = finished
            .signal
            .wait_timeout(done, Duration::from_millis(2))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    drop(done);
    match result.take().expect("mpv call result") {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

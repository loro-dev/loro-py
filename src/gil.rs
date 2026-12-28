//! When to hold the GIL while calling into the Loro core.
//!
//! The core blocks: an edit waits for the document lock, and a commit waits while another
//! thread delivers events for the same document. A Python callback needs the GIL to finish.
//! A thread that waited in the core with the GIL held would therefore deadlock with the
//! thread that runs the callback.
//!
//! Every call that can take a core lock goes through [`core`] or [`quick`], and every call
//! from the core into Python goes through [`Callback`]. Releasing the GIL is not free: with
//! another busy Python thread, getting it back can take a whole switch interval. So the GIL
//! is kept when the call cannot block:
//!
//! - no other call is inside the core ([`IN_CORE`] is 0), and
//! - the call cannot hand the GIL to another thread halfway: it is [`quick`], or no Python
//!   callback is registered ([`CALLBACKS`] is 0).
//!
//! Both counters only leave 0 while the GIL is held, so a thread holding the GIL reads
//! values that stay true until its call returns. This relies on the module not declaring
//! free-threading support: Python then enables the GIL when it imports loro. Always release
//! the GIL here before changing that.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pyo3::{call::PyCallArgs, marker::Ungil, prelude::*};

/// Calls into the core that do not hold the GIL all the time.
static IN_CORE: AtomicUsize = AtomicUsize::new(0);
/// Calls of [`before_fork`] whose fork is not over.
static FORKING: AtomicUsize = AtomicUsize::new(0);
/// Until when calls wait for the forks. Locked only while the GIL is held, so never during
/// the fork of another thread.
static FORKS_END: Mutex<Option<Instant>> = Mutex::new(None);
thread_local! {
    /// The part of [`IN_CORE`] that is this thread's. More than one if a callback calls Loro.
    static OWN_IN_CORE: Cell<usize> = const { Cell::new(0) };
    /// The part of [`FORKING`] that is this thread's.
    static OWN_FORKING: Cell<usize> = const { Cell::new(0) };
}
/// Python callbacks the core can call.
static CALLBACKS: AtomicUsize = AtomicUsize::new(0);

struct Entered;

impl Entered {
    fn new() -> Self {
        IN_CORE.fetch_add(1, SeqCst);
        OWN_IN_CORE.set(OWN_IN_CORE.get() + 1);
        Self
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        OWN_IN_CORE.set(OWN_IN_CORE.get() - 1);
        IN_CORE.fetch_sub(1, SeqCst);
    }
}

/// How long a fork waits for the calls of other threads. After that it goes on: a call can
/// take long, and a callback may wait for the forking thread.
const MAX_FORK_WAIT: Duration = Duration::from_secs(1);
/// How long new calls are held back, from the start of the fork. Then they go on: another
/// fork hook may wait for their thread. It is longer, for the hooks that run after ours.
const MAX_HOLD: Duration = Duration::from_secs(2);

/// `os.fork()` copies only the calling thread, so a core lock that another thread holds
/// would stay locked in the child forever. `multiprocessing` forks by default on Linux
/// before Python 3.14. So keep other threads from entering the core and wait until those
/// inside are done. That includes their callbacks, which can run while the core has a lock.
#[pyfunction]
fn before_fork(py: Python<'_>) {
    FORKING.fetch_add(1, SeqCst);
    OWN_FORKING.set(OWN_FORKING.get() + 1);
    let now = Instant::now();
    *forks_end() = Some(now + MAX_HOLD);
    wait_while(py, || {
        IN_CORE.load(SeqCst) > OWN_IN_CORE.get() && now.elapsed() < MAX_FORK_WAIT
    });
}

#[pyfunction]
fn after_fork_in_parent() {
    // 0 if another fork hook imported loro: then this fork did not call `before_fork`.
    if let Some(rest) = OWN_FORKING.get().checked_sub(1) {
        OWN_FORKING.set(rest);
        FORKING.fetch_sub(1, SeqCst);
    }
}

/// The other threads are gone.
#[pyfunction]
fn after_fork_in_child() {
    OWN_FORKING.set(0);
    FORKING.store(0, SeqCst);
    IN_CORE.store(OWN_IN_CORE.get(), SeqCst);
}

fn forks_end() -> std::sync::MutexGuard<'static, Option<Instant>> {
    FORKS_END.lock().unwrap_or_else(|e| e.into_inner())
}

/// Let other threads take the GIL while `condition` holds.
fn wait_while(py: Python<'_>, condition: impl Fn() -> bool) {
    while condition() {
        py.detach(|| std::thread::sleep(Duration::from_micros(100)));
    }
}

/// Wait for the forks of other threads. Not in a callback: the fork waits for the core call
/// around it.
fn wait_for_forks(py: Python<'_>) {
    if OWN_IN_CORE.get() == 0 && OWN_FORKING.get() == 0 {
        wait_while(py, || {
            FORKING.load(SeqCst) > 0 && forks_end().is_some_and(|end| Instant::now() < end)
        });
    }
}

pub fn register_fork_hooks(py: Python<'_>) -> PyResult<()> {
    let os = py.import("os")?;
    // Windows has no fork.
    if os.hasattr("register_at_fork")? {
        let hooks = pyo3::types::PyDict::new(py);
        hooks.set_item("before", wrap_pyfunction!(before_fork, py)?)?;
        hooks.set_item(
            "after_in_parent",
            wrap_pyfunction!(after_fork_in_parent, py)?,
        )?;
        hooks.set_item("after_in_child", wrap_pyfunction!(after_fork_in_child, py)?)?;
        os.call_method("register_at_fork", (), Some(&hooks))?;
    }
    Ok(())
}

fn enter<T: Ungil>(may_call_python: bool, f: impl FnOnce() -> T + Ungil) -> T {
    let can_block = IN_CORE.load(SeqCst) > 0 || (may_call_python && CALLBACKS.load(SeqCst) > 0);
    if !can_block {
        return f();
    }
    Python::attach(|py| {
        wait_for_forks(py);
        // Dropped after the GIL is taken back.
        let _entered = Entered::new();
        py.detach(f)
    })
}

/// Call into the core. The call may run Python callbacks.
pub fn core<T: Ungil>(f: impl FnOnce() -> T + Ungil) -> T {
    enter(true, f)
}

/// Call into the core for an operation that never commits, emits events or runs a callback,
/// such as an edit or a read of one container. Use [`core`] when in doubt.
pub fn quick<T: Ungil>(f: impl FnOnce() -> T + Ungil) -> T {
    enter(false, f)
}

/// A Python callable that the core can call.
pub struct Callback(Py<PyAny>);

impl Callback {
    /// Must be created with the GIL held, before the core can see it. Dropping it is safe on
    /// any thread: without the GIL, PyO3 defers the decref.
    pub fn new(callable: Py<PyAny>) -> Self {
        CALLBACKS.fetch_add(1, SeqCst);
        Self(callable)
    }

    /// Take the GIL, build the arguments, call the callable and read its result.
    pub fn call<A, R>(
        &self,
        args: impl FnOnce() -> A,
        read: impl FnOnce(&Bound<'_, PyAny>) -> PyResult<R>,
    ) -> PyResult<R>
    where
        A: for<'py> PyCallArgs<'py>,
    {
        Python::attach(|py| read(&self.0.bind(py).call1(args())?))
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        CALLBACKS.fetch_sub(1, SeqCst);
    }
}

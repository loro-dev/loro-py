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
//! - no other thread is inside the core ([`IN_CORE`] is 0), and
//! - the call cannot hand the GIL to another thread halfway: it is [`quick`], or no Python
//!   callback is registered ([`CALLBACKS`] is 0).
//!
//! Both counters only leave 0 while the GIL is held, so a thread holding the GIL reads
//! values that stay true until its call returns. This relies on the module not declaring
//! free-threading support: Python then enables the GIL when it imports loro. Always release
//! the GIL here before changing that.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use pyo3::{call::PyCallArgs, marker::Ungil, prelude::*};

/// Threads inside the core that do not hold the GIL for the whole call.
static IN_CORE: AtomicUsize = AtomicUsize::new(0);
/// The threads of [`IN_CORE`] that are not in a Python callback right now, so they may hold
/// a core lock. It changes only while the GIL is held.
static RUNNING: AtomicUsize = AtomicUsize::new(0);
/// Threads in `os.fork()`, see [`before_fork`].
static FORKING: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    /// The calls of this thread that [`IN_CORE`] counts.
    static ENTERED: Cell<usize> = const { Cell::new(0) };
    static IS_FORKING: Cell<bool> = const { Cell::new(false) };
}
/// Python callbacks the core can call.
static CALLBACKS: AtomicUsize = AtomicUsize::new(0);

struct Entered;

impl Entered {
    fn new() -> Self {
        IN_CORE.fetch_add(1, SeqCst);
        RUNNING.fetch_add(1, SeqCst);
        ENTERED.set(ENTERED.get() + 1);
        Self
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        ENTERED.set(ENTERED.get() - 1);
        RUNNING.fetch_sub(1, SeqCst);
        IN_CORE.fetch_sub(1, SeqCst);
    }
}

/// The time a thread of the core spends in a Python callback.
struct InPython(bool);

impl InPython {
    fn new() -> Self {
        // Not entered: a call that kept the GIL, such as the drop of a document.
        let entered = ENTERED.get() > 0;
        if entered {
            RUNNING.fetch_sub(1, SeqCst);
        }
        Self(entered)
    }
}

impl Drop for InPython {
    fn drop(&mut self) {
        if self.0 {
            RUNNING.fetch_add(1, SeqCst);
        }
    }
}

/// `os.fork()` copies only the calling thread, so a core lock that another thread holds
/// would stay locked in the child forever. `multiprocessing` forks by default on Linux
/// before Python 3.14. So keep other threads from entering the core and wait until those
/// inside are done. A long import should not block the fork: give up after a second.
#[pyfunction]
fn before_fork(py: Python<'_>) {
    IS_FORKING.set(true);
    FORKING.fetch_add(1, SeqCst);
    let start = Instant::now();
    while RUNNING.load(SeqCst) > 0 && start.elapsed() < Duration::from_secs(1) {
        nap(py);
    }
}

#[pyfunction]
fn after_fork_in_parent() {
    IS_FORKING.set(false);
    FORKING.fetch_sub(1, SeqCst);
}

/// The other threads are gone.
#[pyfunction]
fn after_fork_in_child() {
    IS_FORKING.set(false);
    FORKING.store(0, SeqCst);
    IN_CORE.store(ENTERED.get(), SeqCst);
    // This thread called `fork`, so it is in Python.
    RUNNING.store(0, SeqCst);
}

/// Let other threads take the GIL.
fn nap(py: Python<'_>) {
    py.detach(|| std::thread::sleep(Duration::from_micros(100)));
}

/// Wait for the forks of other threads. Not in a callback: the core call around it, which
/// the fork may be waiting for, has to finish.
fn wait_for_forks(py: Python<'_>) {
    while FORKING.load(SeqCst) > 0 && ENTERED.get() == 0 && !IS_FORKING.get() {
        nap(py);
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
        Python::attach(|py| {
            let _in_python = InPython::new();
            read(&self.0.bind(py).call1(args())?)
        })
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        CALLBACKS.fetch_sub(1, SeqCst);
    }
}

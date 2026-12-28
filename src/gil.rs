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

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use pyo3::{call::PyCallArgs, marker::Ungil, prelude::*};

/// Threads inside the core that do not hold the GIL for the whole call.
static IN_CORE: AtomicUsize = AtomicUsize::new(0);
/// Python callbacks the core can call.
static CALLBACKS: AtomicUsize = AtomicUsize::new(0);

struct Entered;

impl Entered {
    fn new() -> Self {
        IN_CORE.fetch_add(1, SeqCst);
        Self
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        IN_CORE.fetch_sub(1, SeqCst);
    }
}

fn enter<T: Ungil>(may_call_python: bool, f: impl FnOnce() -> T + Ungil) -> T {
    let can_block = IN_CORE.load(SeqCst) > 0 || (may_call_python && CALLBACKS.load(SeqCst) > 0);
    if !can_block {
        return f();
    }
    Python::attach(|py| {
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

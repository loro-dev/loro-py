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
//! values that stay true until its call returns.
//!
//! Without a GIL (a free-threaded build, [`FREE_THREADED`]) other threads run at any time, so
//! none of this can be known, and every call detaches from the interpreter. It has to: Python
//! stops all attached threads, for example to collect garbage. A thread that waits in the core
//! while attached cannot stop, so the thread it waits for would never get out of its callback.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crate::err::PyLoroError;
use pyo3::{call::PyCallArgs, ffi, marker::Ungil, prelude::*};

/// Whether this is built for a Python without a GIL. Such a Python can still run with one, if
/// another module needs it. That makes no difference here.
pub const FREE_THREADED: bool = cfg!(Py_GIL_DISABLED);

/// Calls into the core that do not hold the GIL all the time.
static IN_CORE: InCore = InCore([const { Shard(AtomicUsize::new(0)) }; SHARDS]);
/// Without a GIL every call counts itself. Threads that all wrote to one counter would slow
/// each other down, so they are spread over several.
const SHARDS: usize = if FREE_THREADED { 64 } else { 1 };
struct InCore([Shard; SHARDS]);
/// As large as what processors share, which is up to 128 bytes.
#[repr(align(128))]
struct Shard(AtomicUsize);

impl InCore {
    fn total(&self) -> usize {
        self.0.iter().map(|shard| shard.0.load(SeqCst)).sum()
    }

    /// The calls of other threads.
    fn others(&self) -> usize {
        self.total() - OWN_IN_CORE.get()
    }
}
/// Calls of [`before_fork`] whose fork is not over.
static FORKING: AtomicUsize = AtomicUsize::new(0);
/// Until when calls wait for the forks, in milliseconds since [`START`]. Not a mutex: another
/// thread could have it locked during the fork.
static FORKS_END: AtomicU64 = AtomicU64::new(0);
/// Set by [`register_fork_hooks`], before the first fork that uses it.
static START: LazyLock<Instant> = LazyLock::new(Instant::now);
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    /// Which shard of [`IN_CORE`] this thread uses.
    static SHARD: usize = match SHARDS {
        1 => 0,
        shards => NEXT_SHARD.fetch_add(1, SeqCst) % shards,
    };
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
        IN_CORE.0[SHARD.with(|s| *s)].0.fetch_add(1, SeqCst);
        OWN_IN_CORE.set(OWN_IN_CORE.get() + 1);
        Self
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        OWN_IN_CORE.set(OWN_IN_CORE.get() - 1);
        IN_CORE.0[SHARD.with(|s| *s)].0.fetch_sub(1, SeqCst);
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
    let now = Instant::now();
    // First the end: a call that sees the fork reads it.
    FORKS_END.fetch_max(millis(now + MAX_HOLD), SeqCst);
    FORKING.fetch_add(1, SeqCst);
    OWN_FORKING.set(OWN_FORKING.get() + 1);
    wait_while(py, || IN_CORE.others() > 0 && now.elapsed() < MAX_FORK_WAIT);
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
    for shard in &IN_CORE.0 {
        shard.0.store(0, SeqCst);
    }
    IN_CORE.0[SHARD.with(|s| *s)]
        .0
        .store(OWN_IN_CORE.get(), SeqCst);
}

fn millis(time: Instant) -> u64 {
    time.duration_since(*START).as_millis() as u64
}

/// Let other threads take the GIL while `condition` holds.
fn wait_while(py: Python<'_>, condition: impl Fn() -> bool) {
    while condition() {
        py.detach(|| std::thread::sleep(Duration::from_micros(100)));
    }
}

/// Count a call, after the forks of other threads. It does not wait in a callback: the fork
/// waits for the core call around it.
fn enter_after_forks(py: Python<'_>) -> Entered {
    let is_first = OWN_IN_CORE.get() == 0 && OWN_FORKING.get() == 0;
    let must_wait =
        || is_first && FORKING.load(SeqCst) > 0 && millis(Instant::now()) < FORKS_END.load(SeqCst);
    loop {
        // Count first, then look for forks. A fork does it the other way around, so without a
        // GIL too at least one of the two sees the other.
        let entered = Entered::new();
        if !must_wait() {
            return entered;
        }
        drop(entered);
        wait_while(py, must_wait);
    }
}

pub fn register_fork_hooks(py: Python<'_>) -> PyResult<()> {
    LazyLock::force(&START);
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
    let can_block =
        FREE_THREADED || IN_CORE.total() > 0 || (may_call_python && CALLBACKS.load(SeqCst) > 0);
    if !can_block {
        return f();
    }
    Python::attach(|py| {
        // Dropped after the GIL is taken back.
        let _entered = enter_after_forks(py);
        py.detach(f)
    })
}

thread_local! {
    /// What callbacks of the innermost [`core`] call on this thread raised. `None` outside of
    /// such a call.
    static RAISED: RefCell<Option<Option<PyErr>>> = const { RefCell::new(None) };
}

/// Collects what callbacks raise. A callback can call Loro, so these nest: it holds what the
/// call around it has collected, and dropping it puts that back.
struct Raised(Option<Option<PyErr>>);

impl Raised {
    fn collect() -> Self {
        Self(RAISED.replace(Some(None)))
    }

    fn finish(self) -> Option<PyErr> {
        RAISED.take().flatten()
    }
}

impl Drop for Raised {
    fn drop(&mut self) {
        // Drops an exception if the core panicked: the caller gets that panic.
        RAISED.set(self.0.take());
    }
}

/// Keep the exception for the end of the [`core`] call around the callback. The core is not
/// told: it completes its operation, and the other subscribers get the event too. Python
/// can raise only one exception, so it prints any further ones.
fn raise_later(py: Python<'_>, error: PyErr) {
    let rest = RAISED.with_borrow_mut(|raised| match raised {
        Some(first @ None) => {
            *first = Some(error);
            None
        }
        _ => Some(error),
    });
    if let Some(error) = rest {
        error.write_unraisable(py, None);
    }
}

/// Call into the core. The call may run Python callbacks. Fails with the exception that one
/// of them raised, after the operation is done.
pub fn core<T: Ungil>(f: impl FnOnce() -> T + Ungil) -> PyResult<T> {
    let raised = Raised::collect();
    let result = enter(true, f);
    match raised.finish() {
        Some(error) => Err(error),
        None => Ok(result),
    }
}

/// [`core`] for an operation that can fail itself. If a callback raised too, this raises the
/// exception of the callback, such as a `KeyboardInterrupt`. The error of the operation is
/// then at the end of its `__context__` chain.
pub fn try_core<T: Send, E: Send + Into<PyLoroError>>(
    f: impl FnOnce() -> Result<T, E> + Ungil,
) -> PyResult<T> {
    let raised = Raised::collect();
    let result = enter(true, f);
    match (raised.finish(), result) {
        (None, result) => result.map_err(|e| e.into().into()),
        (Some(error), Ok(_)) => Err(error),
        (Some(error), Err(context)) => Err(Python::attach(|py| {
            let context: PyErr = context.into().into();
            let mut last = error.value(py).clone().into_any();
            // Python code can make the chain a cycle.
            for _ in 0..100 {
                match last.getattr("__context__") {
                    Ok(next) if !next.is_none() => last = next,
                    _ => {
                        let _ = last.setattr("__context__", context.value(py));
                        break;
                    }
                }
            }
            error
        })),
    }
}

/// [`core`] for a destructor, which cannot raise. Python prints the exception.
// The functions that replace the deprecated ones need Python 3.12.
#[allow(deprecated)]
pub fn core_in_drop(f: impl FnOnce() + Ungil) {
    let run = || {
        if let Err(error) = core(f) {
            Python::attach(|py| error.write_unraisable(py, None));
        }
    };
    if !FREE_THREADED && CALLBACKS.load(SeqCst) == 0 {
        return run();
    }
    // A failed call drops its temporary objects while its exception is set. A callback must
    // not run with that, or it fails and the exception is lost.
    Python::attach(|_py| {
        let (mut kind, mut value, mut traceback) = (null_mut(), null_mut(), null_mut());
        // SAFETY: the GIL is held. `PyErr_Restore` takes back the references, which may be
        // null. `PyErr::take` does not fit: it panics for a `PanicException`.
        unsafe { ffi::PyErr_Fetch(&mut kind, &mut value, &mut traceback) };
        run();
        unsafe { ffi::PyErr_Restore(kind, value, traceback) };
    })
}

/// A handle of the core that keeps its document alive: a document, a container, an undo
/// manager or a diff with containers. Dropping the last one commits the pending edits, which can
/// run callbacks.
pub struct Handle<T: Send>(ManuallyDrop<T>);

impl<T: Send> Handle<T> {
    pub fn into_inner(self) -> T {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is not used again, and its destructor does not run.
        unsafe { ManuallyDrop::take(&mut this.0) }
    }
}

impl<T: Send> From<T> for Handle<T> {
    fn from(inner: T) -> Self {
        Self(ManuallyDrop::new(inner))
    }
}

impl<T: Send> Deref for Handle<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Send> DerefMut for Handle<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Send + Clone> Clone for Handle<T> {
    fn clone(&self) -> Self {
        T::clone(self).into()
    }
}

impl<T: Send + Default> Default for Handle<T> {
    fn default() -> Self {
        T::default().into()
    }
}

impl<T: Send + fmt::Debug> fmt::Debug for Handle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        T::fmt(self, f)
    }
}

impl<T: Send> Drop for Handle<T> {
    fn drop(&mut self) {
        // SAFETY: `self.0` is not used again.
        let inner = unsafe { ManuallyDrop::take(&mut self.0) };
        // Only the last handle commits. Releasing the GIL for each one would be slow.
        let last = loro::drop_except_last_handles(inner);
        if !last.is_empty() {
            core_in_drop(move || drop(last));
        }
    }
}

/// Run `f`, which makes several [`quick`] calls into the core, without another thread in between.
/// `None` if another thread is in a call: then this one must let it have the GIL. Always
/// `None` without a GIL.
pub fn if_alone<T>(_py: Python<'_>, f: impl FnOnce() -> T) -> Option<T> {
    // The GIL is held, so no thread can start a call meanwhile. `f` must not run Python code.
    (!FREE_THREADED && IN_CORE.others() == 0).then(f)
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

    /// Take the GIL, build the arguments, call the callable and read its result. `None` if
    /// that raised an exception, which [`core`] then raises.
    pub fn call<A, R>(
        &self,
        args: impl FnOnce() -> A,
        read: impl FnOnce(&Bound<'_, PyAny>) -> PyResult<R>,
    ) -> Option<R>
    where
        A: for<'py> PyCallArgs<'py>,
    {
        Python::attach(|py| {
            let result = self.0.bind(py).call1(args()).and_then(|r| read(&r));
            result.map_err(|error| raise_later(py, error)).ok()
        })
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        CALLBACKS.fetch_sub(1, SeqCst);
    }
}

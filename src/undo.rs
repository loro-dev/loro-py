use pyo3::prelude::*;

use crate::gil::{core, quick, try_core, Callback, Handle};
use crate::{
    container::Cursor,
    doc::{AbsolutePosition, CounterSpan, LoroDoc},
    err::PyLoroResult,
    event::DiffEvent,
    value::LoroValue,
};

pub fn register_class(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<UndoManager>()?;
    m.add_class::<UndoOrRedo>()?;
    m.add_class::<UndoItemMeta>()?;
    m.add_class::<CursorWithPos>()?;
    Ok(())
}

#[pyclass(frozen)]
pub struct UndoManager(Handle<loro::InnerUndoManager>);

#[pymethods]
impl UndoManager {
    /// Create a new UndoManager.
    #[new]
    pub fn new(doc: &LoroDoc) -> PyResult<Self> {
        // The inner manager takes `&self`, so threads can share it while the GIL is
        // released. `loro::UndoManager` needs `&mut self` and also sets this limit.
        core(|| {
            let undo = loro::InnerUndoManager::new(doc.doc.inner());
            undo.set_max_undo_steps(100);
            Self(undo.into())
        })
    }

    pub fn undo(&self) -> PyLoroResult<bool> {
        Ok(try_core(|| self.0.undo())?)
    }

    /// Redo the last change made by the peer.
    pub fn redo(&self) -> PyLoroResult<bool> {
        Ok(try_core(|| self.0.redo())?)
    }

    /// How many times the undo manager can undo.
    pub fn undo_count(&self) -> usize {
        quick(|| self.0.undo_count())
    }

    /// How many times the undo manager can redo.
    pub fn redo_count(&self) -> usize {
        quick(|| self.0.redo_count())
    }

    /// Record a new checkpoint.
    pub fn record_new_checkpoint(&self) -> PyLoroResult<()> {
        Ok(try_core(|| self.0.record_new_checkpoint())?)
    }

    /// Whether the undo manager can undo.
    pub fn can_undo(&self) -> bool {
        quick(|| self.0.can_undo())
    }

    /// Whether the undo manager can redo.
    pub fn can_redo(&self) -> bool {
        quick(|| self.0.can_redo())
    }

    /// If a local event's origin matches the given prefix, it will not be recorded in the
    /// undo stack.
    pub fn add_exclude_origin_prefix(&self, prefix: &str) -> PyResult<()> {
        core(|| self.0.add_exclude_origin_prefix(prefix))?;
        Ok(())
    }

    /// Set the maximum number of undo steps. The default value is 100.
    pub fn set_max_undo_steps(&self, size: usize) -> PyResult<()> {
        core(|| self.0.set_max_undo_steps(size))?;
        Ok(())
    }

    /// Set the maximum bytes kept across the undo and redo stacks.
    pub fn set_max_undo_bytes(&self, max_bytes: usize) -> PyResult<()> {
        core(|| self.0.set_max_undo_bytes(max_bytes))?;
        Ok(())
    }

    /// Get the maximum retained bytes across the undo and redo stacks.
    pub fn max_undo_bytes(&self) -> usize {
        quick(|| self.0.max_undo_bytes())
    }

    /// Get the estimated memory used by the undo and redo stacks, in bytes.
    pub fn used_bytes(&self) -> usize {
        quick(|| self.0.used_bytes())
    }

    /// Set the merge interval in ms. The default value is 0, which means no merge.
    pub fn set_merge_interval(&self, interval: i64) -> PyResult<()> {
        core(|| self.0.set_merge_interval(interval))?;
        Ok(())
    }

    /// Set the listener for push events.
    /// The listener will be called when a new undo/redo item is pushed into the stack.
    pub fn set_on_push(&self, on_push: Py<PyAny>) -> PyResult<()> {
        let on_push = Callback::new(on_push);
        core(|| {
            self.0
                .set_on_push(Some(Box::new(move |undo_or_redo, span, event| {
                    let args = || {
                        (
                            UndoOrRedo::from(undo_or_redo),
                            CounterSpan::from(span),
                            event.map(|e| DiffEvent::from(loro::event::DiffEvent::from(e))),
                        )
                    };
                    on_push
                        .call(args, |m| Ok(m.extract::<Option<UndoItemMeta>>()?))
                        .flatten()
                        .map(loro::undo::UndoItemMeta::from)
                        .unwrap_or_default()
                })))
        })?;
        Ok(())
    }

    /// Set the listener for pop events.
    /// The listener will be called when an undo/redo item is popped from the stack.
    pub fn set_on_pop(&self, on_pop: Py<PyAny>) -> PyResult<()> {
        let on_pop = Callback::new(on_pop);
        core(|| {
            self.0
                .set_on_pop(Some(Box::new(move |undo_or_redo, span, meta| {
                    let args = || {
                        (
                            UndoOrRedo::from(undo_or_redo),
                            CounterSpan::from(span),
                            UndoItemMeta::from(meta),
                        )
                    };
                    on_pop.call(args, |_| Ok(()));
                })))
        })?;
        Ok(())
    }

    /// Clear the undo stack and the redo stack
    pub fn clear(&self) -> PyResult<()> {
        core(|| self.0.clear())?;
        Ok(())
    }

    /// Ignore local edits and checkouts until `resume` is called.
    ///
    /// Remote changes are still tracked, so earlier steps stay valid. Close any open group
    /// before pausing.
    pub fn pause(&self) -> PyResult<()> {
        core(|| self.0.pause())?;
        Ok(())
    }

    /// Resume recording after `pause`.
    pub fn resume(&self) -> PyResult<()> {
        core(|| self.0.resume())?;
        Ok(())
    }

    /// Whether the undo manager is paused.
    pub fn is_paused(&self) -> bool {
        quick(|| self.0.is_paused())
    }

    /// Will start a new group of changes, all subsequent changes will be merged
    /// into a new item on the undo stack. If we receive remote changes, we determine
    /// whether or not they are conflicting. If the remote changes are conflicting
    /// we split the undo item and close the group. If there are no conflict
    /// in changed container ids we continue the group merge.
    pub fn group_start(&self) -> PyLoroResult<()> {
        Ok(try_core(|| self.0.group_start())?)
    }

    /// Ends the current group, calling UndoManager::undo() after this will
    /// undo all changes that occurred during the group.
    pub fn group_end(&self) -> PyResult<()> {
        core(|| self.0.group_end())?;
        Ok(())
    }

    /// Get the peer id of the undo manager
    pub fn peer(&self) -> u64 {
        quick(|| self.0.peer())
    }

    /// Get the metadata of the top undo stack item, if any.
    pub fn top_undo_meta(&self) -> Option<UndoItemMeta> {
        quick(|| self.0.top_undo_meta()).map(UndoItemMeta::from)
    }

    /// Get the metadata of the top redo stack item, if any.
    pub fn top_redo_meta(&self) -> Option<UndoItemMeta> {
        quick(|| self.0.top_redo_meta()).map(UndoItemMeta::from)
    }

    /// Get the value associated with the top undo stack item, if any.
    pub fn top_undo_value(&self) -> Option<LoroValue> {
        quick(|| self.0.top_undo_value()).map(Into::into)
    }

    /// Get the value associated with the top redo stack item, if any.
    pub fn top_redo_value(&self) -> Option<LoroValue> {
        quick(|| self.0.top_redo_value()).map(Into::into)
    }
}

#[pyclass(eq, eq_int, from_py_object)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoOrRedo {
    Undo,
    Redo,
}

#[pyclass(get_all, from_py_object)]
#[derive(Debug, Clone)]
pub struct UndoItemMeta {
    pub value: LoroValue,
    pub cursors: Vec<CursorWithPos>,
}

#[pymethods]
impl UndoItemMeta {
    #[new]
    #[pyo3(signature = (value=None, cursors=Vec::new()))]
    pub fn new(value: Option<LoroValue>, cursors: Vec<CursorWithPos>) -> Self {
        let value = value.unwrap_or(LoroValue(loro::LoroValue::Null));
        Self { value, cursors }
    }
}

#[pyclass(get_all, from_py_object)]
#[derive(Debug, Clone)]
pub struct CursorWithPos {
    pub cursor: Cursor,
    pub pos: AbsolutePosition,
}

#[pymethods]
impl CursorWithPos {
    #[new]
    pub fn new(cursor: Cursor, pos: AbsolutePosition) -> Self {
        Self { cursor, pos }
    }
}

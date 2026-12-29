use std::sync::Arc;

use loro::{ContainerTrait, LoroList as LoroListInner};
use pyo3::prelude::*;
use pyo3::{
    exceptions::{PyIndexError, PyValueError},
    BoundObject,
};

use crate::container::utils::{
    py_any_to_loro_values, read_slice, slice_indices_positions, SliceOrInt,
};
use crate::convert::{is_too_deep_for_python, too_deep};
use crate::gil::{core, quick, Callback, Handle};
use crate::{
    doc::LoroDoc,
    err::{PyLoroError, PyLoroResult},
    event::{DiffEvent, Subscription},
    value::{ContainerID, LoroValue, ValueOrContainer, ID},
};

use super::{Container, Cursor, Side};

#[pyclass(frozen, sequence, from_py_object)]
#[derive(Debug, Clone, Default)]
pub struct LoroList(pub Handle<LoroListInner>);

#[pymethods]
impl LoroList {
    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    #[new]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the container is attached to a document
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    #[getter]
    pub fn is_attached(&self) -> bool {
        quick(|| self.0.is_attached())
    }

    /// Insert a value at the given position.
    pub fn insert(&self, pos: usize, v: LoroValue) -> PyLoroResult<()> {
        quick(|| self.0.insert(pos, &v))?;
        Ok(())
    }

    /// Delete values at the given position.
    #[inline]
    pub fn delete(&self, pos: usize, len: usize) -> PyLoroResult<()> {
        quick(|| self.0.delete(pos, len))?;
        Ok(())
    }

    /// Get the value at the given position.
    #[inline]
    pub fn get(&self, index: usize) -> Option<ValueOrContainer> {
        quick(|| self.0.get(index)).map(ValueOrContainer::from)
    }

    /// Get the deep value of the container.
    #[inline]
    pub fn get_deep_value(&self) -> LoroValue {
        quick(|| self.0.get_deep_value()).into()
    }

    /// Get the shallow value of the container.
    ///
    /// This does not convert the state of sub-containers; instead, it represents them as [LoroValue::Container].
    #[inline]
    pub fn get_value(&self) -> LoroValue {
        quick(|| self.0.get_value()).into()
    }

    /// Get the ID of the container.
    #[getter]
    #[inline]
    pub fn id(&self) -> ContainerID {
        quick(|| self.0.id()).into()
    }

    /// Pop the last element of the list.
    #[inline]
    pub fn pop(&self) -> PyLoroResult<Option<LoroValue>> {
        // An error after the element is deleted would lose it.
        let last = quick(|| self.0.len().checked_sub(1).and_then(|i| self.0.get(i)));
        if let Some(loro::ValueOrContainer::Value(last)) = last {
            if is_too_deep_for_python(&last) {
                return Err(too_deep().into());
            }
        }
        let ans = quick(|| self.0.pop())?.map(LoroValue::from);
        Ok(ans)
    }

    /// Push a value to the list.
    #[inline]
    pub fn push(&self, v: LoroValue) -> PyLoroResult<()> {
        quick(|| self.0.push(&v))?;
        Ok(())
    }

    /// Push a container to the list.
    #[inline]
    pub fn push_container(&self, child: Container) -> PyLoroResult<Container> {
        let container = quick(|| self.0.push_container(loro::Container::from(child)))?;
        Ok(container.into())
    }

    /// Iterate over the elements of the list.
    pub fn for_each(&self, f: Py<PyAny>) -> PyResult<()> {
        let f = Callback::new(f);
        let mut is_ok = true;
        core(|| {
            self.0.for_each(&mut |v| {
                // Stop calling it once it raises.
                is_ok = is_ok
                    && f.call(|| (ValueOrContainer::from(v),), |_| Ok(()))
                        .is_some();
            })
        })?;
        Ok(())
    }

    pub fn __getitem__<'py>(
        &self,
        py: Python<'py>,
        index: SliceOrInt<'py>,
    ) -> PyResult<Bound<'py, PyAny>> {
        match index {
            SliceOrInt::Slice(slice) => {
                let list = read_slice(
                    &slice,
                    &*self.0,
                    |list| quick(|| list.len()),
                    |list, i| quick(|| list.get(i)),
                    |list| {
                        let mut all = Vec::new();
                        quick(|| list.for_each(&mut |v| all.push(v)));
                        all
                    },
                )?;
                list.into_pyobject(py)
            }
            SliceOrInt::Int(idx) => {
                let value: ValueOrContainer = quick(|| self.0.get(idx))
                    .ok_or(PyIndexError::new_err("index out of range"))?
                    .into();
                Ok(value.into_pyobject(py)?.into_any().into_bound())
            }
        }
    }

    pub fn __setitem__<'py>(
        &self,
        index: SliceOrInt<'py>,
        value: Bound<'py, PyAny>,
    ) -> PyLoroResult<()> {
        match index {
            SliceOrInt::Int(idx) => {
                let extracted: LoroValue = value.extract().map_err(PyLoroError::from)?;
                quick(|| self.0.delete(idx, 1)).map_err(PyLoroError::from)?;
                quick(|| self.0.insert(idx, extracted.0)).map_err(PyLoroError::from)?;
                Ok(())
            }
            SliceOrInt::Slice(slice) => {
                let len = self.__len__() as isize;
                let indices = slice.indices(len).map_err(PyLoroError::from)?;

                let values = py_any_to_loro_values(&value).map_err(PyLoroError::from)?;

                if indices.step == 1 {
                    quick(|| self.0.delete(indices.start as usize, indices.slicelength))
                        .map_err(PyLoroError::from)?;

                    let mut pos = indices.start as usize;
                    for v in values {
                        quick(|| self.0.insert(pos, v)).map_err(PyLoroError::from)?;
                        pos += 1;
                    }
                    Ok(())
                } else {
                    if values.len() != indices.slicelength {
                        return Err(PyValueError::new_err(format!(
                            "attempt to assign sequence of size {} to extended slice of size {}",
                            values.len(),
                            indices.slicelength
                        ))
                        .into());
                    }

                    let positions = slice_indices_positions(&indices);
                    for (pos, v) in positions.into_iter().zip(values.into_iter()) {
                        quick(|| self.0.delete(pos, 1)).map_err(PyLoroError::from)?;
                        quick(|| self.0.insert(pos, v)).map_err(PyLoroError::from)?;
                    }
                    Ok(())
                }
            }
        }
    }

    pub fn __delitem__<'py>(&self, index: SliceOrInt<'py>) -> PyLoroResult<()> {
        match index {
            SliceOrInt::Int(idx) => self.delete(idx, 1),
            SliceOrInt::Slice(slice) => {
                let len = self.__len__() as isize;
                let indices = slice.indices(len).map_err(PyLoroError::from)?;

                if indices.slicelength == 0 {
                    return Ok(());
                }

                if indices.step == 1 {
                    self.delete(indices.start as usize, indices.slicelength)
                } else {
                    let mut positions = slice_indices_positions(&indices);
                    positions.sort_unstable();
                    for pos in positions.into_iter().rev() {
                        self.delete(pos, 1)?;
                    }
                    Ok(())
                }
            }
        }
    }

    /// Get the length of the list.
    #[inline]
    pub fn __len__(&self) -> usize {
        quick(|| self.0.len())
    }

    /// Whether the list is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        quick(|| self.0.is_empty())
    }

    /// Insert a container with the given type at the given index.
    ///
    /// # Example
    ///
    /// ```
    /// # use loro::{LoroDoc, ContainerType, LoroText, ToJson};
    /// # use serde_json::json;
    /// let doc = LoroDoc::new();
    /// let list = doc.get_list("m");
    /// let text = list.insert_container(0, LoroText::new()).unwrap();
    /// text.insert(0, "12");
    /// text.insert(0, "0");
    /// assert_eq!(doc.get_deep_value().to_json_value(), json!({"m": ["012"]}));
    /// ```
    #[inline]
    pub fn insert_container(&self, pos: usize, child: Container) -> PyLoroResult<Container> {
        let container = quick(|| self.0.insert_container(pos, loro::Container::from(child)))?;
        Ok(container.into())
    }

    /// Get the cursor at the given position.
    ///
    /// Using "index" to denote cursor positions can be unstable, as positions may
    /// shift with document edits. To reliably represent a position or range within
    /// a document, it is more effective to leverage the unique ID of each item/character
    /// in a List CRDT or Text CRDT.
    ///
    /// Loro optimizes State metadata by not storing the IDs of deleted elements. This
    /// approach complicates tracking cursors since they rely on these IDs. The solution
    /// recalculates position by replaying relevant history to update stable positions
    /// accurately. To minimize the performance impact of history replay, the system
    /// updates cursor info to reference only the IDs of currently present elements,
    /// thereby reducing the need for replay.
    ///
    /// # Example
    ///
    /// ```
    /// use loro::LoroDoc;
    /// use loro_internal::cursor::Side;
    ///
    /// let doc = LoroDoc::new();
    /// let list = doc.get_list("list");
    /// list.insert(0, 0).unwrap();
    /// let cursor = list.get_cursor(0, Side::Middle).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 0);
    /// list.insert(0, 0).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 1);
    /// list.insert(0, 0).unwrap();
    /// list.insert(0, 0).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 3);
    /// list.insert(4, 0).unwrap();
    /// assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 3);
    /// ```
    pub fn get_cursor(&self, pos: usize, side: Side) -> Option<Cursor> {
        quick(|| self.0.get_cursor(pos, side.into())).map(Cursor::from)
    }

    /// Converts the LoroList to a Vec of LoroValue.
    ///
    /// This method unwraps the internal Arc and clones the data if necessary,
    /// returning a Vec containing all the elements of the LoroList as LoroValue.
    ///
    /// # Returns
    ///
    /// A Vec<LoroValue> containing all elements of the LoroList.
    ///
    /// # Example
    ///
    /// ```
    /// use loro::{LoroDoc, LoroValue};
    ///
    /// let doc = LoroDoc::new();
    /// let list = doc.get_list("my_list");
    /// list.insert(0, 1).unwrap();
    /// list.insert(1, "hello").unwrap();
    /// list.insert(2, true).unwrap();
    ///
    /// let vec = list.to_vec();
    /// ```
    pub fn to_vec(&self) -> Vec<LoroValue> {
        quick(|| self.0.to_vec())
            .into_iter()
            .map(LoroValue::from)
            .collect()
    }

    /// Delete all elements in the list.
    pub fn clear(&self) -> PyLoroResult<()> {
        quick(|| self.0.clear())?;
        Ok(())
    }

    /// Get the ID of the list item at the given position.
    pub fn get_id_at(&self, pos: usize) -> Option<ID> {
        quick(|| self.0.get_id_at(pos)).map(ID::from)
    }

    pub fn doc(&self) -> PyResult<Option<LoroDoc>> {
        Ok(core(|| self.0.doc())?.map(|doc| doc.into()))
    }

    /// Subscribe the events of a container.
    ///
    /// The callback will be invoked when the container is changed.
    /// Returns a subscription that can be used to unsubscribe.
    ///
    /// The events will be emitted after a transaction is committed. A transaction is committed when:
    ///
    /// - `doc.commit()` is called.
    /// - `doc.export(mode)` is called.
    /// - `doc.import(data)` is called.
    /// - `doc.checkout(version)` is called.
    pub fn subscribe(&self, callback: Py<PyAny>) -> PyResult<Option<Subscription>> {
        let callback = Callback::new(callback);
        let subscription = core(|| {
            self.0.subscribe(Arc::new(move |e| {
                callback.call(|| (DiffEvent::from(e),), |_| Ok(()));
            }))
        })?;
        Ok(subscription.map(|s| s.into()))
    }
}

use std::sync::Arc;

use crate::gil::{core, quick, Callback, Handle};
use crate::{
    container::utils::{py_any_to_loro_values, slice_indices_positions, SliceOrInt},
    doc::LoroDoc,
    err::{PyLoroError, PyLoroResult},
    event::{DiffEvent, Subscription},
    value::{ContainerID, LoroValue, ValueOrContainer},
};
use loro::{ContainerTrait, LoroMovableList as LoroMovableListInner, PeerID};
use pyo3::prelude::*;
use pyo3::{
    exceptions::{PyIndexError, PyValueError},
    BoundObject,
};

use super::{Container, Cursor, Side};

#[pyclass(frozen, sequence, from_py_object)]
#[derive(Debug, Clone, Default)]
pub struct LoroMovableList(pub Handle<LoroMovableListInner>);

#[pymethods]
impl LoroMovableList {
    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    #[new]
    pub fn new() -> Self {
        Self::default()
    }

    /// Get the container id.
    #[getter]
    pub fn id(&self) -> ContainerID {
        quick(|| self.0.id()).into()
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

    /// Delete the value at the given position.
    pub fn delete(&self, pos: usize, len: usize) -> PyLoroResult<()> {
        quick(|| self.0.delete(pos, len))?;
        Ok(())
    }

    /// Get the value at the given position.
    pub fn get(&self, index: usize) -> Option<ValueOrContainer> {
        quick(|| self.0.get(index)).map(ValueOrContainer::from)
    }

    /// Get the length of the list.
    pub fn __len__(&self) -> usize {
        quick(|| self.0.len())
    }

    pub fn __getitem__<'py>(
        &self,
        py: Python<'py>,
        index: SliceOrInt<'py>,
    ) -> PyResult<Bound<'py, PyAny>> {
        match index {
            SliceOrInt::Slice(slice) => {
                let indices = slice.indices(quick(|| self.0.len()) as isize)?;
                let mut i = indices.start;
                let mut list: Vec<ValueOrContainer> = Vec::with_capacity(indices.slicelength);

                for _ in 0..indices.slicelength {
                    list.push(
                        quick(|| self.0.get(i as usize))
                            .ok_or(PyIndexError::new_err("index out of range"))?
                            .into(),
                    );
                    i += indices.step;
                }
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
                quick(|| self.0.set(idx, extracted.0)).map_err(PyLoroError::from)?;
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

                    let mut current = indices.start;
                    for v in values {
                        quick(|| self.0.set(current as usize, v)).map_err(PyLoroError::from)?;
                        current += indices.step;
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

    /// Whether the list is empty.
    pub fn is_empty(&self) -> bool {
        self.__len__() == 0
    }

    /// Get the shallow value of the list.
    ///
    /// It will not convert the state of sub-containers, but represent them as [LoroValue::Container].
    pub fn get_value(&self) -> LoroValue {
        quick(|| self.0.get_value()).into()
    }

    /// Get the deep value of the list.
    ///
    /// It will convert the state of sub-containers into a nested JSON value.
    pub fn get_deep_value(&self) -> LoroValue {
        quick(|| self.0.get_deep_value()).into()
    }

    /// Pop the last element of the list.
    pub fn pop(&self) -> PyLoroResult<Option<ValueOrContainer>> {
        let ans = quick(|| self.0.pop())?.map(ValueOrContainer::from);
        Ok(ans)
    }

    /// Push a value to the end of the list.
    pub fn push(&self, v: LoroValue) -> PyLoroResult<()> {
        quick(|| self.0.push(&v))?;
        Ok(())
    }

    /// Push a container to the end of the list.
    pub fn push_container(&self, child: Container) -> PyLoroResult<Container> {
        let container = quick(|| self.0.push_container(loro::Container::from(child)))?;
        Ok(container.into())
    }

    /// Set the value at the given position.
    pub fn set(&self, pos: usize, value: LoroValue) -> PyLoroResult<()> {
        quick(|| self.0.set(pos, &value))?;
        Ok(())
    }

    /// Move the value at the given position to the given position.
    pub fn mov(&self, from_: usize, to: usize) -> PyLoroResult<()> {
        quick(|| self.0.mov(from_, to))?;
        Ok(())
    }

    /// Insert a container at the given position.
    pub fn insert_container(&self, pos: usize, child: Container) -> PyLoroResult<Container> {
        let container = quick(|| self.0.insert_container(pos, loro::Container::from(child)))?;
        Ok(container.into())
    }

    /// Set the container at the given position.
    pub fn set_container(&self, pos: usize, child: Container) -> PyLoroResult<Container> {
        let container = quick(|| self.0.set_container(pos, loro::Container::from(child)))?;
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
    /// let list = doc.get_movable_list("list");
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

    /// Get the elements of the list as a vector of LoroValues.
    ///
    /// This method returns a vector containing all the elements in the list as LoroValues.
    /// It provides a convenient way to access the entire contents of the LoroMovableList
    /// as a standard Rust vector.
    ///
    /// # Returns
    ///
    /// A `Vec<LoroValue>` containing all elements of the list.
    ///
    /// # Example
    ///
    /// ```
    /// use loro::LoroDoc;
    ///
    /// let doc = LoroDoc::new();
    /// let list = doc.get_movable_list("mylist");
    /// list.insert(0, 1).unwrap();
    /// list.insert(1, "hello").unwrap();
    /// list.insert(2, true).unwrap();
    ///
    /// let vec = list.to_vec();
    /// assert_eq!(vec.len(), 3);
    /// assert_eq!(vec[0], 1.into());
    /// assert_eq!(vec[1], "hello".into());
    /// assert_eq!(vec[2], true.into());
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

    /// Get the creator of the list item at the given position.
    pub fn get_creator_at(&self, pos: usize) -> Option<PeerID> {
        quick(|| self.0.get_creator_at(pos))
    }

    /// Get the last mover of the list item at the given position.
    pub fn get_last_mover_at(&self, pos: usize) -> Option<PeerID> {
        quick(|| self.0.get_last_mover_at(pos))
    }

    /// Get the last editor of the list item at the given position.
    pub fn get_last_editor_at(&self, pos: usize) -> Option<PeerID> {
        quick(|| self.0.get_last_editor_at(pos))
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

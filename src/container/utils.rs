use crate::err::PyLoroResult;
use crate::gil::{if_alone, quick, try_core, Handle};
use crate::value::LoroValue as PyLoroValue;
use crate::value::ValueOrContainer;
use loro::event::{Diff, DiffBatch, ListDiffItem};
use loro::{ContainerTrait, LoroResult, LoroValue as CoreLoroValue};
use pyo3::{
    exceptions::PyTypeError,
    types::{
        slice::PySliceIndices, PyAnyMethods, PyInt, PySequence, PySequenceMethods, PySlice,
        PySliceMethods,
    },
    Bound, FromPyObject, PyAny, PyResult, Python,
};

#[derive(FromPyObject)]
pub enum SliceOrInt<'py> {
    Slice(Bound<'py, PySlice>),
    Int(usize),
}

pub fn py_any_to_loro_values(obj: &Bound<'_, PyAny>) -> PyResult<Vec<CoreLoroValue>> {
    let sequence = obj
        .cast::<PySequence>()
        .map_err(|_| PyTypeError::new_err("can only assign an iterable to a slice"))?;

    let length = sequence.len()?;
    let mut values = Vec::with_capacity(length);
    for idx in 0..length {
        let element = sequence.get_item(idx)?;
        let extracted: PyLoroValue = element.extract()?;
        values.push(extracted.0);
    }
    Ok(values)
}

pub fn slice_indices_positions(indices: &PySliceIndices) -> Vec<usize> {
    let mut positions = Vec::with_capacity(indices.slicelength);
    let mut current = indices.start;
    for _ in 0..indices.slicelength {
        positions.push(current as usize);
        current += indices.step;
    }
    positions
}

/// Get the indices of a slice. `slice.indices` calls the `__index__` of its parts, which can be
/// Python code. This calls it once, before anything of the list is read.
pub fn plain_slice<'py>(slice: &Bound<'py, PySlice>) -> PyResult<Bound<'py, PySlice>> {
    let part = |name| {
        let part = slice.getattr(name)?;
        if part.is_none() || part.is_exact_instance_of::<PyInt>() {
            Ok(part)
        } else {
            slice
                .py()
                .import("operator")?
                .call_method1("index", (part,))
        }
    };
    let parts = (part("start")?, part("stop")?, part("step")?);
    let slice = slice.get_type().call1(parts)?;
    Ok(slice.cast_into::<PySlice>()?)
}

/// What the two kinds of lists have in common.
pub trait AnyList: ContainerTrait + Sync {
    fn len(&self) -> usize;
    fn get(&self, index: usize) -> Option<loro::ValueOrContainer>;
    /// All items, read at once.
    fn get_all(&self) -> Vec<loro::ValueOrContainer>;
    fn insert(&self, index: usize, value: CoreLoroValue) -> LoroResult<()>;
    fn delete(&self, index: usize, len: usize) -> LoroResult<()>;
}

macro_rules! impl_any_list {
    ($($list:ty)*) => {$(
        impl AnyList for $list {
            fn len(&self) -> usize {
                self.len()
            }
            fn get(&self, index: usize) -> Option<loro::ValueOrContainer> {
                self.get(index)
            }
            fn get_all(&self) -> Vec<loro::ValueOrContainer> {
                let mut all = Vec::new();
                self.for_each(&mut |v| all.push(v));
                all
            }
            fn insert(&self, index: usize, value: CoreLoroValue) -> LoroResult<()> {
                self.insert(index, value)
            }
            fn delete(&self, index: usize, len: usize) -> LoroResult<()> {
                self.delete(index, len)
            }
        }
    )*};
}

impl_any_list!(loro::LoroList loro::LoroMovableList);

/// Read a slice of a list, all of it from one version.
pub fn read_slice(
    slice: &Bound<'_, PySlice>,
    list: &impl AnyList,
) -> PyResult<Vec<ValueOrContainer>> {
    let slice = plain_slice(slice)?;
    let read = || {
        let positions = slice_indices_positions(&slice.indices(list.len() as isize)?);
        let items = positions.into_iter().filter_map(|i| list.get(i));
        Ok(items.map(ValueOrContainer::from).collect())
    };
    if let Some(items) = if_alone(slice.py(), read) {
        return items;
    }
    // Another thread can edit the list between two reads, so read it all at once.
    let mut all: Vec<_> = quick(|| list.get_all()).into_iter().map(Some).collect();
    let positions = slice_indices_positions(&slice.indices(all.len() as isize)?);
    let items = positions.into_iter().filter_map(|i| all[i].take());
    Ok(items.map(ValueOrContainer::from).collect())
}

/// Replace `delete` items at `pos`.
pub struct Replace {
    pub pos: usize,
    pub delete: usize,
    pub insert: Vec<CoreLoroValue>,
}

/// Make edits that are sorted by position and do not overlap. Another thread cannot edit the
/// list in between, and a value that is rejected leaves the list as it is.
pub fn replace_items(py: Python<'_>, list: &impl AnyList, edits: Vec<Replace>) -> PyLoroResult<()> {
    check_values(edits.iter().flat_map(|edit| &edit.insert))?;
    let replace = || -> LoroResult<()> {
        for edit in edits.iter().rev() {
            if edit.delete > 0 {
                list.delete(edit.pos, edit.delete)?;
            }
            for (i, value) in edit.insert.iter().enumerate() {
                list.insert(edit.pos + i, value.clone())?;
            }
        }
        Ok(())
    };
    // Deleting nothing fails if the document cannot be edited. So an empty edit fails too, and
    // in a pre-commit callback this returns before `doc` and `apply_diff`, which panic there.
    quick(|| list.delete(0, 0))?;
    if let Some(result) = if_alone(py, replace) {
        return Ok(result?);
    }
    let Some(doc) = quick(|| list.doc()) else {
        return Ok(quick(replace)?);
    };
    // `apply_diff` skips a deleted container. An edit fails.
    if quick(|| list.is_deleted()) {
        return Ok(quick(replace)?);
    }
    // The core applies a diff without the edits of other threads in between.
    let doc = Handle::from(doc);
    let mut items = Vec::new();
    let mut end = 0;
    for edit in edits {
        let retain = edit.pos - end;
        end = edit.pos + edit.delete;
        items.push(ListDiffItem::Retain { retain });
        items.push(ListDiffItem::Delete {
            delete: edit.delete,
        });
        items.push(ListDiffItem::Insert {
            insert: edit
                .insert
                .into_iter()
                .map(loro::ValueOrContainer::Value)
                .collect(),
            is_move: false,
        });
    }
    items.retain(|item| match item {
        ListDiffItem::Retain { retain } => *retain > 0,
        ListDiffItem::Delete { delete } => *delete > 0,
        ListDiffItem::Insert { insert, .. } => !insert.is_empty(),
    });
    try_core(|| {
        let mut diff = DiffBatch::default();
        let _ = diff.push(list.id(), Diff::List(items));
        doc.apply_diff(diff)
    })?;
    Ok(())
}

/// Fails like an insert if the core rejects one of the values.
pub fn check_values<'a>(values: impl IntoIterator<Item = &'a CoreLoroValue>) -> LoroResult<()> {
    for value in values {
        if matches!(
            value,
            CoreLoroValue::Container(_) | CoreLoroValue::List(_) | CoreLoroValue::Map(_)
        ) {
            loro::LoroList::new().insert(0, value.clone())?;
        }
    }
    Ok(())
}

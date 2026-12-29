use crate::gil::quick;
use crate::value::LoroValue as PyLoroValue;
use crate::value::ValueOrContainer;
use loro::{ContainerTrait, LoroValue as CoreLoroValue};
use pyo3::{
    exceptions::PyTypeError,
    types::{PyAnyMethods, PySequence, PySequenceMethods, PySlice, PySliceIndices, PySliceMethods},
    Bound, FromPyObject, PyAny, PyResult,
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

/// Read a slice of a list. Other threads can edit the list between two reads, so this reads
/// again until the document has not changed meanwhile, or in the end the whole list at once.
pub fn read_slice<C: ContainerTrait + Sync>(
    slice: &Bound<'_, PySlice>,
    list: &C,
    len: impl Fn(&C) -> usize,
    get: impl Fn(&C, usize) -> Option<loro::ValueOrContainer>,
    get_all: impl Fn(&C) -> Vec<loro::ValueOrContainer>,
) -> PyResult<Vec<ValueOrContainer>> {
    // A list that is not attached to a document has no version.
    let version = || quick(|| list.doc().map(|doc| doc.state_frontiers()));
    for _ in 0..8 {
        let Some(before) = version() else {
            break;
        };
        let positions = slice_indices_positions(&slice.indices(len(list) as isize)?);
        let values: Option<Vec<_>> = positions
            .into_iter()
            .map(|i| get(list, i).map(ValueOrContainer::from))
            .collect();
        if let Some(values) = values {
            if version() == Some(before) {
                return Ok(values);
            }
        }
    }
    let mut all: Vec<_> = get_all(list).into_iter().map(Some).collect();
    let positions = slice_indices_positions(&slice.indices(all.len() as isize)?);
    Ok(positions
        .into_iter()
        .filter_map(|i| all[i].take())
        .map(ValueOrContainer::from)
        .collect())
}

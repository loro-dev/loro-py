use loro::{ContainerTrait, LoroUnknown as LoroUnknownInner};
use pyo3::prelude::*;

use crate::gil::{core, quick, Handle};
use crate::{doc::LoroDoc, value::ContainerID};

#[pyclass(frozen, from_py_object)]
#[derive(Debug, Clone)]
pub struct LoroUnknown(pub Handle<LoroUnknownInner>);

#[pymethods]
impl LoroUnknown {
    /// Get the container id.
    #[getter]
    pub fn id(&self) -> ContainerID {
        quick(|| self.0.id()).into()
    }

    pub fn doc(&self) -> PyResult<Option<LoroDoc>> {
        Ok(core(|| self.0.doc())?.map(|doc| doc.into()))
    }
}

use std::sync::Arc;

use loro::{ContainerTrait, LoroMap as LoroMapInner, PeerID};
use pyo3::{exceptions::PyKeyError, prelude::*, PyErr};

use crate::gil::{core, quick, Callback, Handle};
use crate::{
    doc::LoroDoc,
    err::PyLoroResult,
    event::{DiffEvent, Subscription},
    value::{ContainerID, LoroValue, ValueOrContainer},
};

use super::{Container, LoroCounter, LoroList, LoroMovableList, LoroText, LoroTree};

pub fn register_class(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<LoroMap>()?;
    Ok(())
}

#[pyclass(frozen, mapping, from_py_object)]
#[derive(Debug, Clone, Default)]
pub struct LoroMap(pub Handle<LoroMapInner>);

#[pymethods]
impl LoroMap {
    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted.
    /// To attach the container to the document, please insert it into an attached container.
    #[new]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the container is attached to a document.
    #[getter]
    pub fn is_attached(&self) -> bool {
        quick(|| self.0.is_attached())
    }

    /// Delete a key-value pair from the map.
    pub fn delete(&self, key: &str) -> PyLoroResult<()> {
        quick(|| self.0.delete(key))?;
        Ok(())
    }

    /// Iterate over the key-value pairs of the map.
    // TODO: why valueOrHandler?
    pub fn for_each(&self, f: Py<PyAny>) -> PyResult<()> {
        let f = Callback::new(f);
        let mut is_ok = true;
        core(|| {
            self.0.for_each(|key, v| {
                // Stop calling it once it raises.
                let args = || (key, ValueOrContainer::from(v));
                is_ok = is_ok && f.call(args, |_| Ok(())).is_some();
            })
        })?;
        Ok(())
    }

    /// Insert a key-value pair into the map.
    pub fn insert(&self, key: &str, value: LoroValue) -> PyLoroResult<()> {
        quick(|| self.0.insert(key, value))?;
        Ok(())
    }

    /// Get the length of the map.
    pub fn __len__(&self) -> usize {
        quick(|| self.0.len())
    }

    pub fn __contains__(&self, key: &str) -> bool {
        quick(|| self.0.get(key)).is_some()
    }

    pub fn __getitem__(&self, key: &str) -> PyResult<ValueOrContainer> {
        self.get(key)
            .ok_or_else(|| PyKeyError::new_err(format!("Key {key} not found")))
    }

    pub fn __setitem__(&self, key: &str, value: LoroValue) -> PyLoroResult<()> {
        self.insert(key, value)
    }

    pub fn __delitem__(&self, key: &str) -> PyResult<()> {
        if !self.__contains__(key) {
            return Err(PyKeyError::new_err(format!("Key {key} not found")));
        }
        self.delete(key).map_err(PyErr::from)?;
        Ok(())
    }

    pub fn items(&self) -> Vec<(String, ValueOrContainer)> {
        quick(|| self.0.keys())
            .filter_map(|k| self.get(&k).map(|v| (k.to_string(), v)))
            .collect()
    }

    /// Get the ID of the map.
    #[getter]
    pub fn id(&self) -> ContainerID {
        quick(|| self.0.id()).clone().into()
    }

    /// Whether the map is empty.
    pub fn is_empty(&self) -> bool {
        quick(|| self.0.is_empty())
    }

    /// Get the value of the map with the given key.
    pub fn get(&self, key: &str) -> Option<ValueOrContainer> {
        quick(|| self.0.get(key)).map(|v| v.into())
    }

    /// Insert a container with the given type at the given key.
    ///
    /// # Example
    ///
    /// ```
    /// # use loro::{LoroDoc, LoroText, ContainerType, ToJson};
    /// # use serde_json::json;
    /// let doc = LoroDoc::new();
    /// let map = doc.get_map("m");
    /// let text = map.insert_container("t", LoroText::new()).unwrap();
    /// text.insert(0, "12");
    /// text.insert(0, "0");
    /// assert_eq!(doc.get_deep_value().to_json_value(), json!({"m": {"t": "012"}}));
    /// ```
    pub fn insert_container(&self, key: &str, child: Container) -> PyLoroResult<Container> {
        let container = quick(|| self.0.insert_container(key, loro::Container::from(child)))?;
        Ok(container.into())
    }

    /// Get the shallow value of the map.
    ///
    /// It will not convert the state of sub-containers, but represent them as [LoroValue::Container].
    pub fn get_value(&self) -> LoroValue {
        quick(|| self.0.get_value()).into()
    }

    /// Get the deep value of the map.
    ///
    /// It will convert the state of sub-containers into a nested JSON value.
    pub fn get_deep_value(&self) -> LoroValue {
        quick(|| self.0.get_deep_value()).into()
    }

    /// Get or create a container with the given key.
    pub fn get_or_create_container(&self, key: &str, child: Container) -> PyLoroResult<Container> {
        #[allow(deprecated)]
        let container = quick(|| {
            self.0
                .get_or_create_container(key, loro::Container::from(child))
        })?;
        Ok(container.into())
    }

    pub fn ensure_mergeable_list(&self, key: &str) -> PyLoroResult<LoroList> {
        Ok(LoroList::from(quick(|| self.0.ensure_mergeable_list(key))?))
    }

    pub fn ensure_mergeable_map(&self, key: &str) -> PyLoroResult<LoroMap> {
        Ok(LoroMap::from(quick(|| self.0.ensure_mergeable_map(key))?))
    }

    pub fn ensure_mergeable_tree(&self, key: &str) -> PyLoroResult<LoroTree> {
        Ok(LoroTree::from(quick(|| self.0.ensure_mergeable_tree(key))?))
    }

    pub fn ensure_mergeable_movable_list(&self, key: &str) -> PyLoroResult<LoroMovableList> {
        Ok(LoroMovableList::from(quick(|| {
            self.0.ensure_mergeable_movable_list(key)
        })?))
    }

    pub fn ensure_mergeable_text(&self, key: &str) -> PyLoroResult<LoroText> {
        Ok(LoroText::from(quick(|| self.0.ensure_mergeable_text(key))?))
    }

    pub fn ensure_mergeable_counter(&self, key: &str) -> PyLoroResult<LoroCounter> {
        Ok(LoroCounter::from(quick(|| {
            self.0.ensure_mergeable_counter(key)
        })?))
    }

    /// Delete all key-value pairs in the map.
    pub fn clear(&self) -> PyLoroResult<()> {
        quick(|| self.0.clear())?;
        Ok(())
    }

    // TODO: iter
    /// Get the keys of the map.
    pub fn keys(&self) -> Vec<String> {
        quick(|| self.0.keys()).map(|k| k.to_string()).collect()
    }

    /// Get the values of the map.
    pub fn values(&self) -> Vec<ValueOrContainer> {
        quick(|| self.0.values())
            .map(ValueOrContainer::from)
            .collect()
    }

    /// Get the peer id of the last editor on the given entry
    pub fn get_last_editor(&self, key: &str) -> Option<PeerID> {
        quick(|| self.0.get_last_editor(key))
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

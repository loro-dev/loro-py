#![allow(deprecated)]
use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Mutex, MutexGuard},
};

use loro::{awareness::EphemeralEventTrigger, LoroError, PeerID};
use pyo3::{prelude::*, types::PyBytes};

use crate::gil::{core, quick, Callback};
use crate::{err::PyLoroResult, event::Subscription, value::LoroValue};

pub fn register_class(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Awareness>()?;
    m.add_class::<AwarenessPeerUpdate>()?;
    m.add_class::<PeerInfo>()?;
    m.add_class::<EphemeralStore>()?;
    m.add_class::<EphemeralStoreEvent>()?;
    Ok(())
}

/// The core type is not thread-safe. The lock is only held for one of its methods, none of which
/// calls Python.
#[pyclass(frozen)]
pub struct Awareness(Mutex<loro::awareness::Awareness>);

impl Awareness {
    fn lock(&self) -> MutexGuard<'_, loro::awareness::Awareness> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[pymethods]
impl Awareness {
    #[new]
    pub fn new(peer: PeerID, timeout: i64) -> Self {
        Self(Mutex::new(loro::awareness::Awareness::new(peer, timeout)))
    }

    pub fn encode(&self, peers: Vec<PeerID>) -> Cow<'_, [u8]> {
        let ans: Vec<u8> = self.lock().encode(&peers);
        Cow::Owned(ans)
    }

    pub fn encode_all(&self) -> Cow<'_, [u8]> {
        let ans: Vec<u8> = self.lock().encode_all();
        Cow::Owned(ans)
    }

    pub fn apply(&self, encoded_peers_info: Bound<'_, PyBytes>) -> AwarenessPeerUpdate {
        let (updated, added) = self.lock().apply(encoded_peers_info.as_bytes());
        AwarenessPeerUpdate { updated, added }
    }

    #[setter]
    #[pyo3(name = "local_state")]
    pub fn set_local_state(&self, value: LoroValue) {
        self.lock().set_local_state(value);
    }

    #[getter]
    #[pyo3(name = "local_state")]
    pub fn get_local_state(&self) -> Option<LoroValue> {
        self.lock().get_local_state().map(|x| x.into())
    }

    pub fn remove_outdated(&self) -> Vec<PeerID> {
        self.lock().remove_outdated()
    }

    #[getter]
    #[pyo3(name = "all_states")]
    pub fn get_all_states(&self) -> HashMap<PeerID, PeerInfo> {
        self.lock()
            .get_all_states()
            .iter()
            .map(|(p, i)| (*p, i.into()))
            .collect()
    }

    #[getter]
    pub fn peer(&self) -> PeerID {
        self.lock().peer()
    }
}

#[pyclass(get_all)]
#[derive(Debug, Clone)]
pub struct AwarenessPeerUpdate {
    pub updated: Vec<PeerID>,
    pub added: Vec<PeerID>,
}

#[pyclass(get_all)]
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub state: LoroValue,
    pub counter: i32,
    pub timestamp: i64,
}

#[pyclass(frozen)]
pub struct EphemeralStore(loro::awareness::EphemeralStore);

#[pymethods]
impl EphemeralStore {
    #[new]
    pub fn new(timeout: i64) -> Self {
        Self(loro::awareness::EphemeralStore::new(timeout))
    }

    pub fn encode(&self, key: &str) -> Vec<u8> {
        quick(|| self.0.encode(key))
    }

    pub fn encode_all(&self) -> Vec<u8> {
        quick(|| self.0.encode_all())
    }

    pub fn apply(&self, data: &[u8]) -> PyLoroResult<()> {
        core(|| self.0.apply(data))?.map_err(LoroError::DecodeError)?;
        Ok(())
    }

    pub fn set(&self, key: &str, value: LoroValue) -> PyResult<()> {
        core(|| self.0.set(key, value))?;
        Ok(())
    }

    pub fn delete(&self, key: &str) -> PyResult<()> {
        core(|| self.0.delete(key))?;
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<LoroValue> {
        quick(|| self.0.get(key)).map(|x| x.into())
    }

    pub fn remove_outdated(&self) -> PyResult<()> {
        core(|| self.0.remove_outdated())?;
        Ok(())
    }

    pub fn get_all_states(&self) -> HashMap<String, LoroValue> {
        quick(|| self.0.get_all_states())
            .into_iter()
            .map(|(k, v)| (k, v.into()))
            .collect()
    }

    pub fn keys(&self) -> Vec<String> {
        quick(|| self.0.keys())
    }

    /// Whether there are no live entries. Deleted entries do not count.
    pub fn is_empty(&self) -> bool {
        quick(|| self.0.is_empty())
    }

    /// Whether anything is stored, including deleted entries that have not expired yet.
    pub fn has_entries(&self) -> bool {
        quick(|| self.0.has_entries())
    }

    pub fn subscribe_local_updates(&self, callback: Py<PyAny>) -> PyResult<Subscription> {
        let callback = Callback::new(callback);
        let subscription = core(|| {
            self.0.subscribe_local_updates(Box::new(move |updates| {
                callback
                    .call(|| (updates,), |b| b.extract::<bool>())
                    .unwrap_or(true)
            }))
        })?;
        Ok(subscription.into())
    }

    pub fn subscribe(&self, callback: Py<PyAny>) -> PyResult<Subscription> {
        let callback = Callback::new(callback);
        let subscription = core(|| {
            self.0.subscribe(Box::new(move |updates| {
                let event = || {
                    (EphemeralStoreEvent {
                        by: match updates.by {
                            EphemeralEventTrigger::Local => "Local".to_string(),
                            EphemeralEventTrigger::Import => "Import".to_string(),
                            EphemeralEventTrigger::Timeout => "Timeout".to_string(),
                        },
                        added: updates.added.to_vec(),
                        updated: updates.updated.to_vec(),
                        removed: updates.removed.to_vec(),
                    },)
                };
                callback
                    .call(event, |b| b.extract::<bool>())
                    .unwrap_or(true)
            }))
        })?;
        Ok(subscription.into())
    }
}

#[pyclass(get_all, str)]
#[derive(Debug)]
pub struct EphemeralStoreEvent {
    by: String,
    added: Vec<String>,
    updated: Vec<String>,
    removed: Vec<String>,
}

impl std::fmt::Display for EphemeralStoreEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "EphemeralStoreEvent(by={:?}, added={:?}, updated={:?}, removed={:?})",
            self.by, self.added, self.updated, self.removed
        )
    }
}

use std::{borrow::Cow, cell::RefCell, collections::HashMap, sync::Mutex};

use loro::FractionalIndex;
use pyo3::{
    exceptions::{PyRecursionError, PyTypeError},
    prelude::*,
    types::{PyBool, PyBytes, PyDict, PyList, PyMapping, PyString},
    PyResult,
};
use rustc_hash::FxHashMap;

use crate::{
    awareness::PeerInfo,
    container::{
        Container, Cursor, LoroCounter, LoroList, LoroMap, LoroMovableList, LoroText, LoroTree,
        LoroUnknown, Side, TreeNode,
    },
    doc::{
        AbsolutePosition, ChangeMeta, Configure, CounterSpan, EncodedBlobMode, ExpandType,
        ExportMode, IdSpan, ImportBlobMetadata, LoroDoc, PosQueryResult,
    },
    event::{
        Attributes, ContainerDiff, Diff, DiffEvent, EventTriggerKind, Index, ListDiffItem,
        MapDelta, PathItem, Subscription, TextDelta, TreeDiff, TreeDiffItem, TreeExternalDiff,
    },
    undo::{CursorWithPos, UndoItemMeta, UndoOrRedo},
    value::{ContainerID, ContainerType, LoroValue, TreeID, ValueOrContainer, ID},
};

impl From<ID> for loro::ID {
    fn from(value: ID) -> Self {
        Self {
            peer: value.peer,
            counter: value.counter,
        }
    }
}

impl From<loro::ID> for ID {
    fn from(value: loro::ID) -> Self {
        Self {
            peer: value.peer,
            counter: value.counter,
        }
    }
}

pub fn pyobject_to_container_id(
    obj: &Bound<'_, PyAny>,
    ty: ContainerType,
) -> PyResult<loro::ContainerID> {
    if let Ok(value) = obj.cast::<PyString>() {
        return Ok(loro::ContainerID::new_root(&value.to_cow()?, ty.into()));
    }
    if let Ok(value) = obj.cast::<ContainerID>() {
        return Ok(loro::ContainerID::from(value.get()));
    }

    Err(PyTypeError::new_err("Invalid ContainerID"))
}

/// Lists and maps in a value from Python can be nested this deep, like Python's recursion limit.
/// Without a limit, a list that contains itself would use up the memory.
const MAX_DEPTH: usize = 1000;
/// Other clients can write deeper values. This is a little more than [`MAX_DEPTH`], so that what
/// Python stored can be read together with the containers around it. Python recurses when it frees
/// nested objects, and ends the process if the stack is too small. With a stack of 512 KB (the
/// default of threads on macOS) that took 1800 levels on 3.14t for musl on ARM64.
const MAX_DEPTH_TO_PYTHON: usize = 1200;

pub fn too_deep() -> PyErr {
    PyRecursionError::new_err("LoroValue is nested too deeply or contains itself")
}

fn is_nested_deeper_than(value: &loro::LoroValue, limit: usize) -> bool {
    let mut open = vec![(value, 0)];
    while let Some((value, depth)) = open.pop() {
        match value {
            loro::LoroValue::List(_) | loro::LoroValue::Map(_) if depth == limit => return true,
            loro::LoroValue::List(list) => open.extend(list.iter().map(|v| (v, depth + 1))),
            loro::LoroValue::Map(map) => open.extend(map.values().map(|v| (v, depth + 1))),
            _ => {}
        }
    }
    false
}

/// Whether [`loro_value_to_pyobject`] rejects the value.
pub fn is_too_deep_for_python(value: &loro::LoroValue) -> bool {
    is_nested_deeper_than(value, MAX_DEPTH_TO_PYTHON)
}

/// Whether to print a placeholder for the value: `Debug` recurses, so a deeper value can use up
/// the stack.
pub fn is_too_deep_to_print(value: &loro::LoroValue) -> bool {
    is_nested_deeper_than(value, 100)
}

/// A list or a map whose items are being converted. The conversions keep these in a `Vec`
/// instead of recursing: running out of stack would end the process, and a thread can have a
/// stack of only 512 KB.
enum Incoming<'py> {
    /// Its converted items tell which one is next.
    List(Bound<'py, PyList>, Vec<loro::LoroValue>),
    Map(
        Entries<'py>,
        /// The key of the item that is being converted.
        String,
        FxHashMap<String, loro::LoroValue>,
    ),
}

pub fn pyobject_to_loro_value(obj: &Bound<'_, PyAny>) -> PyResult<loro::LoroValue> {
    let mut open: Vec<Incoming<'_>> = Vec::new();
    let mut next = obj.clone();
    loop {
        let mut value = match scalar_to_loro_value(&next)? {
            Some(value) => value,
            None => {
                if open.len() == MAX_DEPTH {
                    return Err(too_deep());
                }
                let mut container = match next.cast::<PyList>() {
                    Ok(list) => Incoming::List(list.clone(), Vec::with_capacity(list.len())),
                    Err(_) => {
                        Incoming::Map(Entries::new(&next)?, String::new(), FxHashMap::default())
                    }
                };
                match container.next_item()? {
                    Some(item) => {
                        open.push(container);
                        next = item;
                        continue;
                    }
                    None => container.finish(),
                }
            }
        };
        // Add it to its container, which may be complete then.
        next = loop {
            let Some(container) = open.last_mut() else {
                return Ok(value);
            };
            container.add(value);
            if let Some(item) = container.next_item()? {
                break item;
            }
            value = open.pop().expect("it has a last item").finish();
        };
    }
}

impl<'py> Incoming<'py> {
    fn next_item(&mut self) -> PyResult<Option<Bound<'py, PyAny>>> {
        match self {
            Self::List(list, values) => Ok(list.get_item(values.len()).ok()),
            Self::Map(entries, current, _) => {
                let Some((key, value)) = entries.next()? else {
                    return Ok(None);
                };
                *current =
                    match key.cast::<PyString>() {
                        Ok(key) => key.to_string(),
                        Err(_) => return Err(PyTypeError::new_err(
                            "only dict with string keys is supported for converting to LoroValue",
                        )),
                    };
                Ok(Some(value))
            }
        }
    }

    fn add(&mut self, value: loro::LoroValue) {
        match self {
            Self::List(_, values) => values.push(value),
            Self::Map(_, key, map) => {
                map.insert(std::mem::take(key), value);
            }
        }
    }

    fn finish(self) -> loro::LoroValue {
        match self {
            Self::List(_, values) => loro::LoroValue::List(loro::LoroListValue::from(values)),
            Self::Map(_, _, map) => loro::LoroValue::Map(loro::LoroMapValue::from(map)),
        }
    }
}

/// `None` for a list or a mapping.
fn scalar_to_loro_value(obj: &Bound<'_, PyAny>) -> PyResult<Option<loro::LoroValue>> {
    if obj.is_none() {
        return Ok(Some(loro::LoroValue::Null));
    }

    if let Ok(value) = obj.extract::<bool>() {
        return Ok(Some(loro::LoroValue::Bool(value)));
    }
    if let Ok(value) = obj.extract::<i64>() {
        return Ok(Some(loro::LoroValue::I64(value)));
    }
    if let Ok(value) = obj.extract::<f64>() {
        return Ok(Some(loro::LoroValue::Double(value)));
    }
    if let Ok(value) = obj.cast::<PyBytes>() {
        return Ok(Some(loro::LoroValue::Binary(loro::LoroBinaryValue::from(
            value.as_bytes().to_vec(),
        ))));
    }
    if let Ok(value) = obj.cast::<PyString>() {
        return Ok(Some(loro::LoroValue::String(loro::LoroStringValue::from(
            value.to_string(),
        ))));
    }
    if obj.is_instance_of::<PyList>()
        || obj.is_instance_of::<PyDict>()
        || obj.cast::<PyMapping>().is_ok()
    {
        return Ok(None);
    }
    if let Ok(value) = obj.cast::<ContainerID>() {
        return Ok(Some(loro::LoroValue::Container(value.get().clone().into())));
    }
    Err(PyTypeError::new_err("Invalid LoroValue"))
}

/// The entries of a dict or another mapping that are left.
enum Entries<'py> {
    Dict(std::vec::IntoIter<(Bound<'py, PyAny>, Bound<'py, PyAny>)>),
    /// A mapping can compute its values, and reuse one object for all of them. So get a value
    /// only when the one before it has been converted.
    Mapping(Bound<'py, PyMapping>, std::vec::IntoIter<Bound<'py, PyAny>>),
}

impl<'py> Entries<'py> {
    fn new(obj: &Bound<'py, PyAny>) -> PyResult<Self> {
        if let Ok(dict) = obj.cast::<PyDict>() {
            // `iter` panics if another thread changes the dict meanwhile.
            let entries = RefCell::new(Vec::with_capacity(dict.len()));
            dict.locked_for_each(|key, value| {
                entries.borrow_mut().push((key, value));
                Ok(())
            })?;
            return Ok(Self::Dict(entries.into_inner().into_iter()));
        }
        let mapping = obj.cast::<PyMapping>()?;
        let keys: Vec<_> = mapping.keys()?.iter().collect();
        Ok(Self::Mapping(mapping.clone(), keys.into_iter()))
    }

    fn next(&mut self) -> PyResult<Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)>> {
        match self {
            Self::Dict(entries) => Ok(entries.next()),
            Self::Mapping(mapping, keys) => keys
                .next()
                .map(|key| Ok((key.clone(), mapping.get_item(&key)?)))
                .transpose(),
        }
    }
}

/// Like [`Incoming`]. Each has the items that are left.
enum Outgoing<'a, 'py> {
    List(std::slice::Iter<'a, loro::LoroValue>, Bound<'py, PyList>),
    Map(
        Box<dyn Iterator<Item = (&'a String, &'a loro::LoroValue)> + 'a>,
        Bound<'py, PyDict>,
    ),
}

/// Create the object. A list or a map is empty until the items that it adds to `open` are done.
fn start<'a, 'py>(
    py: Python<'py>,
    open: &mut Vec<Outgoing<'a, 'py>>,
    value: &'a loro::LoroValue,
) -> PyResult<Bound<'py, PyAny>> {
    let is_container = matches!(value, loro::LoroValue::List(_) | loro::LoroValue::Map(_));
    if is_container && open.len() == MAX_DEPTH_TO_PYTHON {
        return Err(too_deep());
    }
    match value {
        loro::LoroValue::List(list) => {
            let ans = PyList::empty(py);
            open.push(Outgoing::List(list.iter(), ans.clone()));
            Ok(ans.into_any())
        }
        loro::LoroValue::Map(map) => {
            let ans = PyDict::new(py);
            open.push(Outgoing::Map(Box::new(map.iter()), ans.clone()));
            Ok(ans.into_any())
        }
        value => scalar_to_pyobject(py, value),
    }
}

pub fn loro_value_to_pyobject(py: Python<'_>, value: LoroValue) -> PyResult<Bound<'_, PyAny>> {
    let mut open = Vec::new();
    let ans = start(py, &mut open, &value.0)?;
    while let Some(container) = open.last_mut() {
        match container {
            Outgoing::List(items, list) => match items.next() {
                Some(value) => {
                    let list = list.clone();
                    list.append(start(py, &mut open, value)?)?;
                }
                None => drop(open.pop()),
            },
            Outgoing::Map(items, dict) => match items.next() {
                Some((key, value)) => {
                    let dict = dict.clone();
                    dict.set_item(key, start(py, &mut open, value)?)?;
                }
                None => drop(open.pop()),
            },
        }
    }
    Ok(ans)
}

fn scalar_to_pyobject<'py>(
    py: Python<'py>,
    value: &loro::LoroValue,
) -> PyResult<Bound<'py, PyAny>> {
    match value {
        loro::LoroValue::Null => Ok(py.None().into_bound(py)),
        loro::LoroValue::Bool(b) => Ok(PyBool::new(py, *b).to_owned().into_any()),
        loro::LoroValue::Double(f) => Ok(f.into_pyobject(py)?.into_any()),
        loro::LoroValue::I64(i) => Ok(i.into_pyobject(py)?.into_any()),
        loro::LoroValue::String(s) => Ok(PyString::new(py, s).into_any()),
        loro::LoroValue::Binary(b) => Ok(PyBytes::new(py, b).into_any()),
        loro::LoroValue::Container(c) => Ok(ContainerID::from(c).into_pyobject(py)?.into_any()),
        loro::LoroValue::List(_) | loro::LoroValue::Map(_) => unreachable!("not a scalar"),
    }
}

impl From<loro::LoroDoc> for LoroDoc {
    fn from(value: loro::LoroDoc) -> Self {
        Self { doc: value.into() }
    }
}

impl From<ContainerType> for loro::ContainerType {
    fn from(value: ContainerType) -> loro::ContainerType {
        match value {
            ContainerType::Text {} => loro::ContainerType::Text,
            ContainerType::Map {} => loro::ContainerType::Map,
            ContainerType::List {} => loro::ContainerType::List,
            ContainerType::MovableList {} => loro::ContainerType::MovableList,
            ContainerType::Tree {} => loro::ContainerType::Tree,
            ContainerType::Counter {} => loro::ContainerType::Counter,
            ContainerType::Unknown { kind } => loro::ContainerType::Unknown(kind),
        }
    }
}
impl From<loro::ContainerType> for ContainerType {
    fn from(value: loro::ContainerType) -> ContainerType {
        match value {
            loro::ContainerType::Text => ContainerType::Text {},
            loro::ContainerType::Map => ContainerType::Map {},
            loro::ContainerType::List => ContainerType::List {},
            loro::ContainerType::MovableList => ContainerType::MovableList {},
            loro::ContainerType::Tree => ContainerType::Tree {},
            loro::ContainerType::Counter => ContainerType::Counter {},
            loro::ContainerType::Unknown(kind) => ContainerType::Unknown { kind },
        }
    }
}

impl From<ContainerID> for loro::ContainerID {
    fn from(value: ContainerID) -> loro::ContainerID {
        match value {
            ContainerID::Root {
                name,
                container_type,
            } => loro::ContainerID::Root {
                name: name.into(),
                container_type: container_type.into(),
            },
            ContainerID::Normal {
                peer,
                counter,
                container_type,
            } => loro::ContainerID::Normal {
                peer,
                counter,
                container_type: container_type.into(),
            },
        }
    }
}

impl From<&ContainerID> for loro::ContainerID {
    fn from(value: &ContainerID) -> loro::ContainerID {
        match value {
            ContainerID::Root {
                name,
                container_type,
            } => loro::ContainerID::Root {
                name: name.clone().into(),
                container_type: (*container_type).into(),
            },
            ContainerID::Normal {
                peer,
                counter,
                container_type,
            } => loro::ContainerID::Normal {
                peer: *peer,
                counter: *counter,
                container_type: (*container_type).into(),
            },
        }
    }
}

impl From<loro::ContainerID> for ContainerID {
    fn from(value: loro::ContainerID) -> ContainerID {
        match value {
            loro::ContainerID::Root {
                name,
                container_type,
            } => ContainerID::Root {
                name: name.to_string(),
                container_type: container_type.into(),
            },
            loro::ContainerID::Normal {
                peer,
                counter,
                container_type,
            } => ContainerID::Normal {
                peer,
                counter,
                container_type: container_type.into(),
            },
        }
    }
}

impl From<&loro::ContainerID> for ContainerID {
    fn from(value: &loro::ContainerID) -> ContainerID {
        match value {
            loro::ContainerID::Root {
                name,
                container_type,
            } => ContainerID::Root {
                name: name.to_string(),
                container_type: (*container_type).into(),
            },
            loro::ContainerID::Normal {
                peer,
                counter,
                container_type,
            } => ContainerID::Normal {
                peer: *peer,
                counter: *counter,
                container_type: (*container_type).into(),
            },
        }
    }
}

impl From<TreeID> for loro::TreeID {
    fn from(value: TreeID) -> Self {
        Self {
            peer: value.peer,
            counter: value.counter,
        }
    }
}

impl From<loro::TreeID> for TreeID {
    fn from(value: loro::TreeID) -> Self {
        Self {
            peer: value.peer,
            counter: value.counter,
        }
    }
}

impl From<loro::Configure> for Configure {
    fn from(value: loro::Configure) -> Self {
        Self(value)
    }
}

impl From<loro::IdSpan> for IdSpan {
    fn from(value: loro::IdSpan) -> Self {
        Self {
            peer: value.peer,
            counter: value.counter.into(),
        }
    }
}

impl<'a> From<&loro::event::ContainerDiff<'a>> for ContainerDiff {
    fn from(value: &loro::event::ContainerDiff<'a>) -> Self {
        Self {
            target: value.target.into(),
            path: value
                .path
                .iter()
                .map(|(id, index)| PathItem {
                    container: id.into(),
                    index: index.into(),
                })
                .collect(),
            is_unknown: value.is_unknown,
            diff: (&value.diff).into(),
        }
    }
}

impl From<&loro::Index> for Index {
    fn from(value: &loro::Index) -> Self {
        match value {
            loro::Index::Key(key) => Index::Key {
                key: key.to_string(),
            },
            loro::Index::Seq(index) => Index::Seq {
                index: *index as u32,
            },
            loro::Index::Node(target) => Index::Node {
                target: (*target).into(),
            },
        }
    }
}

impl From<Index> for loro::Index {
    fn from(value: Index) -> loro::Index {
        match value {
            Index::Key { key } => loro::Index::Key(key.into()),
            Index::Seq { index } => loro::Index::Seq(index as usize),
            Index::Node { target } => loro::Index::Node(target.into()),
        }
    }
}

pub(crate) fn tree_parent_id_to_option_tree_id(value: loro::TreeParentId) -> Option<TreeID> {
    match value {
        loro::TreeParentId::Node(id) => Some(id.into()),
        loro::TreeParentId::Root => None,
        loro::TreeParentId::Deleted | loro::TreeParentId::Unexist => unreachable!(
            "TreeParentId::Deleted or TreeParentId::Unexist should not be converted to TreeID"
        ),
    }
}

impl From<ListDiffItem> for loro::event::ListDiffItem {
    fn from(value: ListDiffItem) -> Self {
        match value {
            ListDiffItem::Insert { insert, is_move } => loro::event::ListDiffItem::Insert {
                insert: insert.into_iter().map(|v| v.into()).collect(),
                is_move,
            },
            ListDiffItem::Delete { delete } => loro::event::ListDiffItem::Delete {
                delete: delete as usize,
            },
            ListDiffItem::Retain { retain } => loro::event::ListDiffItem::Retain {
                retain: retain as usize,
            },
        }
    }
}

impl From<MapDelta> for loro::event::MapDelta<'static> {
    fn from(value: MapDelta) -> Self {
        loro::event::MapDelta {
            updated: value
                .updated
                .into_iter()
                .map(|(k, v)| (Cow::Owned(k), v.map(|v| v.into())))
                .collect(),
        }
    }
}

impl From<TreeDiffItem> for loro::TreeDiffItem {
    fn from(value: TreeDiffItem) -> Self {
        let target: loro::TreeID = value.target.into();
        let action = match value.action {
            TreeExternalDiff::Create {
                parent,
                index,
                fractional_index,
            } => loro::TreeExternalDiff::Create {
                parent: loro::TreeParentId::from(parent.map(loro::TreeID::from)),
                index: index as usize,
                position: FractionalIndex::from_hex_string(fractional_index),
            },
            TreeExternalDiff::Move {
                parent,
                index,
                fractional_index,
                old_parent,
                old_index,
            } => loro::TreeExternalDiff::Move {
                parent: loro::TreeParentId::from(parent.map(loro::TreeID::from)),
                index: index as usize,
                position: FractionalIndex::from_hex_string(fractional_index),
                old_parent: loro::TreeParentId::from(old_parent.map(loro::TreeID::from)),
                old_index: old_index as usize,
            },
            TreeExternalDiff::Delete {
                old_parent,
                old_index,
            } => loro::TreeExternalDiff::Delete {
                old_parent: loro::TreeParentId::from(old_parent.map(loro::TreeID::from)),
                old_index: old_index as usize,
            },
        };
        loro::TreeDiffItem { target, action }
    }
}

impl From<&loro::event::Diff<'_>> for Diff {
    fn from(value: &loro::event::Diff) -> Self {
        match value {
            loro::event::Diff::List(l) => {
                let mut ans = Vec::with_capacity(l.len());
                for item in l.iter() {
                    match item {
                        loro::event::ListDiffItem::Insert { insert, is_move } => {
                            let mut new_insert = Vec::with_capacity(insert.len());
                            for v in insert.iter() {
                                new_insert.push(v.clone().into());
                            }
                            ans.push(ListDiffItem::Insert {
                                insert: new_insert,
                                is_move: *is_move,
                            });
                        }
                        loro::event::ListDiffItem::Delete { delete } => {
                            ans.push(ListDiffItem::Delete {
                                delete: *delete as u32,
                            });
                        }
                        loro::event::ListDiffItem::Retain { retain } => {
                            ans.push(ListDiffItem::Retain {
                                retain: *retain as u32,
                            });
                        }
                    }
                }
                Diff::List { diff: ans }
            }
            loro::event::Diff::Text(t) => Diff::Text {
                diff: t.iter().map(|x| x.into()).collect::<Vec<_>>(),
            },
            loro::event::Diff::Map(m) => {
                let mut updated = HashMap::new();
                for (key, value) in m.updated.iter() {
                    updated.insert(key.to_string(), value.as_ref().map(|v| v.clone().into()));
                }

                Diff::Map {
                    diff: MapDelta { updated },
                }
            }
            loro::event::Diff::Tree(t) => {
                let mut diff = Vec::new();
                for item in t.iter() {
                    diff.push(TreeDiffItem {
                        target: item.target.into(),
                        action: match &item.action {
                            loro::TreeExternalDiff::Create {
                                parent,
                                index,
                                position,
                            } => TreeExternalDiff::Create {
                                parent: tree_parent_id_to_option_tree_id(*parent),
                                index: *index as u32,
                                fractional_index: position.to_string(),
                            },
                            loro::TreeExternalDiff::Move {
                                parent,
                                index,
                                position,
                                old_parent,
                                old_index,
                            } => TreeExternalDiff::Move {
                                parent: tree_parent_id_to_option_tree_id(*parent),
                                index: *index as u32,
                                fractional_index: position.to_string(),
                                old_parent: tree_parent_id_to_option_tree_id(*old_parent),
                                old_index: *old_index as u32,
                            },
                            loro::TreeExternalDiff::Delete {
                                old_parent,
                                old_index,
                            } => TreeExternalDiff::Delete {
                                old_parent: tree_parent_id_to_option_tree_id(*old_parent),
                                old_index: *old_index as u32,
                            },
                        },
                    });
                }
                Diff::Tree {
                    diff: TreeDiff { diff },
                }
            }
            loro::event::Diff::Counter(c) => Diff::Counter { diff: *c },
            loro::event::Diff::Unknown {} => Diff::Unknown {},
        }
    }
}

impl From<Diff> for loro::event::Diff<'static> {
    fn from(value: Diff) -> Self {
        match value {
            Diff::List { diff } => {
                loro::event::Diff::List(diff.into_iter().map(|i| i.into()).collect())
            }
            Diff::Text { diff } => {
                loro::event::Diff::Text(diff.into_iter().map(|i| (&i).into()).collect())
            }
            Diff::Map { diff } => loro::event::Diff::Map(diff.into()),
            Diff::Tree { diff } => loro::event::Diff::Tree(Cow::Owned(loro::TreeDiff {
                diff: diff.diff.into_iter().map(|i| i.into()).collect(),
            })),
            Diff::Counter { diff } => loro::event::Diff::Counter(diff),
            Diff::Unknown {} => loro::event::Diff::Unknown,
        }
    }
}

impl From<loro::EventTriggerKind> for EventTriggerKind {
    fn from(kind: loro::EventTriggerKind) -> Self {
        match kind {
            loro::EventTriggerKind::Local => Self::Local,
            loro::EventTriggerKind::Import => Self::Import,
            loro::EventTriggerKind::Checkout => Self::Checkout,
        }
    }
}

impl From<loro::LoroValue> for LoroValue {
    fn from(value: loro::LoroValue) -> Self {
        Self(value)
    }
}

impl From<LoroValue> for loro::LoroValue {
    fn from(value: LoroValue) -> Self {
        value.0
    }
}

impl From<&LoroValue> for loro::LoroValue {
    fn from(value: &LoroValue) -> Self {
        value.0.clone()
    }
}

impl From<loro::ValueOrContainer> for ValueOrContainer {
    fn from(value: loro::ValueOrContainer) -> Self {
        match value {
            loro::ValueOrContainer::Value(v) => ValueOrContainer::Value { value: v.into() },
            loro::ValueOrContainer::Container(c) => ValueOrContainer::Container {
                container: c.into(),
            },
        }
    }
}

impl From<ValueOrContainer> for loro::ValueOrContainer {
    fn from(value: ValueOrContainer) -> Self {
        match value {
            ValueOrContainer::Value { value } => Self::Value(value.into()),
            ValueOrContainer::Container { container } => Self::Container(container.into()),
        }
    }
}

impl From<loro::Container> for Container {
    fn from(value: loro::Container) -> Self {
        match value {
            loro::Container::List(c) => Container::List(LoroList::from(c)),
            loro::Container::Map(c) => Container::Map(LoroMap::from(c)),
            loro::Container::MovableList(c) => Container::MovableList(LoroMovableList::from(c)),
            loro::Container::Text(c) => Container::Text(LoroText::from(c)),
            loro::Container::Tree(c) => Container::Tree(LoroTree::from(c)),
            loro::Container::Counter(c) => Container::Counter(LoroCounter::from(c)),
            loro::Container::Unknown(c) => Container::Unknown(LoroUnknown::from(c)),
        }
    }
}
impl From<Container> for loro::Container {
    fn from(value: Container) -> Self {
        match value {
            Container::List(c) => loro::Container::List(c.0.into_inner()),
            Container::Map(c) => loro::Container::Map(c.0.into_inner()),
            Container::MovableList(c) => loro::Container::MovableList(c.0.into_inner()),
            Container::Text(c) => loro::Container::Text(c.0.into_inner()),
            Container::Tree(c) => loro::Container::Tree(c.0.into_inner()),
            Container::Counter(c) => loro::Container::Counter(c.0.into_inner()),
            Container::Unknown(c) => loro::Container::Unknown(c.0.into_inner()),
        }
    }
}

impl From<&Index> for loro::Index {
    fn from(value: &Index) -> Self {
        match value {
            Index::Key { key } => loro::Index::Key(key.clone().into()),
            Index::Seq { index } => loro::Index::Seq(*index as usize),
            Index::Node { target } => loro::Index::Node((*target).into()),
        }
    }
}

impl From<&TextDelta> for loro::TextDelta {
    fn from(value: &TextDelta) -> Self {
        match value {
            TextDelta::Retain { retain, attributes } => loro::TextDelta::Retain {
                retain: *retain,
                attributes: attributes
                    .as_ref()
                    .map(|a| a.0.iter().map(|(k, v)| (k.to_string(), v.into())).collect()),
            },
            TextDelta::Insert { insert, attributes } => loro::TextDelta::Insert {
                insert: insert.to_string(),
                attributes: attributes
                    .as_ref()
                    .map(|a| a.0.iter().map(|(k, v)| (k.to_string(), v.into())).collect()),
            },
            TextDelta::Delete { delete } => loro::TextDelta::Delete { delete: *delete },
        }
    }
}

impl From<&loro::TextDelta> for TextDelta {
    fn from(value: &loro::TextDelta) -> Self {
        match value {
            loro::TextDelta::Retain { retain, attributes } => TextDelta::Retain {
                retain: *retain,
                attributes: attributes.as_ref().map(|a| {
                    Attributes(
                        a.iter()
                            .map(|(k, v)| (k.to_string(), v.clone().into()))
                            .collect(),
                    )
                }),
            },
            loro::TextDelta::Insert { insert, attributes } => TextDelta::Insert {
                insert: insert.to_string(),
                attributes: attributes.as_ref().map(|a| {
                    Attributes(
                        a.iter()
                            .map(|(k, v)| (k.to_string(), v.clone().into()))
                            .collect(),
                    )
                }),
            },
            loro::TextDelta::Delete { delete } => TextDelta::Delete { delete: *delete },
        }
    }
}

impl From<loro::event::DiffEvent<'_>> for DiffEvent {
    fn from(diff_event: loro::event::DiffEvent) -> Self {
        Self {
            triggered_by: diff_event.triggered_by.into(),
            origin: diff_event.origin.to_string(),
            current_target: diff_event.current_target.map(|v| v.into()),
            events: diff_event.events.iter().map(ContainerDiff::from).collect(),
        }
    }
}

impl From<Side> for loro::cursor::Side {
    fn from(value: Side) -> Self {
        match value {
            Side::Left => loro::cursor::Side::Left,
            Side::Middle => loro::cursor::Side::Middle,
            Side::Right => loro::cursor::Side::Right,
        }
    }
}

impl From<loro::cursor::Side> for Side {
    fn from(value: loro::cursor::Side) -> Self {
        match value {
            loro::cursor::Side::Left => Side::Left,
            loro::cursor::Side::Middle => Side::Middle,
            loro::cursor::Side::Right => Side::Right,
        }
    }
}

impl From<Cursor> for loro::cursor::Cursor {
    fn from(value: Cursor) -> Self {
        value.0
    }
}

impl From<loro::cursor::Cursor> for Cursor {
    fn from(value: loro::cursor::Cursor) -> Self {
        Cursor(value)
    }
}

impl From<loro::Subscription> for Subscription {
    fn from(value: loro::Subscription) -> Self {
        Subscription(Mutex::new(Some(value)))
    }
}

impl From<loro::cursor::PosQueryResult> for PosQueryResult {
    fn from(value: loro::cursor::PosQueryResult) -> Self {
        Self {
            update: value.update.map(|c| c.into()),
            current: AbsolutePosition {
                pos: value.current.pos,
                side: value.current.side.into(),
            },
        }
    }
}

impl From<IdSpan> for loro::IdSpan {
    fn from(value: IdSpan) -> Self {
        loro::IdSpan {
            peer: value.peer,
            counter: value.counter.into(),
        }
    }
}

impl From<CounterSpan> for loro::CounterSpan {
    fn from(value: CounterSpan) -> Self {
        loro::CounterSpan {
            start: value.start,
            end: value.end,
        }
    }
}

impl From<loro::CounterSpan> for CounterSpan {
    fn from(value: loro::CounterSpan) -> Self {
        CounterSpan {
            start: value.start,
            end: value.end,
        }
    }
}

impl From<ExportMode> for loro::ExportMode<'_> {
    fn from(value: ExportMode) -> Self {
        match value {
            ExportMode::Snapshot {} => loro::ExportMode::Snapshot,
            ExportMode::Updates { from_ } => loro::ExportMode::Updates {
                from: Cow::Owned(from_.into()),
            },
            ExportMode::UpdatesInRange { spans } => loro::ExportMode::UpdatesInRange {
                spans: Cow::Owned(spans.into_iter().map(|s| s.into()).collect()),
            },
            ExportMode::ShallowSnapshot { frontiers } => {
                loro::ExportMode::ShallowSnapshot(Cow::Owned(frontiers.into()))
            }
            ExportMode::StateOnly { frontiers } => {
                loro::ExportMode::StateOnly(frontiers.map(|f| Cow::Owned(f.into())))
            }
            ExportMode::SnapshotAt { version } => loro::ExportMode::SnapshotAt {
                version: Cow::Owned(version.into()),
            },
        }
    }
}

impl From<loro::ChangeMeta> for ChangeMeta {
    fn from(value: loro::ChangeMeta) -> Self {
        ChangeMeta {
            lamport: value.lamport,
            id: value.id.into(),
            timestamp: value.timestamp,
            message: value.message.map(|m| m.to_string()),
            deps: value.deps.into(),
            len: value.len,
        }
    }
}

impl From<loro::ImportBlobMetadata> for ImportBlobMetadata {
    fn from(value: loro::ImportBlobMetadata) -> Self {
        Self {
            partial_start_vv: value.partial_start_vv.into(),
            partial_end_vv: value.partial_end_vv.into(),
            start_timestamp: value.start_timestamp,
            start_frontiers: value.start_frontiers.into(),
            end_timestamp: value.end_timestamp,
            change_num: value.change_num,
            mode: match value.mode {
                loro::EncodedBlobMode::Snapshot => EncodedBlobMode::Snapshot,
                loro::EncodedBlobMode::OutdatedSnapshot => EncodedBlobMode::OutdatedSnapshot,
                loro::EncodedBlobMode::ShallowSnapshot => EncodedBlobMode::ShallowSnapshot,
                loro::EncodedBlobMode::OutdatedRle => EncodedBlobMode::OutdatedRle,
                loro::EncodedBlobMode::Updates => EncodedBlobMode::Updates,
            },
        }
    }
}

impl From<loro::TreeNode> for TreeNode {
    fn from(node: loro::TreeNode) -> Self {
        Self {
            id: node.id.into(),
            parent: tree_parent_id_to_option_tree_id(node.parent),
            fractional_index: node.fractional_index.to_string(),
            index: node.index,
        }
    }
}

impl From<loro::undo::UndoOrRedo> for UndoOrRedo {
    fn from(value: loro::undo::UndoOrRedo) -> Self {
        match value {
            loro::undo::UndoOrRedo::Undo => UndoOrRedo::Undo,
            loro::undo::UndoOrRedo::Redo => UndoOrRedo::Redo,
        }
    }
}

impl From<AbsolutePosition> for loro::cursor::AbsolutePosition {
    fn from(value: AbsolutePosition) -> Self {
        Self {
            pos: value.pos,
            side: value.side.into(),
        }
    }
}

impl From<loro::cursor::AbsolutePosition> for AbsolutePosition {
    fn from(value: loro::cursor::AbsolutePosition) -> Self {
        Self {
            pos: value.pos,
            side: value.side.into(),
        }
    }
}

impl From<UndoItemMeta> for loro::undo::UndoItemMeta {
    fn from(value: UndoItemMeta) -> Self {
        Self {
            value: value.value.into(),
            cursors: value.cursors.into_iter().map(|x| x.into()).collect(),
        }
    }
}

impl From<loro::undo::UndoItemMeta> for UndoItemMeta {
    fn from(value: loro::undo::UndoItemMeta) -> Self {
        Self {
            value: value.value.into(),
            cursors: value.cursors.into_iter().map(|x| x.into()).collect(),
        }
    }
}

impl From<CursorWithPos> for loro::undo::CursorWithPos {
    fn from(value: CursorWithPos) -> Self {
        Self {
            cursor: value.cursor.into(),
            pos: value.pos.into(),
        }
    }
}

impl From<loro::undo::CursorWithPos> for CursorWithPos {
    fn from(value: loro::undo::CursorWithPos) -> Self {
        Self {
            cursor: value.cursor.into(),
            pos: value.pos.into(),
        }
    }
}

impl From<&loro::awareness::PeerInfo> for PeerInfo {
    fn from(value: &loro::awareness::PeerInfo) -> Self {
        Self {
            state: value.state.clone().into(),
            counter: value.counter,
            timestamp: value.timestamp,
        }
    }
}

impl From<ExpandType> for loro::ExpandType {
    fn from(value: ExpandType) -> Self {
        match value {
            ExpandType::Before => loro::ExpandType::Before,
            ExpandType::After => loro::ExpandType::After,
            ExpandType::Both => loro::ExpandType::Both,
            ExpandType::Null => loro::ExpandType::None,
        }
    }
}

impl From<loro::ExpandType> for ExpandType {
    fn from(value: loro::ExpandType) -> Self {
        match value {
            loro::ExpandType::Before => ExpandType::Before,
            loro::ExpandType::After => ExpandType::After,
            loro::ExpandType::Both => ExpandType::Both,
            loro::ExpandType::None => ExpandType::Null,
        }
    }
}

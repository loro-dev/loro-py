[![PyPI version](https://badge.fury.io/py/loro.svg)](https://badge.fury.io/py/loro)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

<h1 align="center">loro-py</h1>

<p align="center">
  <a aria-label="X" href="https://x.com/loro_dev" target="_blank">
    <img alt="" src="https://img.shields.io/badge/Twitter-black?style=for-the-badge&logo=Twitter">
  </a>
  <a aria-label="Discord-Link" href="https://discord.gg/tUsBSVfqzf" target="_blank">
    <img alt="" src="https://img.shields.io/badge/Discord-black?style=for-the-badge&logo=discord">
  </a>
</p>

Python bindings for [Loro CRDT](https://github.com/loro-dev/loro). If you have
any issues or suggestions, please feel free to create an issue or join our
[Discord](https://discord.gg/tUsBSVfqzf) community.

## Features

- High-performance CRDT operations with Rust implementation
- Rich data types support: Text, List, Map, Tree, Movable List, Counter
- Python-friendly API design

## Installation

```shell
pip install loro
```

## Quick Start

```python
from loro import LoroDoc

# Create a new document
doc = LoroDoc()
# Get a text container
text = doc.get_text("text")
# Insert text
text.insert(0, "Hello, Loro!")
# store the `subscription` reference to prevent garbage collection
sub = doc.subscribe_root(lambda e: print(e))
doc.commit()
```

## Development

### Prerequisites

- Python 3.9+
- Rust toolchain
- [maturin](https://github.com/PyO3/maturin)

### Setup Development Environment

1. Clone the repository

```shell
git clone https://github.com/loro-dev/loro-py
cd loro-py
```

2. Install development dependencies and run

```shell
# choose your python venv
pip install maturin
maturin develop
```

## Unreleased

- Python without a GIL (free-threaded, 3.14t and later) is supported: importing loro no longer
  enables the GIL, and threads that use different documents run at the same time. Threads that
  use one document still take turns in it. There are wheels for Linux and macOS on x86-64 and
  ARM64, and for Windows on x64.
- Python 3.8 is no longer supported. PyO3 0.30, which lets such threads run at the same time,
  needs 3.9.
- `Awareness` can be used by several threads. Small value objects such as `VersionRange` still
  raise `RuntimeError` if one thread changes them while another one uses them.
- Storing a dict that another thread changes meanwhile no longer raises a `PanicException`.
- `VersionRange.from_map()` raises a regular exception, such as `TypeError`, for wrong keys or
  values instead of a `PanicException`.
- Values can be read up to 1200 levels deep instead of 2000, or `RecursionError` is raised.
  Nested containers count too: `get_deep_value()` reads trees up to about 600 levels deep, as each
  level counts twice. Python 3.14t can crash when it frees deeper values on a thread with a small
  stack.

## 1.21.4

Uses Loro core 1.21.4.

Fixes of the core:

- Callbacks may use the document. Doing so could hang forever, also on one thread.
- Threads that share a document no longer deadlock with callbacks or read the content of an old
  version while another thread runs `diff()`, `fork_at()` or some exports.
- `undo()` and `redo()` no longer fail when another thread edits the document at the same time.
- `revert_to()` on trees no longer writes about twice as many operations each time.
- `commit()` can return before its event is delivered, if another thread is in a callback of the
  document. That thread then delivers it.
- Deleting a subtree is reported as one deletion of its root.

Changes of the binding:

- Reading child containers and dropping handles no longer slows down next to a busy Python
  thread.
- An exception raised in a callback reaches the caller as it is. It used to become a
  `pyo3_runtime.PanicException`, so Ctrl-C in a callback did not raise `KeyboardInterrupt`.
  The operation is completed and the other subscribers are called before it is raised.
  It is raised by the call that ran the callback. That is not always the call that made the
  edit: a commit inside a callback leaves its events to the call around it, and a thread can
  deliver the events of another one. If several callbacks of one call raise, the first
  exception is raised and the others go to `sys.unraisablehook`. If the call itself fails too,
  its error is at the end of the `__context__` chain of the exception.
- The error of a call is no longer replaced by a `SystemError` if the call also drops the last
  reference to a document whose callbacks then run.
- `UndoManager.set_on_push()` can be used: `UndoItemMeta`, `CursorWithPos` and
  `AbsolutePosition` are exported and have constructors, and the callback may return `None`.
- Values nested more than 1000 levels deep, such as a list that contains itself, raise
  `RecursionError`. They used to crash the process. Deeper values of other clients can be read
  up to 2000 levels.
- Slices of `LoroList` and `LoroMovableList` no longer mix versions while another thread edits
  the list.
- Assigning to an index or a slice of a list, and deleting a slice, no longer lose items when
  other threads edit the list. A value that cannot be stored no longer deletes the old one.
- Printing an event or a `DiffBatch` with a deeply nested value no longer crashes the
  process.
- Fix more deadlocks between threads and callbacks: `export_json_updates`, `create_at`,
  `get_or_create_container`, `cmp_frontiers`, `find_id_spans_between` and indexing a list kept
  the GIL while they waited for the document.
- A process forked with `os.fork()` while another thread uses Loro can use its documents. The
  fork waits up to one second for the calls of other threads, including their callbacks, and
  holds new calls back for up to two seconds. If a call or another fork hook takes longer, a
  document that is in use may still hang in the child.

## 1.21.3

Uses Loro core 1.21.3, up from 1.19.0 in the previous complete release on PyPI.

New APIs:

- `LoroDoc.import_batch_detailed()` reports what happened to each blob of a batch.
- `LoroDoc.try_delete_root_container()` raises when the deletion fails.
- `LoroDoc.from_snapshot()` creates a document from a snapshot.
- `UndoManager.pause()`, `resume()` and `is_paused()`, plus `set_max_undo_bytes()`,
  `max_undo_bytes()` and `used_bytes()`.
- `EphemeralStore.is_empty()` and `has_entries()`.

Changed behavior:

- `UndoManager.undo()` and `redo()` revert only this peer's edits that are still in
  effect, and skip steps that would change nothing. One call can remove several steps
  from the stack, and `on_pop` runs only for the step that is performed.
- `attach()`, `checkout_to_latest()` and `find_id_spans_between()` raise a regular
  Loro error instead of a Rust panic.

Packaging: each platform now ships one abi3 wheel for CPython 3.8 and later, instead
of one wheel per Python version.

## 1.19.0

Uses the published Loro core 1.19.0. Existing Python APIs and the supported wheel platform matrix are retained. The release lockfile selects `loro-internal` 1.19.1 so native 32-bit targets accept their smaller rich-text tracker layout.

## 1.18.0

Uses Loro core 1.18.0, including its import validation, undo and text correctness fixes and performance improvements. Existing Python APIs and supported platform matrix are retained.

## 1.17.1

Uses Loro core 1.17.1. Adds `LoroDoc.export_pending_updates()` to persist received
updates waiting for missing dependencies alongside a consistent snapshot. Restore
the snapshot first, then import the pending bytes. `None` means nothing is pending;
clear any previously saved pending bytes when replacing a checkpoint with `None`.
JSON export keeps returning the existing JSON string and reports history decode
failures as Python exceptions. The `state_vv` property retains its existing type.

"""Without a GIL the threads really run at the same time. With one, these still have to pass."""

import gc
import os
import subprocess
import sys
import sysconfig
import threading
import time

import pytest
from loro import (
    Awareness,
    EphemeralStore,
    ExportMode,
    LoroDoc,
    TextDelta,
    UndoManager,
    VersionRange,
)

THREADS = 6


def run(*works):
    errors, barrier = [], threading.Barrier(len(works))

    def guarded(work):
        barrier.wait()
        try:
            work()
        except BaseException as error:
            errors.append(repr(error))

    threads = [threading.Thread(target=guarded, args=(work,), daemon=True) for work in works]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(60)
        assert not thread.is_alive(), "deadlock"
    assert not errors, errors[:3]


@pytest.mark.skipif(not sysconfig.get_config_var("Py_GIL_DISABLED"), reason="has a GIL")
def test_the_import_does_not_enable_the_gil():
    code = "import sys, loro; assert not sys._is_gil_enabled()"
    # The import warns if it enables the GIL.
    subprocess.run([sys.executable, "-W", "error", "-X", "gil=0", "-c", code], check=True)
    env = {name: value for name, value in os.environ.items() if name != "PYTHON_GIL"}
    subprocess.run([sys.executable, "-W", "error", "-c", code], check=True, env=env)


def store(shared):
    values = LoroDoc().get_map("m")
    values.insert("k", shared)
    assert values.get_value()["k"]["49"] == [49, 50]


@pytest.mark.parametrize("read", [store, lambda d: TextDelta.Insert("a", d), VersionRange.from_map])
def test_a_dict_that_changes_while_it_is_read(read):
    key, pair = (int, tuple) if read == VersionRange.from_map else (str, list)
    shared, stop = {key(i): pair([i, i + 1]) for i in range(50)}, threading.Event()

    def change():
        n = 0
        while not stop.is_set():
            n += 1
            shared[key(100 + n % 100)] = pair([n, n + 1])
            shared.pop(key(100 + (n + 50) % 100), None)

    def read_often():
        try:
            for _ in range(2000):
                read(shared)
        finally:
            stop.set()

    run(change, read_often)


def test_a_version_range_of_something_else():
    for wrong in ({"a": (1, 2)}, {1: 2}):
        with pytest.raises(TypeError):
            VersionRange.from_map(wrong)


def test_awareness_is_shared():
    awareness, other = Awareness(1, 60_000), Awareness(2, 60_000)
    other.local_state = {"a": 1}
    update = other.encode_all()

    def work():
        for n in range(500):
            awareness.local_state = {"n": n}
            awareness.apply(update)
            awareness.encode_all()
            awareness.all_states
            awareness.remove_outdated()

    run(*[work] * THREADS)
    assert awareness.all_states[2].state == {"a": 1}


def test_garbage_collection_next_to_callbacks():
    """The collector stops all threads. One that waited for a document without letting Python
    know would never stop, and the callback it waits for would not go on."""
    doc, stop = LoroDoc(), threading.Event()
    text, undo = doc.get_text("t"), UndoManager(doc)
    subs = [
        doc.subscribe_root(lambda event: [text.to_string(), [{}] * 10]),
        doc.subscribe_local_update(lambda update: bool([update] * 10)),
        doc.subscribe_pre_commit(lambda payload: True),
    ]

    def edit():
        try:
            for n in range(150):
                text.insert(0, "x")
                doc.get_map("m").insert(str(n % 9), [n])
                doc.commit()
                doc.get_deep_value()
                if n % 10 == 0:
                    undo.undo()
                    doc.export(ExportMode.Snapshot())
        finally:
            finished.append(1)
            if len(finished) == 4:
                stop.set()

    finished = []

    def collect():
        while not stop.is_set():
            gc.collect()
            # Without this, Python 3.14t can keep the other threads waiting for a minute.
            time.sleep(0.0001)

    run(collect, *[edit] * 4)
    for sub in subs:
        sub.unsubscribe()
    replica = LoroDoc()
    replica.import_(doc.export(ExportMode.Snapshot()))
    assert replica.get_deep_value() == doc.get_deep_value()


def test_handles_are_dropped_in_other_threads():
    """The last handle commits, which runs the callback."""
    calls = []

    def work():
        for _ in range(200):
            doc = LoroDoc()
            doc.subscribe_root(lambda event: calls.append(1)).detach()
            handles = [doc, doc.get_text("t"), doc.get_map("m"), UndoManager(doc)]
            handles[1].insert(0, "x")
            del doc
            threads = [threading.Thread(target=handles.pop) for _ in range(len(handles))]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join()

    run(*[work] * 3)
    assert len(calls) == 600


def test_ephemeral_store_is_shared():
    store, calls = EphemeralStore(60_000), []
    sub = store.subscribe(lambda event: calls.append(len(store.keys())) or True)

    def work(i):
        for n in range(300):
            store.set(str(i), n)
            store.get_all_states()
            store.encode_all()

    run(*[lambda i=i: work(i) for i in range(THREADS)])
    sub.unsubscribe()
    assert store.get_all_states() == {str(i): 299 for i in range(THREADS)}
    assert calls

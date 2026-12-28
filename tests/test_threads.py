"""Threads that share a document with a Python callback must not deadlock.

Each case runs in its own process: a deadlock holds the GIL, so no timeout inside the
process could report it.
"""

import os
import subprocess
import sys

import pytest

RUN = """
import threading, time
from loro import *

THREADS, ROUNDS = 4, 200
doc = LoroDoc()
text = doc.get_text("text")
calls = []

def run(work):
    errors = []
    def guarded(i):
        try:
            work(i)
        except BaseException as error:
            errors.append(repr(error))
    threads = [threading.Thread(target=guarded, args=(i,)) for i in range(THREADS)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert not errors, errors[:3]

def edit(i):
    for _ in range(ROUNDS):
        text.insert(0, "x")
        doc.commit()
"""

CASES = {
    "root_subscription": """
sub = doc.subscribe_root(lambda event: calls.append(text.to_string()))
run(edit)
assert len(text) == THREADS * ROUNDS
assert calls and max(map(len, calls)) == THREADS * ROUNDS
""",
    "container_subscription": """
sub = text.subscribe(lambda event: calls.append(len(text)))
run(edit)
assert len(text) == THREADS * ROUNDS
assert calls
""",
    "local_update": """
sub = doc.subscribe_local_update(lambda update: calls.append(update) or True)
run(edit)
replica = LoroDoc()
replica.import_batch(calls)
assert replica.get_text("text").to_string() == "x" * THREADS * ROUNDS
""",
    "pre_commit": """
sub = doc.subscribe_pre_commit(lambda payload: calls.append(payload["origin"]) or True)
run(edit)
assert len(text) == THREADS * ROUNDS
assert calls
""",
    "import": """
sources = []
for i in range(THREADS):
    source = LoroDoc()
    source.peer_id = i + 1
    updates = []
    for _ in range(ROUNDS):
        before = source.oplog_vv
        source.get_text("text").insert(0, "x")
        source.commit()
        updates.append(source.export(ExportMode.Updates(before)))
    sources.append(updates)
sub = doc.subscribe_root(lambda event: calls.append(1))
run(lambda i: [doc.import_(update) for update in sources[i]])
assert len(text) == THREADS * ROUNDS
""",
    "undo": """
undo = UndoManager(doc)
undo.set_merge_interval(0)
undo.set_on_pop(lambda kind, span, meta: calls.append(1))
def work(i):
    for _ in range(ROUNDS // 4):
        text.insert(0, "x")
        doc.commit()
        undo.can_undo()
        try:
            undo.undo()
        except BaseException as error:
            # Loro 1.21.3 can fail an undo that races with another thread's edit, also
            # from Rust. The failed step is rolled back.
            assert "Index out of bound" in str(error) or "not contained" in str(error), error
run(work)
doc.commit()
replica = LoroDoc()
replica.import_(doc.export(ExportMode.Snapshot()))
assert replica.get_deep_value() == doc.get_deep_value()
""",
    "unsubscribe": """
def work(i):
    for _ in range(ROUNDS // 2):
        sub = doc.subscribe_root(lambda event: calls.append(1))
        text.insert(0, "x")
        doc.commit()
        sub.unsubscribe()
run(work)
assert len(text) == THREADS * (ROUNDS // 2)
""",
    "ephemeral_store": """
store = EphemeralStore(60_000)
sub = store.subscribe(lambda event: calls.append(store.keys()) or True)
sub2 = store.subscribe_local_updates(lambda update: calls.append(update) or True)
def work(i):
    for n in range(ROUNDS):
        store.set(str(i), n)
        store.get(str(i))
run(work)
assert store.get_all_states() == {str(i): ROUNDS - 1 for i in range(THREADS)}
""",
    "for_each": """
values = doc.get_map("map")
for n in range(20):
    values.insert(str(n), n)
sub = doc.subscribe_root(lambda event: calls.append(1))
def work(i):
    for _ in range(ROUNDS // 4):
        seen = []
        values.for_each(lambda key, value: seen.append(key))
        assert len(seen) == 20
        text.insert(0, "x")
        doc.commit()
run(work)
""",
    # While one thread is in a callback, another one makes a call that has to wait for it.
    **{
        f"{waiter}_waits_for_{holder}": f"""
undo = UndoManager(doc)
tree, values = doc.get_tree("tree"), doc.get_map("map")
text.insert(0, "a")
doc.commit()
head = doc.oplog_frontiers
entered = threading.Event()
def slow(_):
    entered.set()
    time.sleep(0.2)
    return True
if {holder!r} == "undo":
    sub, first = doc.subscribe_root(slow), undo.undo
else:
    sub, first = doc.subscribe_pre_commit(slow), {{
        "commit": lambda: (text.insert(0, "b"), doc.commit()),
        "export_json": lambda: (text.insert(0, "b"), export()),
    }}[{holder!r}]
def export():
    return doc.export_json_updates(VersionVector(), VersionVector())
second = {{
    "export_json": export,
    "create_at": lambda: tree.create_at(0),
    "get_or_create": lambda: values.get_or_create_container("k", LoroMap()),
    "insert": lambda: text.insert(0, "c"),
    "cmp_frontiers": lambda: doc.cmp_frontiers(head, head),
}}[{waiter!r}]
thread = threading.Thread(target=first)
thread.start()
entered.wait()
second()
thread.join()
"""
        for holder in ("commit", "export_json", "undo")
        for waiter in ("export_json", "create_at", "get_or_create", "insert", "cmp_frontiers")
    },
}

@pytest.mark.parametrize("name", CASES)
def test_threads_sharing_a_document_do_not_deadlock(name):
    # Switch threads often, so that threads meet inside callbacks.
    code = "import sys\nsys.setswitchinterval(1e-5)\n" + RUN + CASES[name]
    result = subprocess.run(
        [sys.executable, "-c", code], timeout=60, capture_output=True, text=True
    )
    assert result.returncode == 0, result.stderr[-2000:]


FORK = """
import os, signal, threading, time, warnings
from loro import *

warnings.simplefilter("ignore")
doc = LoroDoc()
text = doc.get_text("text")
for i in range(20_000):
    text.insert(i // 2, "x")
doc.commit()
# With any callback, on any document, calls release the GIL.
other = LoroDoc()
sub = other.subscribe_root(lambda event: None)
stop = False

def work():
    while not stop:
        # Holds the document lock most of the time.
        doc.export(ExportMode.Snapshot())
        text.insert(0, "x")

thread = threading.Thread(target=work)
thread.start()
hung = False
for _ in range(20):
    time.sleep(0.003)
    pid = os.fork()
    if pid == 0:
        text.insert(0, "x")
        doc.commit()
        os._exit(0)
    deadline = time.time() + 5
    while not os.waitpid(pid, os.WNOHANG)[0]:
        if time.time() > deadline:
            hung = True
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
            break
        time.sleep(0.001)
    if hung:
        break
stop = True
thread.join()
assert not hung
"""


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_forked_child_can_use_the_document():
    subprocess.run([sys.executable, "-c", FORK], timeout=120, check=True)

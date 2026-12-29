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
        undo.undo()
run(work)
doc.commit()
replica = LoroDoc()
replica.import_(doc.export(ExportMode.Snapshot()))
assert replica.get_deep_value() == doc.get_deep_value()
""",
    # Each document sends its edits to the other one, from a callback.
    "undo_in_mirrored_documents": """
docs = [doc, LoroDoc()]
subs = [
    a.subscribe_local_update(lambda update, b=b: b.import_(update) and True)
    for a, b in (docs, docs[::-1])
]
undos = [UndoManager(d) for d in docs]
for undo in undos:
    undo.set_merge_interval(0)
def work(i):
    d, undo = docs[i % 2], undos[i % 2]
    for n in range(ROUNDS // 4):
        d.get_text("text").insert(0, "x")
        d.commit()
        if n % 2:
            undo.undo()
run(work)
for a, b in (docs, docs[::-1]):
    a.commit()
    a.import_(b.export(ExportMode.Updates(a.oplog_vv)))
assert docs[0].get_deep_value() == docs[1].get_deep_value()
assert doc.oplog_vv == docs[1].oplog_vv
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
errors = []
def guarded():
    try:
        first()
    except BaseException as error:
        errors.append(repr(error))
thread = threading.Thread(target=guarded)
thread.start()
assert entered.wait(10), errors
second()
thread.join()
assert not errors, errors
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
warnings.simplefilter("ignore")

def fork(child):
    # Fork, and check that `child` succeeds in the new process.
    pid = os.fork()
    if pid == 0:
        signal.alarm(5)
        try:
            child()
        except BaseException as error:
            print("child:", repr(error), file=__import__("sys").stderr, flush=True)
            os._exit(1)
        os._exit(0)
    _, status = os.waitpid(pid, 0)
    if status:
        errors.append(f"exit status {status} of the child")

# Python only prints what a thread or a fork hook raises, so it is collected here.
errors = []

def start(work):
    def guarded():
        try:
            work()
        except BaseException as error:
            errors.append(repr(error))
    thread = threading.Thread(target=guarded)
    thread.start()
    return thread

"""

FORK_DOC = """
from loro import *
doc = LoroDoc()
text = doc.get_text("text")

def edit():
    length = len(text)
    text.insert(0, "x")
    doc.commit()
    assert len(text) == length + 1
"""

FORK_CASES = {
    "during_a_call": FORK_DOC
    + """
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

thread = start(work)
try:
    for _ in range(20):
        time.sleep(0.003)
        fork(edit)
finally:
    stop = True
    thread.join()
""",
    **{
        f"during_{subscribe}": FORK_DOC
        + f"""
entered = threading.Event()
def callback(event):
    entered.set()
    time.sleep(0.2)
    return True
sub = doc.{subscribe}(callback)
thread = start(edit)
assert entered.wait(10)
fork(edit)
thread.join()
"""
        for subscribe in ("subscribe_pre_commit", "subscribe_root", "subscribe_local_update")
    },
    "inside_a_callback": FORK_DOC
    + """
def callback(event):
    if os.getpid() == parent:
        fork(lambda: LoroDoc().get_text("t").insert(0, "x"))
parent = os.getpid()
sub = doc.subscribe_root(callback)
edit()
fork(edit)
""",
    # Hooks run in reverse order, so this one runs while loro already waits for the fork.
    "with_a_hook_that_waits_for_a_thread": """
lock = threading.Lock()
forking, locked = threading.Event(), threading.Event()
def before():
    forking.set()
    assert locked.wait(10)
    lock.acquire()
os.register_at_fork(before=before, after_in_parent=lock.release, after_in_child=lock.release)
"""
    + FORK_DOC
    + """
sub = doc.subscribe_root(lambda event: None)
def work():
    forking.wait()
    with lock:
        locked.set()
        # They are held back together, not each on its own.
        for _ in range(5):
            edit()
thread = start(work)
begin = time.time()
fork(lambda: None)
assert time.time() - begin < 4
thread.join()
assert len(text) == 5
""",
    "with_a_hook_that_imports_loro": """
os.register_at_fork(before=lambda: __import__("loro"))
fork(lambda: None)
"""
    + FORK_DOC
    + """
sub = doc.subscribe_root(lambda event: None)
begin = time.time()
for _ in range(10):
    edit()
fork(edit)
assert time.time() - begin < 5
""",
    "with_a_hook_that_forks": """
nested = False
def before():
    global nested
    if not nested:
        nested = True
        fork(lambda: None)
# Before loro, so that it runs while loro is in the outer fork.
os.register_at_fork(before=before)
"""
    + FORK_DOC
    + """
sub = doc.subscribe_root(lambda event: None)
fork(edit)
begin = time.time()
for _ in range(10):
    edit()
assert time.time() - begin < 5
""",
}


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
@pytest.mark.parametrize("name", FORK_CASES)
def test_fork(name):
    result = subprocess.run(
        [sys.executable, "-c", FORK + FORK_CASES[name] + "\nassert not errors, errors\n"],
        timeout=60,
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stderr[-2000:]

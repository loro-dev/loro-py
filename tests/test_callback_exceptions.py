import signal
import subprocess
import sys
import threading

import pytest
from loro import (
    ID,
    AbsolutePosition,
    CursorWithPos,
    EphemeralStore,
    ExportMode,
    LoroDoc,
    LoroMap,
    Side,
    UndoItemMeta,
    UndoManager,
)


class Boom(Exception):
    pass


def boom(*_args):
    raise Boom("from the callback")


def new_doc():
    doc = LoroDoc()
    doc.peer_id = 1
    doc.get_text("t").insert(0, "a")
    doc.get_map("m").insert("k", 1)
    for name in ("l", "ml"):
        container = doc.get_list(name) if name == "l" else doc.get_movable_list(name)
        container.push(1)
        container.push(2)
    doc.commit()
    return doc


def edit(doc):
    doc.get_text("t").insert(0, "b")
    doc.commit()


def set_peer(doc):
    doc.peer_id = 9


def first_commit_of_a_peer(doc):
    doc.peer_id = 5
    edit(doc)


def set_map(doc):
    doc.get_map("m").insert("k", 2)
    doc.commit()


@pytest.mark.parametrize(
    "subscribe, act",
    [
        (lambda doc: doc.subscribe_root(boom), edit),
        (lambda doc: doc.get_text("t").subscribe(boom), edit),
        (lambda doc: doc.subscribe(doc.get_text("t").id, boom), edit),
        (lambda doc: doc.subscribe_local_update(boom), edit),
        (lambda doc: doc.subscribe_pre_commit(boom), edit),
        (lambda doc: doc.subscribe_peer_id_change(boom), set_peer),
        (lambda doc: doc.subscribe_first_commit_from_peer(boom), first_commit_of_a_peer),
        (lambda doc: doc.subscribe_jsonpath("$.m.k", boom), set_map),
    ],
)
def test_the_caller_gets_the_exception_of_a_subscriber(subscribe, act):
    doc = new_doc()
    seen = []
    subscription = subscribe(doc)
    other = doc.subscribe_root(seen.append)
    with pytest.raises(Boom, match="from the callback"):
        act(doc)
    # The commit is done, and nothing is left over for the next call.
    subscription.unsubscribe()
    edit(doc)
    assert doc.get_text("t").to_string().startswith("b")
    assert seen
    replica = LoroDoc()
    replica.import_(doc.export(ExportMode.Snapshot()))
    assert replica.get_deep_value() == doc.get_deep_value()
    other.unsubscribe()


def test_the_operation_completes_before_the_exception_is_raised():
    doc = new_doc()
    other = LoroDoc()
    other.get_text("t").insert(0, "x")
    other.commit()
    subscription = doc.subscribe_root(boom)
    with pytest.raises(Boom):
        doc.import_(other.export(ExportMode.Snapshot()))
    assert "x" in doc.get_text("t").to_string()
    subscription.unsubscribe()


def test_for_each_and_travel_stop_at_an_exception():
    doc = new_doc()
    calls = []

    def fail(*args):
        calls.append(args)
        raise Boom()

    for run in (
        lambda: doc.get_list("l").for_each(fail),
        lambda: doc.get_movable_list("ml").for_each(fail),
        lambda: doc.get_map("m").for_each(fail),
        lambda: doc.travel_change_ancestors([ID(1, 0)], fail),
    ):
        calls.clear()
        with pytest.raises(Boom):
            run()
        assert len(calls) == 1


@pytest.mark.parametrize("listener", ["set_on_push", "set_on_pop"])
def test_undo_listeners(listener):
    doc = new_doc()
    undo = UndoManager(doc)
    edit(doc)
    getattr(undo, listener)(boom)
    # The undo pops the edit and pushes the step for the redo.
    with pytest.raises(Boom):
        undo.undo()
    assert doc.get_text("t").to_string() == "a"


@pytest.mark.parametrize("subscribe", ["subscribe", "subscribe_local_updates"])
def test_ephemeral_store(subscribe):
    store = EphemeralStore(1000)
    subscription = getattr(store, subscribe)(boom)
    with pytest.raises(Boom):
        store.set("k", 1)
    assert store.get("k") == 1
    del subscription


def test_an_error_of_the_call_is_the_context_of_the_exception():
    doc = new_doc()
    doc.subscribe_root(boom).detach()
    doc.get_text("t").insert(0, "b")
    with pytest.raises(Boom) as raised:  # The import commits the edit first.
        doc.import_(b"bad")
    assert "Decode" in str(raised.value.__context__)


def test_the_error_of_the_call_is_added_to_an_exception_chain():
    doc = new_doc()

    def callback(_event):
        try:
            raise KeyError("first")
        except KeyError as error:
            raise Boom("second") from error

    subscription = doc.subscribe_root(callback)
    doc.get_text("t").insert(0, "a")
    with pytest.raises(Boom, match="second") as raised:
        doc.import_(b"bad")
    first = raised.value.__context__
    assert raised.value.__cause__ is first and isinstance(first, KeyError)
    assert "Decode" in str(first.__context__)
    subscription.unsubscribe()


def test_a_nested_call_raises_in_the_callback_that_made_it():
    doc = new_doc()
    other = new_doc()
    caught = []
    inner = other.subscribe_root(boom)

    def callback(_event):
        try:
            edit(other)
        except Boom as error:
            caught.append(error)

    outer = doc.subscribe_root(callback)
    edit(doc)
    assert len(caught) == 1

    # What the outer callback raises after it still reaches its own caller.
    def callback_that_raises(event):
        callback(event)
        raise KeyError("outer")

    outer_that_raises = doc.subscribe_root(callback_that_raises)
    with pytest.raises(KeyError, match="outer"):
        edit(doc)
    assert len(caught) == 3
    del inner, outer, outer_that_raises


def test_a_result_of_the_wrong_type_is_a_type_error():
    doc = new_doc()
    subscription = doc.subscribe_local_update(lambda _bytes: "yes")
    with pytest.raises(TypeError):
        edit(doc)
    subscription.unsubscribe()


@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="needs setitimer")
def test_ctrl_c_in_a_callback_is_a_keyboard_interrupt():
    script = """
import signal, time
from loro import LoroDoc
doc = LoroDoc()
sub = doc.subscribe_root(lambda _: time.sleep(5))
signal.signal(signal.SIGALRM, signal.default_int_handler)
signal.setitimer(signal.ITIMER_REAL, 0.2)
doc.get_text("t").insert(0, "a")
try:
    doc.commit()
except KeyboardInterrupt:
    print("interrupted")
"""
    result = subprocess.run(
        [sys.executable, "-c", script], stdout=subprocess.PIPE, timeout=30
    )
    assert result.returncode == 0
    assert result.stdout.strip() == b"interrupted"


def test_on_push_metadata_reaches_on_pop():
    doc = new_doc()
    text = doc.get_text("t")
    undo = UndoManager(doc)
    position = AbsolutePosition(0, Side.Left)

    def on_push(_kind, _span, _event):
        cursor = text.get_cursor(0, Side.Left)
        return UndoItemMeta({"n": 1}, [CursorWithPos(cursor, position)])

    popped = []
    undo.set_on_push(on_push)
    undo.set_on_pop(lambda _kind, _span, meta: popped.append(meta))
    edit(doc)
    assert undo.top_undo_value() == {"n": 1}
    undo.undo()
    assert popped[0].value == {"n": 1}
    assert popped[0].cursors[0].pos.pos == 0

    undo.set_on_push(lambda *_args: None)
    edit(doc)
    assert undo.top_undo_value() is None
    assert undo.undo()


def test_a_value_that_contains_itself_is_an_error():
    # In a subprocess: it used to crash.
    script = """
import threading
from loro import LoroDoc
def nest(depth):
    value = 1
    for i in range(depth):
        value = [value] if i % 2 else {"k": value}
    return value
def check():
    m = LoroDoc().get_map("m")
    a = []; a.append(a)
    d = {}; d["k"] = [d]
    for value in (a, d, nest(1001)):
        try:
            m.insert("k", value)
        except RecursionError:
            pass
        else:
            raise SystemExit("no error")
    m.insert("k", nest(1000))
    value = m.get("k").value
    for i in reversed(range(1000)):
        value = value[0] if i % 2 else value["k"]
    assert value == 1
    print("ok", flush=True)
check()
threading.stack_size(512 * 1024)  # like macOS
t = threading.Thread(target=check); t.start(); t.join()
"""
    result = subprocess.run(
        [sys.executable, "-c", script], stdout=subprocess.PIPE, timeout=60
    )
    assert result.returncode == 0
    assert result.stdout.split() == [b"ok", b"ok"]


# An update that sets the key "k" of the map "m" to a dict nested 2000 levels deep, written by a
# client without a limit.
DEEP_UPDATE = "eNrtysEJgEAQQ9FkXUUQxEq0MJUFW7EOy7ALC/BsBS7iwbvXHx5kGDKlJemTYz9XxW2QZXf2+36PMpdVOeYO0aNntY7BejQhz66+tgAAAAAAAAAAwE+Fb6gzTmI="


def test_a_deep_value_of_another_client():
    # In a subprocess: freeing a dict that is too deep ends the process.
    script = """
import base64, sys, threading, zlib
from loro import LoroDoc, LoroMap
def is_too_deep(read):
    try:
        read()
    except RecursionError:
        return True
    return False
def nested(containers):
    # The value of the document has a level for itself, one for each map and 1000 for the dict.
    doc = LoroDoc()
    m = doc.get_map("m")
    for _ in range(containers - 1):
        m = m.insert_container("k", LoroMap())
    value = 1
    for _ in range(1000):
        value = {"k": value}
    m.insert("k", value)
    return doc
def check():
    doc = LoroDoc()
    doc.import_(zlib.decompress(base64.b64decode(sys.argv[1])))
    m = doc.get_map("m")
    reads = [lambda: m.get("k").value, m.get_value]
    reads += [nested(199).get_deep_value, nested(200).get_deep_value]
    print(*map(is_too_deep, reads), flush=True)
threading.stack_size(512 * 1024)  # like macOS
t = threading.Thread(target=check); t.start(); t.join()
"""
    result = subprocess.run(
        [sys.executable, "-c", script, DEEP_UPDATE], stdout=subprocess.PIPE, timeout=60
    )
    assert result.returncode == 0
    assert result.stdout.split() == [b"True", b"True", b"False", b"True"]


@pytest.mark.parametrize("last", ["doc", "container", "undo", "diff"])
def test_an_exception_while_the_last_handle_is_dropped(last, monkeypatch):
    printed = []
    monkeypatch.setattr(sys, "unraisablehook", lambda e: printed.append(e.exc_type))

    def fail(_):
        raise ValueError("from the dropped document")

    def drop_another_document(_):
        doc = LoroDoc()
        empty = doc.state_frontiers
        doc.get_list("l").push_container(LoroMap())
        doc.commit()
        handles = {
            "doc": doc,
            "container": doc.get_text("t"),
            "undo": UndoManager(doc),
            "diff": doc.diff(empty, doc.state_frontiers),
        }
        doc.subscribe_root(fail).detach()
        handles["container"].insert(0, "a")
        handle = handles[last]
        del doc, handles
        del handle

    doc = LoroDoc()
    sub = doc.subscribe_root(drop_another_document)
    doc.get_text("t").insert(0, "a")
    doc.commit()  # Does not raise: the exception is not from a callback of this document.
    assert printed == [ValueError]
    sub.unsubscribe()


def test_the_error_of_a_call_that_drops_the_last_handle():
    lengths = []

    def last_text():
        doc = LoroDoc()
        doc.subscribe_root(lambda event: lengths.append(len(str(event)))).detach()
        text = doc.get_text("t")
        text.insert(0, "abc")
        return text

    # The temporary text is dropped while the exception is on its way.
    with pytest.raises(BaseException, match="out of bound"):
        last_text().insert(100, "x")
    assert len(lengths) == 1 and lengths[0] > 0


def test_the_exception_goes_to_the_thread_that_ran_the_callback():
    doc = new_doc()
    ran, raised, errors = [], [], []

    def fail(_event):
        error = Boom()
        ran.append((threading.get_ident(), error))
        raise error

    subscription = doc.subscribe_root(fail)

    def work():
        for _ in range(100):
            doc.get_text("t").insert(0, "x")
            try:
                doc.commit()
            except Boom as error:
                raised.append((threading.get_ident(), error))
            except BaseException as error:
                errors.append(error)

    threads = [threading.Thread(target=work) for _ in range(4)]
    hook, printed = sys.unraisablehook, []
    sys.unraisablehook = lambda e: printed.append((threading.get_ident(), e.exc_value))
    try:
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
    finally:
        sys.unraisablehook = hook
    assert not errors
    # A commit can run the callback for the events of other threads too. It raises the first
    # exception and prints the others.
    assert raised
    assert sorted((t, id(e)) for t, e in raised + printed) == sorted(
        (t, id(e)) for t, e in ran
    )
    subscription.unsubscribe()
    edit(doc)

import base64
import re
import subprocess
import sys
import sysconfig
import threading
import time
import zlib
from collections.abc import Mapping

import pytest
from loro import LoroDoc, LoroList, LoroMap, LoroMovableList

# Updates that push a list nested this deep to the list "l", written by a client without a limit.
DEEP_LISTS = {
    1000: "eNrLyS/KZ0AC7257yTOw9AowMDIwMgowMkKFoQxWIMXIwMbIAuIzMeYw8DGyMDEygBE3E1DwCj874ygchaNwFI7CUTgKhz5kZgQAsoglhA==",
    2001: "eNrtyMEJgDAQRNGZGPUgiB0E+xMD2pOF2IitGCUHS/Dw9y3M7ix5y/rMua+z4pVk2ZNd63q0JazO8fmDF42OwXp3CKU8Um8AAAAAAPAHjW8Ri0Sh",
}


def test_pop_keeps_a_value_that_it_cannot_return():
    doc = LoroDoc()
    doc.import_(zlib.decompress(base64.b64decode(DEEP_LISTS[2001])))
    items = doc.get_list("l")
    with pytest.raises(RecursionError):
        items.pop()
    assert len(items) == 1
    items.push(1)
    assert items.pop() == 1


def test_a_mapping_can_reuse_an_object_for_its_values():
    class Rows(Mapping):
        row = [None]

        def __len__(self):
            return 2

        def __iter__(self):
            return iter(("a", "b"))

        def __getitem__(self, key):
            self.row[0] = key
            return self.row

    m = LoroDoc().get_map("m")
    m.insert("k", Rows())
    assert m.get("k").value == {"a": ["a"], "b": ["b"]}


def test_printing_an_event_with_a_deep_value():
    # In a subprocess: it used to crash.
    script = """
import base64, sys, threading, zlib
from loro import LoroDoc, VersionVector
printed = []
def check():
    doc = LoroDoc()
    sub = doc.subscribe_root(lambda e: printed.extend([str(e), str(e.events[0].diff.diff[0])]))
    empty = doc.state_frontiers
    doc.import_(zlib.decompress(base64.b64decode(sys.argv[1])))
    printed.append(str(doc.diff(empty, doc.state_frontiers)))
threading.stack_size(512 * 1024)  # like macOS
t = threading.Thread(target=check); t.start(); t.join()
assert len(printed) == 3 and all(".." in text for text in printed), printed
print("ok")
"""
    result = subprocess.run(
        [sys.executable, "-c", script, DEEP_LISTS[1000]],
        stdout=subprocess.PIPE,
        timeout=60,
    )
    assert result.returncode == 0
    assert result.stdout.split() == [b"ok"]


KINDS = pytest.mark.parametrize("kind", ["list", "movable_list"])


def run_during_a_callback(doc, *targets):
    """Run each target in a thread. Calls let other threads run while a callback is running."""
    entered, stop, errors = threading.Event(), threading.Event(), []
    subscription = doc.subscribe_root(lambda _: (entered.set(), stop.wait(60)))

    def run(target):
        try:
            target()
        except BaseException as error:
            errors.append(error)

    threads = [threading.Thread(target=run, args=(target,)) for target in targets]
    interval = sys.getswitchinterval()
    sys.setswitchinterval(1e-5)
    try:
        committer = threading.Thread(target=doc.commit)
        committer.start()
        assert entered.wait(60)
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(60)
            assert not thread.is_alive()
    finally:
        stop.set()
        sys.setswitchinterval(interval)
    committer.join()
    subscription.unsubscribe()
    assert not errors, errors


@KINDS
def test_a_slice_does_not_mix_versions(kind):
    size = 2000
    doc = LoroDoc()
    items = getattr(doc, "get_" + kind)("l")
    for i in range(size):
        items.push(i)
    done, inserted = threading.Event(), []

    def insert():
        while not done.is_set():
            items.insert(0, size + len(inserted))
            items.delete(len(items) - 1, 1)
            inserted.append(1)

    def read():
        try:
            while len(inserted) < 1000:
                values = [v.value for v in items[:]]
                assert len(set(values)) == len(values) and len(values) in (size, size + 1)
        finally:
            done.set()

    run_during_a_callback(doc, insert, read)


@KINDS
def test_a_slice_does_not_mix_versions_that_are_checked_out(kind):
    size = 2000  # a read takes longer than two checkouts
    doc = LoroDoc()
    items = getattr(doc, "get_" + kind)("l")
    for i in range(size):
        items.push(i)
    doc.commit()
    old = doc.state_frontiers
    items.insert(0, -1)
    items.delete(size, 1)
    doc.commit()
    new = doc.state_frontiers
    done, checkouts = threading.Event(), []

    def checkout():
        while not done.is_set():
            doc.checkout(old)
            doc.checkout(new)
            checkouts.append(1)

    def read():
        try:
            while len(checkouts) < 300:
                values = [v.value for v in items[:]]
                assert values in (list(range(size)), list(range(-1, size - 1)))
        finally:
            done.set()

    run_during_a_callback(busy_doc(), checkout, read)


def set_first(items, value):
    items[0] = value


def set_first_slice(items, value):
    items[:1] = [value]


def set_first_extended_slice(items, value):
    items[:1:2] = [value]


ASSIGNMENTS = pytest.mark.parametrize(
    "assign", [set_first, set_first_slice, set_first_extended_slice]
)


@KINDS
@ASSIGNMENTS
def test_threads_that_assign_the_same_item_keep_the_others(kind, assign):
    doc = LoroDoc()
    items = getattr(doc, "get_" + kind)("l")
    items.push("first")
    items.push("keep")

    def write():
        for i in range(2000):
            assign(items, i)

    run_during_a_callback(doc, write, write)
    assert items.get_value() == [1999, "keep"]


@KINDS
@ASSIGNMENTS
@pytest.mark.parametrize("nested", [False, True])
def test_a_rejected_value_does_not_delete_the_old_one(kind, assign, nested):
    doc = LoroDoc()
    items = getattr(doc, "get_" + kind)("l")
    items.push(1)
    items.push(2)
    container = doc.get_map("m").id
    with pytest.raises(BaseException, match="[Cc]ontainer"):
        assign(items, [{"k": container}] if nested else container)
    assert items.get_value() == [1, 2]


def delete_first_slice(items, _value):
    del items[:1]


def set_empty_slice(items, _value):
    items[:0] = []


@KINDS
@pytest.mark.parametrize("edit", [set_first, set_first_slice, delete_first_slice, set_empty_slice])
def test_an_edit_that_is_not_allowed_fails_the_same_way_next_to_other_threads(kind, edit):
    def check(case):
        doc = LoroDoc()
        new = {"list": LoroList, "movable_list": LoroMovableList}[kind]
        items = doc.get_map("m").insert_container("l", new())
        items.push(1)
        doc.commit()
        errors = []

        def attempt(*_args):
            try:
                edit(items, 2)
            except BaseException as error:
                errors.append((type(error), str(error)))
            return True

        if case == "deleted":
            doc.get_map("m").delete("l")
            attempt()
        elif case == "detached":
            doc.detach()
            attempt()
        else:
            subscription = doc.subscribe_pre_commit(attempt)
            doc.get_map("m").insert("k", 1)
            doc.commit()
            subscription.unsubscribe()
        if case == "deleted" and edit is set_empty_slice:
            # It changes nothing, so it does not notice.
            assert not errors
            return None
        assert len(errors) == 1 and "Panic" not in errors[0][0].__name__, (case, errors)
        return errors[0][0], re.sub(r"\d{5,}", "", errors[0][1])

    cases = ["deleted", "detached", "pre_commit"]
    alone, contended = [check(case) for case in cases], []
    run_during_a_callback(busy_doc(), lambda: contended.extend(check(case) for case in cases))
    assert contended == alone


@KINDS
@pytest.mark.parametrize("without_doc", [False, True])
def test_slices_are_edited_like_those_of_a_python_list(kind, without_doc):
    slices = [slice(a, b, c) for a in (None, 0, 2, -2) for b in (None, 1, 4, -1) for c in (None, 2, -1, -2)]

    def lists():
        new = {"list": LoroList, "movable_list": LoroMovableList}[kind]
        items = new() if without_doc else getattr(LoroDoc(), "get_" + kind)("l")
        for i in range(6):
            items.push(i)
        return items, list(range(6))

    def check():
        for s in slices:
            items, expected = lists()
            assert [v.value for v in items[s]] == expected[s]
            del items[s], expected[s]
            assert items.get_value() == expected, s
            items, expected = lists()
            values = [10 + i for i in range(len(expected[s]))]
            items[s] = values
            expected[s] = values
            assert items.get_value() == expected, s
        items, expected = lists()
        items[1:3] = expected[1:3] = [7, 8, 9]
        assert items.get_value() == expected

    check()
    # Again in the way that is used while another thread is in a call.
    run_during_a_callback(busy_doc(), check)


def busy_doc():
    doc = LoroDoc()
    doc.get_text("t").insert(0, "a")
    return doc


@KINDS
def test_the_index_of_a_slice_is_asked_for_once(kind):
    items = getattr(LoroDoc(), "get_" + kind)("l")
    items.push(1)
    calls = []

    class Start:
        def __index__(self):
            calls.append(1)
            items.push(2)
            return 0

    assert [v.value for v in items[Start():]] == [1, 2]
    assert len(calls) == 1


@pytest.mark.parametrize("new", [LoroList, LoroMovableList])
def test_a_slice_of_a_list_without_a_document(new):
    items = new()
    for i in range(5):
        items.push(i)
    for s in (slice(None), slice(1, 3), slice(None, None, -2), slice(4, 1), slice(-2, None)):
        assert [v.value for v in items[s]] == list(range(5))[s]


@pytest.mark.skipif(sysconfig.get_config_var("Py_GIL_DISABLED") == 1, reason="no GIL to keep")
def test_dropping_a_handle_keeps_the_gil():
    """Unless it is the last one of its document: getting the GIL back from a busy thread takes
    a whole switch interval."""
    doc = LoroDoc()
    items = doc.get_list("l")
    items.push_container(LoroMap())
    doc.commit()
    subscription = doc.subscribe_root(lambda _: None)
    stop, turns = False, 0

    def work():
        nonlocal turns
        while not stop:
            turns += 1
            time.sleep(0)

    thread = threading.Thread(target=work)
    interval = sys.getswitchinterval()
    # From now on the thread runs only when this one releases the GIL.
    sys.setswitchinterval(100)
    thread.start()
    try:
        before = turns
        for _ in range(5000):
            items.get(0)
        during = turns - before
    finally:
        stop = True
        sys.setswitchinterval(interval)
        thread.join()
    subscription.unsubscribe()
    assert during == 0

import base64
import subprocess
import sys
import threading
import zlib
from collections.abc import Mapping

import pytest
from loro import LoroDoc, LoroList, LoroMovableList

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


@pytest.mark.parametrize("kind", ["list", "movable_list"])
def test_a_slice_does_not_mix_versions(kind):
    doc = LoroDoc()
    items = getattr(doc, "get_" + kind)("l")
    for i in range(300):
        items.push(i)
    stop, errors = threading.Event(), []
    # Reads let other threads run while a callback is running.
    entered = threading.Event()
    subscription = doc.subscribe_root(lambda _: (entered.set(), stop.wait(60)))

    def insert():
        n = 300
        while not stop.is_set():
            items.insert(0, n)
            items.delete(len(items) - 1, 1)
            n += 1

    def read():
        try:
            for _ in range(100):
                values = [v.value for v in items[:]]
                assert len(set(values)) == len(values) and len(values) in (300, 301)
        except BaseException as error:
            errors.append(error)
        stop.set()

    threads = [threading.Thread(target=target) for target in (insert, read)]
    interval = sys.getswitchinterval()
    sys.setswitchinterval(1e-5)
    try:
        committer = threading.Thread(target=doc.commit)
        committer.start()
        entered.wait()
        for thread in threads:
            thread.start()
        for thread in [*threads, committer]:
            thread.join()
    finally:
        sys.setswitchinterval(interval)
    assert not errors
    subscription.unsubscribe()


@pytest.mark.parametrize("new", [LoroList, LoroMovableList])
def test_a_slice_of_a_list_without_a_document(new):
    items = new()
    for i in range(5):
        items.push(i)
    for s in (slice(None), slice(1, 3), slice(None, None, -2), slice(4, 1), slice(-2, None)):
        assert [v.value for v in items[s]] == list(range(5))[s]

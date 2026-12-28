import pytest

from loro import (
    ID,
    ContainerID,
    ContainerType,
    EphemeralStore,
    ExportMode,
    Frontiers,
    ImportBlobOutcome,
    LoroDoc,
    UndoManager,
)


def update_of(peer, content):
    doc = LoroDoc()
    doc.peer_id = peer
    doc.get_text("text").insert(0, content)
    return doc.export(ExportMode.Snapshot())


def test_import_batch_detailed_reports_each_blob():
    doc = LoroDoc()
    detail = doc.import_batch_detailed([update_of(1, "A"), b"not an update"])

    imported, failed = detail.blobs
    assert isinstance(imported, ImportBlobOutcome.Imported)
    assert imported.status.success.get(1) == (0, 1)
    assert isinstance(failed, ImportBlobOutcome.Failed)
    assert failed.error
    assert detail.status.success.get(1) == (0, 1)
    assert detail.status.pending is None
    assert detail.rollback_error is None
    assert doc.get_text("text").to_string() == "A"


def test_import_batch_detailed_reports_pending_changes():
    source = LoroDoc()
    source.peer_id = 1
    source.get_text("text").insert(0, "A")
    source.commit()
    base = source.oplog_vv
    source.get_text("text").insert(1, "B")
    later = source.export(ExportMode.Updates(base))

    detail = LoroDoc().import_batch_detailed([later])

    assert detail.blobs[0].status.pending.get(1) == (1, 2)
    assert detail.status.pending.get(1) == (1, 2)


def test_from_snapshot_restores_an_editable_document():
    doc = LoroDoc.from_snapshot(update_of(1, "hello"))
    doc.get_text("text").insert(5, "!")
    assert doc.get_text("text").to_string() == "hello!"


def test_try_delete_root_container_clears_the_root():
    doc = LoroDoc()
    doc.get_map("map").insert("key", 1)
    doc.commit()
    doc.try_delete_root_container(ContainerID.Root("map", ContainerType.Map()))
    assert doc.get_deep_value() == {}


def test_try_delete_root_container_raises_for_a_nested_container():
    doc = LoroDoc()
    nested = doc.get_map("map").ensure_mergeable_text("text")
    regular = doc.get_list("list").insert_container(0, type(nested)())
    regular.insert(0, "kept")
    doc.commit()

    # The lenient call ignores a container that is not a root.
    doc.delete_root_container(regular.id)
    with pytest.raises(BaseException):
        doc.try_delete_root_container(regular.id)
    assert regular.to_string() == "kept"


def test_unknown_version_raises_an_error_instead_of_a_rust_panic():
    doc = LoroDoc()
    doc.get_text("text").insert(0, "A")
    doc.commit()
    unknown = Frontiers.from_id(ID(99, 5))

    with pytest.raises(BaseException) as error:
        doc.find_id_spans_between(doc.oplog_frontiers, unknown)
    assert type(error.value).__name__ != "PanicException"
    assert doc.get_text("text").to_string() == "A"


def test_attach_and_checkout_to_latest_return_to_the_latest_version():
    doc = LoroDoc()
    doc.get_text("text").insert(0, "A")
    doc.commit()
    for reattach in (doc.attach, doc.checkout_to_latest):
        doc.checkout(Frontiers())
        assert doc.get_text("text").to_string() == ""
        reattach()
        assert not doc.is_detached()
        assert doc.get_text("text").to_string() == "A"


def test_undo_manager_ignores_edits_while_paused():
    doc = LoroDoc()
    undo = UndoManager(doc)
    undo.set_merge_interval(0)
    text = doc.get_text("text")
    text.insert(0, "A")
    doc.commit()

    undo.pause()
    assert undo.is_paused()
    text.insert(1, "B")
    doc.commit()
    undo.resume()
    assert not undo.is_paused()

    assert undo.undo_count() == 1
    assert undo.undo()
    assert text.to_string() == "B"


def test_undo_manager_byte_limit_drops_old_steps():
    doc = LoroDoc()
    undo = UndoManager(doc)
    undo.set_merge_interval(0)
    for _ in range(5):
        doc.get_text("text").insert(0, "x" * 100)
        doc.commit()
    before = undo.used_bytes()
    assert undo.undo_count() == 5

    undo.set_max_undo_bytes(before // 2)

    assert undo.max_undo_bytes() == before // 2
    assert undo.used_bytes() <= before // 2
    assert undo.undo_count() < 5


def test_ephemeral_store_tells_live_entries_from_tombstones():
    store = EphemeralStore(60_000)
    assert store.is_empty() and not store.has_entries()
    store.set("cursor", 1)
    assert not store.is_empty() and store.has_entries()
    store.delete("cursor")
    assert store.is_empty() and store.has_entries()

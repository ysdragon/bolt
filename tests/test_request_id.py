"""Request-id defaults: cheap hex counter, UUID opt-in (perf follow-up to the
wrk benchmark — UUIDv4 cost 262ns/req vs 29ns for the hex counter)."""
import re

from conftest import unwrap


def test_default_id_is_hex_counter_and_matches_header(client):
    r = client.get("/id")
    assert r.status_code == 200
    header_id = r.headers.get("x-request-id")
    assert header_id is not None
    assert re.fullmatch(r"[0-9a-f]{12}-[0-9a-f]+", header_id), header_id
    assert unwrap(r.json())["id"] == header_id


def test_default_ids_share_process_tag(client):
    tags = [r.headers["x-request-id"].split("-", 1)[0] for r in (client.get("/id") for _ in range(3))]
    assert len(set(tags)) == 1, tags


def test_default_ids_are_unique_and_monotonic(client):
    ids = []
    for _ in range(3):
        r = client.get("/id")
        ids.append(int(r.headers["x-request-id"].split("-", 1)[1], 16))
    assert ids[0] < ids[1] < ids[2], ids

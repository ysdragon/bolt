"""requestIdUuid() opt-in restores globally-unique UUIDv4 request ids."""
import re

from conftest import unwrap

UUID_RE = re.compile(
    r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}"
)


def test_uuid_mode_header_and_body(client):
    r = client.get("/id")
    assert r.status_code == 200
    header_id = r.headers.get("x-request-id")
    assert header_id and UUID_RE.fullmatch(header_id), header_id
    assert unwrap(r.json())["id"] == header_id


def test_uuid_mode_ids_unique(client):
    a = client.get("/id").headers["x-request-id"]
    b = client.get("/id").headers["x-request-id"]
    assert a != b

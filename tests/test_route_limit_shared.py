"""Regression: a named handler reused by several routes must be limited on
every route, not only the first one in registration order."""

import pytest


@pytest.mark.parametrize("path", ["/a", "/b"])
def test_shared_handler_is_rate_limited_on_every_route(client, path):
    assert client.get(path).status_code == 200
    assert client.get(path).status_code == 429

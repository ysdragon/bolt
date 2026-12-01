"""Regression: docs UI + spec enforce IP allow/deny."""


def test_docs_redirect_blocked(client):
    assert client.get("/docs", follow_redirects=False).status_code == 403


def test_docs_ui_assets_blocked(client):
    # Pre-fix the SwaggerUi service served /docs/ regardless of the blacklist.
    assert client.get("/docs/").status_code == 403
    assert client.get("/docs/index.html").status_code == 403


def test_openapi_spec_blocked(client):
    assert client.get("/openapi.json").status_code == 403

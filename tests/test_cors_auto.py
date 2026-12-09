"""Regression: corsOrigin() auto-enables CORS."""


def test_cors_origin_auto_enables(client):
    r = client.get("/cors-probe", headers={"Origin": "https://app.example"})
    assert r.status_code == 200
    assert r.headers.get("access-control-allow-origin") == "https://app.example"


def test_cors_origin_mismatch_not_allowed(client):
    r = client.get("/cors-probe", headers={"Origin": "https://evil.example"})
    assert r.headers.get("access-control-allow-origin") != "https://evil.example"

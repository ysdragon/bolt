"""Static checks: examples must not ship usable fallback secrets.

Examples are copied into real projects; a public constant JWT/CSRF secret or
default password in an example becomes a production credential.
"""

from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def test_no_fallback_jwt_secret():
    src = (ROOT / "examples/advanced/22_auth_jwt.ring").read_text()
    assert 'env.getOr("JWT_SECRET"' not in src, "public fallback JWT secret"


def test_no_default_passwords():
    src = (ROOT / "examples/advanced/22_auth_jwt.ring").read_text()
    assert "admin123" not in src and "user123" not in src


def test_refresh_reissues_presented_claims():
    src = (ROOT / "examples/advanced/22_auth_jwt.ring").read_text()
    # the refresh handler must decode the presented token, not hardcode admin
    refresh = src.split('@post("/refresh"')[1].split("@get")[0]
    assert "jwtDecode" in refresh
    assert ':role = "admin"' not in refresh


def test_no_fallback_csrf_secret():
    for f in ["examples/advanced/27_csrf.ring", "examples/advanced/39_csrf_advanced.ring"]:
        src = (ROOT / f).read_text()
        assert 'env.getOr("CSRF_SECRET"' not in src, f

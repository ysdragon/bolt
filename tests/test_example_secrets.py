"""Static checks: examples must not ship usable fallback secrets.

Examples are copied into real projects; a public constant JWT/CSRF secret or
default password in an example becomes a production credential.
"""

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# A getOr fallback on a secret-shaped variable name hands every reader of
# the example the same credential. Non-secret fallbacks such as PORT stay
# allowed.
SECRET_FALLBACK = re.compile(
    r'getOr\(\s*"([A-Z0-9_]*(?:SECRET|KEY|PASSWORD|TOKEN)[A-Z0-9_]*)"\s*,\s*"[^"]+"'
)


def _all_examples():
    return sorted((ROOT / "examples").glob("**/*.ring"))


def test_no_fallback_secret_envs():
    for path in _all_examples():
        src = path.read_text(encoding="utf-8")
        match = SECRET_FALLBACK.search(src)
        assert match is None, (
            f"public fallback {match.group(1)} in {path.relative_to(ROOT)}"
        )


def test_no_default_passwords():
    src = (ROOT / "examples/advanced/22_auth_jwt.ring").read_text(encoding="utf-8")
    assert "admin123" not in src and "user123" not in src


def test_refresh_reissues_presented_claims():
    src = (ROOT / "examples/advanced/22_auth_jwt.ring").read_text(encoding="utf-8")
    # the refresh handler must decode the presented token, not hardcode admin
    refresh = src.split('@post("/refresh"')[1].split("@get")[0]
    assert "jwtDecode" in refresh
    assert ':role = "admin"' not in refresh

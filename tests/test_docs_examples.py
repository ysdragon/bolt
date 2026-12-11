"""Static doc-truthfulness regressions."""
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def test_usage_redirect_example_not_host_header_based():
    src = (ROOT / "docs/USAGE.md").read_text(encoding="utf-8")
    assert 'redirectPermanent("https://" + $bolt.header("Host")' not in src


def test_usage_no_hardcoded_demo_password():
    src = (ROOT / "docs/USAGE.md").read_text(encoding="utf-8")
    assert "admin123" not in src


def test_csrf_examples_do_not_echo_tokens():
    for f in ["examples/advanced/27_csrf.ring", "examples/advanced/39_csrf_advanced.ring"]:
        src = (ROOT / f).read_text(encoding="utf-8")
        assert "token_received" not in src


def test_aes_decrypt_docstring_says_base64():
    src = (ROOT / "src/bolt.ring").read_text(encoding="utf-8")
    i = src.find("func aesDecrypt")
    assert i > 0
    assert "base64" in src[max(0, i - 400):i].lower()


def test_aes_decrypt_return_doc_says_base64():
    # The @return line itself must not claim raw plaintext (it is base64).
    src = (ROOT / "src/bolt.ring").read_text(encoding="utf-8")
    i = src.find("func aesDecrypt")
    block = src[max(0, i - 400):i]
    ret = [ln for ln in block.splitlines() if "@return" in ln]
    assert ret, "aesDecrypt has no @return doc"
    assert "base64" in ret[-1].lower()


def test_api_md_has_defaults_section():
    src = (ROOT / "docs/API.md").read_text(encoding="utf-8")
    assert "## Defaults" in src
    # Key documented defaults must be present.
    for needle in ["50", "300", "HttpOnly", "SameSite"]:
        assert needle in src.split("## Defaults", 1)[1][:2500], needle


def test_changelog_covers_error_handler_fix():
    src = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
    assert "cCatchError" in src

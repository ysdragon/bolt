def _set_cookie(client, path):
    r = client.get(path)
    assert r.status_code == 200
    values = r.headers.get_list("set-cookie")
    assert len(values) == 1
    return values[0]


def test_ordinary_cookie_gets_secure_when_forced(client):
    cookie = _set_cookie(client, "/ordinary")
    assert "secure" in cookie.lower()


def test_custom_cookie_opts_out_of_secure_when_forced(client):
    cookie = _set_cookie(client, "/optout")
    assert "secure" not in cookie.lower()


def test_custom_cookie_keeps_explicit_secure(client):
    cookie = _set_cookie(client, "/explicit-secure")
    assert "secure" in cookie.lower()

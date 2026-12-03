"""Authenticated-identity email verification fails closed (#51, #106).

Only a server-authoritative claim in the validated token payload, or a
server-side authenticated Supabase Auth user lookup that matches the token's
subject and email, proves verification. ``user_metadata`` is user-editable in
Supabase and never counts. This covers a Supabase account email only; it is
not evidence of a Google provider identity.
"""

from __future__ import annotations

import time

import httpx
import jwt
import pytest

from bicameral_cloud.auth.dependencies import (
    _resolve_from_supabase,
    _verified_email_claim,
)
from bicameral_cloud.auth.supabase import (
    SUPABASE_AUTH_USER_TIMEOUT_SECONDS,
    supabase_account_email_verified,
)
from bicameral_cloud.config import CloudSettings
from bicameral_cloud.models.tenancy import AuthenticatedUser

SECRET = "test-jwt-secret-at-least-32-chars-long"
CONFIRMED = "2026-01-01T00:00:00Z"


@pytest.mark.parametrize(
    ("payload", "expected"),
    [
        ({}, False),
        ({"user_metadata": {"email_verified": True}}, False),
        ({"email_verified": "true"}, False),
        ({"email_verified": 1}, False),
        ({"email_verified": None}, False),
        ({"email_verified": False, "email_confirmed_at": CONFIRMED}, False),
        ({"email_confirmed_at": ""}, False),
        ({"email_confirmed_at": "   "}, False),
        ({"email_confirmed_at": None}, False),
        ({"confirmed_at": CONFIRMED}, False),
        ({"email_confirmed_at": "yes"}, False),
        ({"email_confirmed_at": "not-a-date"}, False),
        ({"email_confirmed_at": "2026-01-01T00:00:00"}, False),
        ({"email_confirmed_at": 1767225600}, False),
        ({"email_confirmed_at": "2026-01-01T00:00:00.123456+00:00"}, True),
        ({"email_verified": True}, True),
        ({"email_confirmed_at": CONFIRMED}, True),
    ],
)
def test_verified_email_claim_requires_authoritative_evidence(payload, expected):
    assert _verified_email_claim(payload) is expected


def test_authenticated_user_defaults_to_unverified():
    user = AuthenticatedUser(user_id="u", email="a@example.com")
    assert user.email_verified is False
    assert user.verified_email_domain is None


def _token(**claims: object) -> str:
    payload = {
        "sub": "sb-verify-user",
        "email": "alice@example.com",
        "aud": "authenticated",
        "exp": int(time.time()) + 3600,
        **claims,
    }
    return jwt.encode(payload, SECRET, algorithm="HS256")


@pytest.mark.parametrize(
    ("claims", "expected"),
    [
        ({}, False),
        ({"user_metadata": {"email_verified": True}}, False),
        ({"email_verified": "true"}, False),
        ({"email_verified": True}, True),
    ],
)
def test_supabase_resolver_never_defaults_to_verified(
    store, monkeypatch, claims, expected
):
    def allow(url, params, headers, timeout):
        request = httpx.Request("GET", url)
        return httpx.Response(200, json=[{"id": "allow"}], request=request)

    monkeypatch.setattr(
        "bicameral_cloud.auth.design_partner_allowlist.httpx.get", allow
    )
    settings = CloudSettings(
        supabase_url="https://test.supabase.co",
        supabase_jwt_secret=SECRET,
        supabase_anon_key=None,
        supabase_service_key="service-role-key",
    )
    user = _resolve_from_supabase(_token(**claims), settings, store)
    assert user.email_verified is expected
    assert (user.verified_email_domain is not None) is expected


# --- Server-side Supabase Auth user lookup (#106 review) -------------------
#
# Supabase HS256 access tokens carry no confirmation claim, so ordinary users
# are verified through an authenticated ``GET /auth/v1/user`` lookup. The
# conftest blocks the real network; these tests install a fake endpoint.

AUTH_URL = "https://test.supabase.co/auth/v1/user"


def _lookup_settings(**overrides: object) -> CloudSettings:
    values: dict[str, object] = {
        "supabase_url": "https://test.supabase.co",
        "supabase_jwt_secret": SECRET,
        "supabase_anon_key": "anon-key",
        "supabase_service_key": "service-role-key",
    }
    values.update(overrides)
    return CloudSettings(**values)


@pytest.fixture
def allow_design_partner(monkeypatch):
    def allow(url, params, headers, timeout):
        request = httpx.Request("GET", url)
        return httpx.Response(200, json=[{"id": "allow"}], request=request)

    monkeypatch.setattr(
        "bicameral_cloud.auth.design_partner_allowlist.httpx.get", allow
    )


@pytest.fixture
def auth_endpoint(monkeypatch):
    """Install a fake Supabase Auth ``/auth/v1/user`` endpoint.

    Call the returned function with a handler; it records every request.
    """

    calls: list[httpx.Request] = []

    def install(handler):
        def recording(request: httpx.Request) -> httpx.Response:
            calls.append(request)
            return handler(request)

        monkeypatch.setattr(
            "bicameral_cloud.auth.supabase._auth_user_transport",
            httpx.MockTransport(recording),
        )
        return calls

    return install


def _user_json(**overrides: object) -> dict[str, object]:
    body: dict[str, object] = {
        "id": "sb-verify-user",
        "email": "alice@example.com",
        "email_confirmed_at": CONFIRMED,
        "user_metadata": {},
    }
    body.update(overrides)
    return body


def _respond(status: int = 200, **json_overrides: object):
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(status, json=_user_json(**json_overrides))

    return handler


def _raise(exc: Exception):
    def handler(request: httpx.Request) -> httpx.Response:
        raise exc

    return handler


def _malformed(request: httpx.Request) -> httpx.Response:
    return httpx.Response(
        200, content=b"{not json", headers={"content-type": "application/json"}
    )


def _json_list(request: httpx.Request) -> httpx.Response:
    return httpx.Response(200, json=[_user_json()])


def test_lookup_verifies_ordinary_user(store, allow_design_partner, auth_endpoint):
    calls = auth_endpoint(_respond(email="  Alice@Example.COM "))
    token = _token()
    user = _resolve_from_supabase(token, _lookup_settings(), store)
    assert user.email_verified is True
    assert user.verified_email_domain == "example.com"
    assert len(calls) == 1
    request = calls[0]
    assert str(request.url) == AUTH_URL
    assert request.method == "GET"
    assert request.headers["authorization"] == f"Bearer {token}"
    assert request.headers["apikey"] == "anon-key"


def test_lookup_accepts_the_service_key(store, allow_design_partner, auth_endpoint):
    calls = auth_endpoint(_respond())
    settings = _lookup_settings(supabase_anon_key=None)
    user = _resolve_from_supabase(_token(), settings, store)
    assert user.email_verified is True
    assert calls[0].headers["apikey"] == "service-role-key"


def test_phone_confirmed_account_with_unconfirmed_email_is_not_verified(
    store, allow_design_partner, auth_endpoint
):
    # Supabase sets the generic ``confirmed_at`` when either the email or the
    # phone is confirmed; only ``email_confirmed_at`` proves the email.
    calls = auth_endpoint(
        _respond(
            email_confirmed_at=None,
            confirmed_at=CONFIRMED,
            phone="+15555550100",
            phone_confirmed_at=CONFIRMED,
        )
    )
    user = _resolve_from_supabase(_token(), _lookup_settings(), store)
    assert user.email_verified is False
    assert user.verified_email_domain is None
    assert len(calls) == 1


def test_verified_claim_skips_lookup(store, allow_design_partner, auth_endpoint):
    calls = auth_endpoint(_respond(500))
    user = _resolve_from_supabase(
        _token(email_verified=True), _lookup_settings(), store
    )
    assert user.email_verified is True
    assert calls == []


def test_explicit_false_claim_stays_unverified_without_lookup(
    store, allow_design_partner, auth_endpoint
):
    calls = auth_endpoint(_respond())
    user = _resolve_from_supabase(
        _token(email_verified=False), _lookup_settings(), store
    )
    assert user.email_verified is False
    assert calls == []


@pytest.mark.parametrize(
    "handler",
    [
        pytest.param(_respond(401), id="401"),
        pytest.param(_respond(403), id="403"),
        pytest.param(_respond(500), id="500"),
        pytest.param(_raise(httpx.ReadTimeout("slow")), id="read-timeout"),
        pytest.param(_raise(httpx.ConnectTimeout("slow")), id="connect-timeout"),
        pytest.param(_raise(httpx.ConnectError("down")), id="network-error"),
        pytest.param(_malformed, id="malformed-json"),
        pytest.param(_json_list, id="non-object-json"),
        pytest.param(_respond(id="someone-else"), id="id-mismatch"),
        pytest.param(_respond(id=None), id="id-missing"),
        pytest.param(_respond(email="mallory@example.com"), id="email-mismatch"),
        pytest.param(_respond(email=None), id="email-missing"),
        pytest.param(_respond(email_confirmed_at=None), id="unconfirmed"),
        pytest.param(_respond(email_confirmed_at="  "), id="blank-confirmation"),
        pytest.param(
            _respond(email_confirmed_at="garbage"), id="malformed-confirmation"
        ),
        pytest.param(
            _respond(email_confirmed_at="2026-01-01T00:00:00"), id="naive-confirmation"
        ),
        pytest.param(_respond(email_confirmed_at=True), id="non-string-confirmation"),
        pytest.param(_raise(httpx.InvalidURL("bad url")), id="invalid-url"),
        pytest.param(_raise(RuntimeError("unexpected")), id="unexpected-error"),
        pytest.param(
            _respond(email_confirmed_at=None, user_metadata={"email_verified": True}),
            id="metadata-ignored",
        ),
    ],
)
def test_lookup_failures_fail_closed(
    store, allow_design_partner, auth_endpoint, handler
):
    calls = auth_endpoint(handler)
    user = _resolve_from_supabase(_token(), _lookup_settings(), store)
    assert user.email_verified is False
    assert user.verified_email_domain is None
    assert len(calls) == 1


@pytest.mark.parametrize(
    "overrides",
    [
        pytest.param({"supabase_url": None}, id="no-url"),
        pytest.param(
            {"supabase_anon_key": None, "supabase_service_key": None}, id="no-key"
        ),
    ],
)
def test_lookup_skipped_without_configuration(auth_endpoint, overrides):
    calls = auth_endpoint(_respond())
    verified = supabase_account_email_verified(
        _token(),
        user_id="sb-verify-user",
        email="alice@example.com",
        settings=_lookup_settings(**overrides),
    )
    assert verified is False
    assert calls == []


@pytest.mark.parametrize("email", ["", "   "])
def test_lookup_skipped_when_jwt_has_no_email(auth_endpoint, email):
    calls = auth_endpoint(_respond(email=email))
    verified = supabase_account_email_verified(
        _token(email=email),
        user_id="sb-verify-user",
        email=email,
        settings=_lookup_settings(),
    )
    assert verified is False
    assert calls == []


def test_lookup_uses_short_timeout():
    assert SUPABASE_AUTH_USER_TIMEOUT_SECONDS <= 3.0


def test_auth_user_endpoint_non_object_json_is_an_invalid_token(monkeypatch):
    """The no-JWT-secret path maps a non-object user body to a typed error."""

    from jwt.exceptions import InvalidTokenError

    from bicameral_cloud.auth import supabase as supabase_auth

    class _Response:
        status_code = 200

        @staticmethod
        def json():
            return ["not", "an", "object"]

    monkeypatch.setattr(supabase_auth.httpx, "get", lambda *a, **k: _Response())
    settings = _lookup_settings(supabase_jwt_secret=None)
    with pytest.raises(InvalidTokenError):
        supabase_auth._fetch_supabase_user("token", settings)

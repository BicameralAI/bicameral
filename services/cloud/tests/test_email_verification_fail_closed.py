"""Authenticated-identity email verification fails closed (#51, #106).

Only a server-authoritative claim in the validated token payload proves
verification. ``user_metadata`` is user-editable in Supabase and never
counts. This covers a Supabase account email only; it is not evidence of a
Google provider identity.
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

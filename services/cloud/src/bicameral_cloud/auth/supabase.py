"""Supabase Auth token validation (ADR-0006).

When SUPABASE_JWT_SECRET is configured, tokens are validated locally. Hosted
signup can also validate browser access tokens through Supabase Auth's user
endpoint with SUPABASE_URL and SUPABASE_ANON_KEY, avoiding a dashboard-only
JWT secret requirement for the alpha deployment.
"""

from __future__ import annotations

from datetime import datetime
from typing import Any

import httpx
import jwt
from jwt.exceptions import InvalidTokenError

from bicameral_cloud.config import CloudSettings


def decode_supabase_jwt(
    token: str,
    settings: CloudSettings,
) -> dict[str, Any]:
    """Validate a Supabase Auth access token and return identity claims."""

    if settings.supabase_jwt_secret:
        return jwt.decode(
            token,
            settings.supabase_jwt_secret,
            algorithms=["HS256"],
            audience="authenticated",
            options={"require": ["sub", "exp", "aud"]},
        )

    if settings.supabase_url and settings.supabase_anon_key:
        return _fetch_supabase_user(token, settings)

    raise InvalidTokenError("Supabase token validation not configured")


def _fetch_supabase_user(token: str, settings: CloudSettings) -> dict[str, Any]:
    if not settings.supabase_url or not settings.supabase_anon_key:
        raise InvalidTokenError("Supabase Auth API not configured")

    url = settings.supabase_url.rstrip('/') + '/auth/v1/user'
    headers = {
        'apikey': settings.supabase_anon_key,
        'authorization': f'Bearer {token}',
        'accept': 'application/json',
    }

    try:
        response = httpx.get(url, headers=headers, timeout=5.0)
    except httpx.HTTPError as exc:
        raise InvalidTokenError("Supabase Auth API unavailable") from exc

    if response.status_code != 200:
        raise InvalidTokenError("Supabase Auth token rejected")

    try:
        payload = response.json()
    except ValueError as exc:
        raise InvalidTokenError("Supabase Auth API returned invalid JSON") from exc
    if not isinstance(payload, dict):
        raise InvalidTokenError("Supabase Auth API returned a non-object user")

    user_id = payload.get('id')
    email = payload.get('email') or ''
    if not isinstance(user_id, str) or not user_id:
        raise InvalidTokenError("Supabase Auth API returned no user id")

    metadata = payload.get('user_metadata') or {}
    if not isinstance(metadata, dict):
        metadata = {}

    return {
        'sub': user_id,
        'email': email,
        'email_confirmed_at': payload.get('email_confirmed_at'),
        'user_metadata': metadata,
    }


def email_confirmation_timestamp(value: object) -> bool:
    """True only for a well-formed, timezone-aware ISO 8601 timestamp string.

    Used for Supabase's email-specific ``email_confirmed_at``. Blank,
    non-string, unparseable or naive values are not confirmation.
    """

    if not isinstance(value, str) or not value.strip():
        return False
    raw = value.strip()
    if raw.endswith(('Z', 'z')):
        raw = raw[:-1] + '+00:00'
    try:
        parsed = datetime.fromisoformat(raw)
    except ValueError:
        return False
    return parsed.tzinfo is not None and parsed.utcoffset() is not None


SUPABASE_AUTH_USER_TIMEOUT_SECONDS = 3.0

# Test seam: tests install an ``httpx.MockTransport`` here to fake the
# Supabase Auth endpoint. ``None`` uses the real network transport.
_auth_user_transport: httpx.BaseTransport | None = None


def supabase_account_email_verified(
    token: str,
    *,
    user_id: str,
    email: str,
    settings: CloudSettings,
) -> bool:
    """Confirm a Supabase account email through an authenticated user lookup.

    Calls Supabase Auth ``GET {SUPABASE_URL}/auth/v1/user`` server-side with the
    caller's own access token. The email counts as verified only when the
    response is HTTP 200 JSON whose ``id`` equals the validated JWT ``sub``,
    whose ``email`` matches the JWT email (trimmed, case-insensitive), and
    whose email-specific ``email_confirmed_at`` is a well-formed timestamp.
    The generic ``confirmed_at`` is never accepted: Supabase sets it when
    either the email or the phone is confirmed, so a phone-confirmed account
    with an unconfirmed email would otherwise pass.

    Fails closed: no configured URL/key, any non-200 status, timeout, network
    error, malformed JSON, id or email mismatch, or missing confirmation
    returns ``False`` and never raises. ``user_metadata`` is user-editable and
    is never consulted. This verifies a Supabase account email only; it is not
    evidence of a Google (or other OAuth) provider identity.
    """

    api_key = settings.supabase_anon_key or settings.supabase_service_key
    expected_email = email.strip().lower() if isinstance(email, str) else ''
    if not settings.supabase_url or not api_key or not user_id or not expected_email:
        return False

    url = settings.supabase_url.rstrip('/') + '/auth/v1/user'
    headers = {
        'apikey': api_key,
        'authorization': f'Bearer {token}',
        'accept': 'application/json',
    }
    try:
        with httpx.Client(
            transport=_auth_user_transport,
            timeout=SUPABASE_AUTH_USER_TIMEOUT_SECONDS,
        ) as client:
            response = client.get(url, headers=headers)
        if response.status_code != 200:
            return False
        body = response.json()
    except Exception:  # noqa: BLE001 - fail closed on any lookup failure
        return False

    if not isinstance(body, dict) or body.get('id') != user_id:
        return False
    returned_email = body.get('email')
    if (
        not isinstance(returned_email, str)
        or returned_email.strip().lower() != expected_email
    ):
        return False
    return email_confirmation_timestamp(body.get('email_confirmed_at'))

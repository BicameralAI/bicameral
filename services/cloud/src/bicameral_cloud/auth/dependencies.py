"""Auth dependencies for Bicameral Cloud (ADR-0006).

When Supabase Auth is configured, the API resolves user identity from
Supabase access tokens. Otherwise the in-memory store
provides the same interface for tests and local development.
"""

from __future__ import annotations

import asyncio
import weakref
from typing import Any

import anyio.to_thread
from anyio import CapacityLimiter
from fastapi import Depends, Header, HTTPException
from jwt.exceptions import InvalidTokenError

from bicameral_cloud.auth import supabase as supabase_auth
from bicameral_cloud.auth.design_partner_allowlist import (
    DesignPartnerAllowlist,
    DesignPartnerAllowlistUnavailable,
)
from bicameral_cloud.auth.supabase import decode_supabase_jwt
from bicameral_cloud.config import CloudSettings, get_settings
from bicameral_cloud.models.tenancy import (
    AuthenticatedUser,
    TeamEligibilitySource,
    TeamMembership,
    TeamRole,
)
from bicameral_cloud.store import Store, get_store


async def get_current_user(
    authorization: str = Header(..., alias='Authorization'),  # noqa: B008
    store: Store = Depends(get_store),  # noqa: B008
    settings: CloudSettings = Depends(get_settings),  # noqa: B008
) -> AuthenticatedUser:
    """Resolve authenticated user from a bearer token."""

    if not authorization.startswith('Bearer '):
        raise HTTPException(status_code=401, detail='Invalid authorization header')

    token = authorization.removeprefix('Bearer ')
    if settings.supabase_auth_enabled:
        # Token validation, the Supabase Auth user lookup and the design
        # partner allowlist are blocking network calls: run them in a worker
        # thread under a bounded limiter so the event loop stays responsive.
        # The store write stays on the loop.
        user = await anyio.to_thread.run_sync(
            _resolve_supabase_identity,
            token,
            settings,
            limiter=_supabase_auth_limiter(),
        )
        store.upsert_user(user)
        return user

    user = store.get_user_by_token(token)
    if user is None:
        raise HTTPException(status_code=401, detail='Invalid or expired token')

    _require_design_partner_access(user, settings)
    return user


SUPABASE_AUTH_MAX_CONCURRENT_RESOLUTIONS = 8
"""Upper bound on concurrent blocking Supabase identity resolutions per event
loop. Excess requests wait for a slot; nothing is cached, so every request is
still resolved (and fails closed) on its own."""

_supabase_auth_limiters: weakref.WeakKeyDictionary[
    asyncio.AbstractEventLoop, CapacityLimiter
] = weakref.WeakKeyDictionary()


def _supabase_auth_limiter() -> CapacityLimiter:
    """The bounded limiter for the running event loop (created on first use)."""

    loop = asyncio.get_running_loop()
    limiter = _supabase_auth_limiters.get(loop)
    if limiter is None:
        limiter = CapacityLimiter(SUPABASE_AUTH_MAX_CONCURRENT_RESOLUTIONS)
        _supabase_auth_limiters[loop] = limiter
    return limiter


def _resolve_from_supabase(
    token: str,
    settings: CloudSettings,
    store: Store,
) -> AuthenticatedUser:
    """Validate Supabase JWT and upsert the user into the local store."""

    user = _resolve_supabase_identity(token, settings)
    store.upsert_user(user)
    return user


def _resolve_supabase_identity(
    token: str,
    settings: CloudSettings,
) -> AuthenticatedUser:
    """Blocking: validate the token and resolve the user, fail-closed.

    Performs network I/O (token validation without a JWT secret, the Supabase
    Auth user lookup, the design partner allowlist). Never call it on the
    event loop; ``get_current_user`` runs it in a bounded worker thread. No
    result is cached.
    """

    try:
        payload = decode_supabase_jwt(token, settings)
    except InvalidTokenError as exc:
        raise HTTPException(status_code=401, detail='Invalid or expired token') from exc

    user_id: str = payload['sub']
    email: str = payload.get('email', '')
    metadata = payload.get('user_metadata') or {}
    display_name: str | None = metadata.get('full_name') or metadata.get('name')
    email_verified = _resolve_email_verified(token, payload, settings)
    user = AuthenticatedUser(
        user_id=user_id,
        email=email,
        display_name=display_name,
        email_verified=email_verified,
    )
    _require_design_partner_access(user, settings)
    return user


def _resolve_email_verified(
    token: str,
    payload: dict[str, Any],
    settings: CloudSettings,
) -> bool:
    """Decide email verification for a validated Supabase identity, fail-closed.

    The validated payload is the first source (``_verified_email_claim``). When
    it does not already prove verification and carries no explicit
    ``email_verified`` claim, consult the server-side authenticated Supabase
    Auth user lookup: Supabase HS256 access tokens omit the confirmation
    claims, so ordinary users are repaired here. An explicit
    ``email_verified: false`` stays unverified without a lookup. When no JWT
    secret is configured the payload already came from the Auth user endpoint,
    so no second lookup is made. Lookup unavailability never raises; it is
    simply unverified. This verifies a Supabase account email only, not a
    Google provider identity.
    """

    if _verified_email_claim(payload):
        return True
    if 'email_verified' in payload or not settings.supabase_jwt_secret:
        return False
    email = payload.get('email')
    return supabase_auth.supabase_account_email_verified(
        token,
        user_id=payload['sub'],
        email=email if isinstance(email, str) else '',
        settings=settings,
    )


def _verified_email_claim(payload: dict) -> bool:
    """Fail-closed email verification from server-authoritative claims only.

    Verified only when the validated payload carries an explicit boolean
    ``email_verified: true`` or a well-formed Supabase server-set
    ``email_confirmed_at`` timestamp (never the generic ``confirmed_at``).
    An explicit non-true ``email_verified`` wins over the timestamp.
    ``user_metadata`` is user-editable in Supabase and is never consulted, and
    a missing claim is unverified. This verifies a Supabase account email only;
    it is not evidence of a Google provider identity (issuer/subject).
    """

    if 'email_verified' in payload:
        return payload['email_verified'] is True
    return supabase_auth.email_confirmation_timestamp(payload.get('email_confirmed_at'))


def _require_design_partner_access(
    user: AuthenticatedUser,
    settings: CloudSettings,
) -> None:
    try:
        allowed = DesignPartnerAllowlist(settings).allows(user)
    except DesignPartnerAllowlistUnavailable as exc:
        raise HTTPException(
            status_code=503,
            detail='Design partner allowlist unavailable',
        ) from exc

    if not allowed:
        raise HTTPException(status_code=403, detail='Design partner access required')


async def require_team_membership(
    team_id: str,
    user: AuthenticatedUser = Depends(get_current_user),  # noqa: B008
    store: Store = Depends(get_store),  # noqa: B008
) -> TeamMembership:
    """Require the current user to be a member of the specified team."""

    membership = store.get_membership(user.user_id, team_id)
    if membership is None:
        raise HTTPException(
            status_code=403,
            detail='Not member of team',
        )
    return membership


async def require_team_coordination_access(
    team_id: str,
    user: AuthenticatedUser = Depends(get_current_user),  # noqa: B008
    store: Store = Depends(get_store),  # noqa: B008
) -> TeamMembership:
    """Require the current user to be eligible to coordinate in a team.

    Eligibility is the cloud#95 domain/team model: an explicit team membership,
    or the team is scoped to the user's verified email domain. A domain-eligible
    user gets a synthesized ``team_member`` membership so create/coordination
    no longer requires a prior membership row or a join code. Users with neither
    are rejected with 403 (the tenancy boundary stays fail-closed, ADR-0007).
    """

    membership = store.get_membership(user.user_id, team_id)
    if membership is not None:
        return membership

    for eligible in store.list_eligible_teams(
        user.user_id, user.verified_email_domain
    ):
        if (
            eligible.team_id == team_id
            and eligible.source == TeamEligibilitySource.DOMAIN
        ):
            return TeamMembership(
                user_id=user.user_id,
                team_id=team_id,
                role=eligible.role,
            )

    raise HTTPException(
        status_code=403,
        detail='Not eligible for team',
    )


async def require_team_owner(
    team_id: str,
    user: AuthenticatedUser = Depends(get_current_user),  # noqa: B008
    store: Store = Depends(get_store),  # noqa: B008
) -> TeamMembership:
    """Require the current user to be an owner of the specified team."""

    membership = store.get_membership(user.user_id, team_id)
    if membership is None:
        raise HTTPException(
            status_code=403,
            detail='Not member of team',
        )
    if membership.role != TeamRole.OWNER:
        raise HTTPException(
            status_code=403,
            detail='Team owner role required',
        )
    return membership

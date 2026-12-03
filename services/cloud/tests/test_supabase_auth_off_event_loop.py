"""Supabase identity resolution never blocks the request event loop (#111).

``get_current_user`` is async, but token validation, the server-side Supabase
Auth user lookup and the design partner allowlist are blocking network calls.
They run in a worker thread under a bounded limiter. These tests hold a lookup
open on a real ASGI app and prove that an unrelated request is still served,
that concurrency is bounded, that nothing is cached, and that the result is
still fail-closed.
"""

from __future__ import annotations

import threading
import time

import anyio
import httpx
import jwt
import pytest

from bicameral_cloud.app import app
from bicameral_cloud.auth import dependencies
from bicameral_cloud.config import CloudSettings, reset_settings
from tests.proof_fixtures import PROOF_VERIFICATION_KEYS_JSON

SECRET = "test-jwt-secret-at-least-32-chars-long"
CONFIRMED = "2026-01-01T00:00:00Z"
HOLD_SECONDS = 5.0


@pytest.fixture
def anyio_backend():
    return "asyncio"


@pytest.fixture
def supabase_settings(monkeypatch):
    def allow(url, params, headers, timeout):
        request = httpx.Request("GET", url)
        return httpx.Response(200, json=[{"id": "allow"}], request=request)

    monkeypatch.setattr(
        "bicameral_cloud.auth.design_partner_allowlist.httpx.get", allow
    )
    reset_settings(
        CloudSettings(
            supabase_url="https://test.supabase.co",
            supabase_jwt_secret=SECRET,
            supabase_anon_key="anon-key",
            supabase_service_key="service-role-key",
            product_creation_proof_verification_keys_json=PROOF_VERIFICATION_KEYS_JSON,
        )
    )


def _token(sub: str = "sb-loop-user") -> str:
    payload = {
        "sub": sub,
        "email": "alice@example.com",
        "aud": "authenticated",
        "exp": int(time.time()) + 3600,
    }
    return jwt.encode(payload, SECRET, algorithm="HS256")


class HeldLookup:
    """A fake ``/auth/v1/user`` endpoint that holds every call until released.

    A held call that is never released gives up after ``HOLD_SECONDS`` and
    records the timeout; if resolution ran on the event loop, the test could
    never release it in time.
    """

    def __init__(self, status: int = 200) -> None:
        self.status = status
        self.release = threading.Event()
        self.lock = threading.Lock()
        self.entered = 0
        self.active = 0
        self.peak = 0
        self.timed_out = False

    def __call__(self, request: httpx.Request) -> httpx.Response:
        sub = jwt.decode(
            request.headers["authorization"].removeprefix("Bearer "),
            options={"verify_signature": False},
        )["sub"]
        with self.lock:
            self.entered += 1
            self.active += 1
            self.peak = max(self.peak, self.active)
        try:
            if not self.release.wait(HOLD_SECONDS):
                self.timed_out = True
        finally:
            with self.lock:
                self.active -= 1
        return httpx.Response(
            self.status,
            json={
                "id": sub,
                "email": "alice@example.com",
                "email_confirmed_at": CONFIRMED,
            },
        )


def _install(monkeypatch, handler) -> None:
    monkeypatch.setattr(
        "bicameral_cloud.auth.supabase._auth_user_transport",
        httpx.MockTransport(handler),
    )


async def _wait_for(predicate, seconds: float = 3.0) -> None:
    with anyio.fail_after(seconds):
        while not predicate():
            await anyio.sleep(0.01)


def _client() -> httpx.AsyncClient:
    return httpx.AsyncClient(
        transport=httpx.ASGITransport(app=app), base_url="http://cloud.test"
    )


async def _session(client: httpx.AsyncClient, token: str, results: list) -> None:
    response = await client.get(
        "/api/v1/auth/session", headers={"Authorization": f"Bearer {token}"}
    )
    results.append(response)


@pytest.mark.anyio
async def test_slow_lookup_does_not_block_an_unrelated_request(
    supabase_settings, monkeypatch, store
):
    held = HeldLookup()
    _install(monkeypatch, held)
    results: list[httpx.Response] = []
    async with _client() as client, anyio.create_task_group() as tg:
        tg.start_soon(_session, client, _token(), results)
        await _wait_for(lambda: held.entered == 1)

        # The authenticated request is parked inside the blocking lookup.
        with anyio.fail_after(2.0):
            health = await client.get("/health")
        assert health.status_code == 200
        assert results == []
        held.release.set()

    assert held.timed_out is False
    assert [r.status_code for r in results] == [200]
    user = store.get_user_by_id("sb-loop-user")
    assert user is not None and user.email_verified is True


@pytest.mark.anyio
async def test_off_loop_lookup_failure_still_fails_closed(
    supabase_settings, monkeypatch, store
):
    held = HeldLookup(status=500)
    _install(monkeypatch, held)
    results: list[httpx.Response] = []
    async with _client() as client, anyio.create_task_group() as tg:
        tg.start_soon(_session, client, _token(), results)
        await _wait_for(lambda: held.entered == 1)
        held.release.set()

    assert [r.status_code for r in results] == [200]
    user = store.get_user_by_id("sb-loop-user")
    assert user is not None
    assert user.email_verified is False
    assert user.verified_email_domain is None


@pytest.mark.anyio
async def test_concurrent_resolutions_are_bounded(
    supabase_settings, monkeypatch, store
):
    monkeypatch.setattr(dependencies, "SUPABASE_AUTH_MAX_CONCURRENT_RESOLUTIONS", 2)
    held = HeldLookup()
    _install(monkeypatch, held)
    results: list[httpx.Response] = []
    async with _client() as client, anyio.create_task_group() as tg:
        for index in range(5):
            tg.start_soon(_session, client, _token(f"sb-loop-{index}"), results)
        await _wait_for(lambda: held.entered == 2)
        # The rest wait for a slot instead of starting more blocking work.
        await anyio.sleep(0.2)
        assert held.entered == 2
        with anyio.fail_after(2.0):
            assert (await client.get("/health")).status_code == 200
        held.release.set()

    assert held.peak == 2
    assert held.entered == 5
    assert sorted(r.status_code for r in results) == [200] * 5


@pytest.mark.anyio
async def test_verification_is_not_cached_between_requests(
    supabase_settings, monkeypatch, store
):
    calls: list[int] = []
    outcomes = iter([CONFIRMED, None])

    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(1)
        return httpx.Response(
            200,
            json={
                "id": "sb-loop-user",
                "email": "alice@example.com",
                "email_confirmed_at": next(outcomes),
            },
        )

    _install(monkeypatch, handler)
    token = _token()
    async with _client() as client:
        first: list[httpx.Response] = []
        await _session(client, token, first)
        assert store.get_user_by_id("sb-loop-user").email_verified is True
        second: list[httpx.Response] = []
        await _session(client, token, second)

    assert len(calls) == 2
    assert store.get_user_by_id("sb-loop-user").email_verified is False

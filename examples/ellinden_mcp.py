"""MCP session and operator provisioning shared by the local examples."""

from __future__ import annotations

from contextlib import asynccontextmanager
from typing import TYPE_CHECKING, Any, AsyncIterator

if TYPE_CHECKING:
    from mcp.client.session import ClientSession


ERROR_CODES = {
    "unauthenticated", "permission_denied", "not_found", "invalid_request",
    "already_exists", "ref_conflict", "branch_expired", "payload_too_large",
    "unsupported_path", "idempotency_key_reused", "idempotency_key_in_use",
    "contention", "repository_busy", "backend_unavailable", "internal",
}


class OperationError(RuntimeError):
    """An Ellinden operation name and its stable error code."""


@asynccontextmanager
async def connect(url: str, token: str) -> AsyncIterator[ClientSession]:
    """Keep credentials in headers and the client environment only."""
    import httpx2
    from mcp.client.session import ClientSession
    from mcp.client.streamable_http import streamable_http_client

    headers = {"Authorization": f"Bearer {token}"}
    async with httpx2.AsyncClient(headers=headers, trust_env=False) as http:
        async with streamable_http_client(
            url, http_client=http
        ) as (read, write):
            async with ClientSession(read, write) as session:
                await session.initialize()
                yield session


async def call(
    session: ClientSession, name: str, arguments: dict[str, Any]
) -> dict[str, Any]:
    """Treat a structured operation error as a failed step."""
    result = await session.call_tool(name, arguments)
    if result.is_error or not isinstance(result.structured_content, dict):
        body = result.structured_content
        error = body.get("error") if isinstance(body, dict) else None
        code = error.get("code") if isinstance(error, dict) else None
        # Only registered operation codes belong in diagnostics.
        if not isinstance(code, str) or code not in ERROR_CODES:
            code = "invalid_response"
        raise OperationError(f"{name}: {code}")
    return result.structured_content


async def provision(
    operator: ClientSession, owner_id: str, name: str,
) -> tuple[dict[str, Any], str, str]:
    """Create a repository and delegate one five-minute agent credential."""
    repository = await call(operator, "create_repository", {
        "name": name, "idempotency_key": f"{name}-create",
    })
    repo = repository["repository_id"]
    agent = await call(operator, "create_identity", {
        "kind": "agent", "name": name,
        "owner_id": owner_id,
    })
    delegated = await call(operator, "mint_token", {
        "identity_id": agent["identity_id"], "scope": "repo:write",
        "repositories": [repo], "ttl_seconds": 300,
    })
    return repository, agent["identity_id"], delegated["token"]

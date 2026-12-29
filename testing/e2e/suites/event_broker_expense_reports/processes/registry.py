"""Reads the platform's types registry, as a process with the platform credential does."""

from __future__ import annotations

import httpx

from .stack import INTERNAL_TOKEN, PLATFORM_SECRET

# The OIDC plugin's instance, and every instance of the authn-resolver plugin type.
OIDC_PLUGIN = (
    "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~"
    "cf.builtin.oidc_authn_resolver.plugin.v1"
)
AUTHN_PLUGINS = "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~*"

EVERY_FIELD = (
    "gts_id,gts_uuid,kind,origin,lifecycle_status,ownership,content,"
    "resolved_schema,effective_traits,effective_traits_schema,provenance"
)


async def list_entities(flight_control_url: str, pattern: str, kind: str) -> list[dict]:
    """Every active entity of `kind` that matches `pattern`, with every field."""
    async with httpx.AsyncClient(
        base_url=flight_control_url, timeout=10, trust_env=False
    ) as registry:
        response = await registry.get(
            "/types-registry/v2/platform/entities",
            headers={INTERNAL_TOKEN: PLATFORM_SECRET},
            params={
                "pattern": pattern,
                "kind": kind,
                "lifecycle_status": "active",
                "$select": EVERY_FIELD,
            },
        )
    assert response.status_code == 200, response.text
    page = response.json()
    assert "next_cursor" not in page["page_info"], page
    return page["items"]

"""A price from the day a temporary price ends, over the real binary (pricing D-566).

A promotion over ``[D, E)`` on a priced entry is stored with a return: a price from E that brings
the earlier money back. An operator who schedules a new price from E takes that return's place, in
one publish with the promotion or after it. Cancelling the new price brings the earlier money back
on E with a new return, and cancelling the promotion takes that return with it. The entry list
read on a date says which price sells on it.
"""

from __future__ import annotations

import datetime
import uuid

import pytest

from .conftest import PRICING, PRODUCTS
from .test_pricebook_flow import (
    _book,
    _entry_reads,
    _key,
    _monthly_entry,
    _policy,
    _pricing_quorum_zero,
    _products_quorum_zero,
    _set_quorum,
)


@pytest.fixture
def entry(api) -> dict:
    """A flat monthly entry of a new SKU in a EUR book; pricing's quorums are 0 meanwhile."""
    run = uuid.uuid4().hex[:8]
    before, _ = _policy(api)
    _products_quorum_zero(api)
    r = api.post(
        f"{PRODUCTS}/skus",
        json={"code": f"E2E-PROMO-{run}", "name": f"E2E promo {run}", "type": "recurring"},
    )
    assert r.status_code == 201, r.text
    sku = r.json()["id"]
    r = api.post(f"{PRODUCTS}/skus/{sku}/submit", json={})
    assert r.status_code == 200, r.text
    assert r.json()["applied"] is True, r.text
    book = _book(api, "EUR", f"promo-{run}")
    r = _monthly_entry(api, book, sku, "flat")
    assert r.status_code == 201, r.text
    # The default quorum, and the kind's override only when another test left one.
    override = before["overrides"].get("prices")
    _pricing_quorum_zero(api)
    if override is not None:
        _set_quorum(api, "prices", 0)
    yield {"id": r.json()["id"], "book": book, "sku": sku}
    if override is not None:
        _set_quorum(api, "prices", override)
    _, tag = _policy(api)
    r = api.put(
        f"{PRICING}/approval-policy",
        json={"quorum": before["default_quorum"]},
        headers={"If-Match": tag},
    )
    assert r.status_code == 200, r.text


@pytest.fixture
def day():
    """The UTC date some days after the test's own today, read once: a test that runs over midnight
    keeps its dates. The first price of each test starts tomorrow, so no start is in the past then."""
    today = datetime.datetime.now(datetime.timezone.utc).date()
    return lambda after: (today + datetime.timedelta(days=after)).isoformat()


def _draft(
    api, entry: dict, amount: str, start: str, until: str | None = None, eligibility: str = "all"
):
    body = {"price": {"amount": amount}, "eligibility": eligibility, "effective_from": start}
    if until is not None:
        body["temporary_until"] = until
    return api.post(
        f"{PRICING}/price-book-entries/{entry['id']}/prices", json=body, headers=_key()
    )


def _drafted(api, entry: dict, amount: str, start: str, until: str | None = None) -> list[str]:
    r = _draft(api, entry, amount, start, until)
    assert r.status_code == 201, r.text
    return [price["id"] for price in r.json()["items"]]


def _publish(api, entry: dict, ids: list[str]) -> dict:
    r = api.post(
        f"{PRICING}/price-books/{entry['book']}/publish-changes",
        json={"price_ids": ids},
        headers=_key(),
    )
    assert r.status_code == 201, r.text
    assert r.json()["applied"] is True, r.text
    return r.json()


def _cancel(api, price: str):
    return api.post(f"{PRICING}/prices/{price}/cancel", json={}, headers=_key())


def _sells(api, entry: dict, days: list[str]) -> list[str | None]:
    """The amount in force on each day, as the book's entry list reads it on that date."""
    amounts = []
    for on in days:
        price = _entry_reads(api, entry["book"], entry["sku"], entry["id"], on)["current_price"]
        amounts.append(price and price["price_json"]["amount"])
    return amounts


def _row(api, entry: dict, price: str) -> dict:
    r = api.get(f"{PRICING}/price-book-entries/{entry['id']}/prices")
    assert r.status_code == 200, r.text
    return next(row for row in r.json()["items"] if row["id"] == price)


@pytest.mark.timeout(120)
@pytest.mark.parametrize("together", [False, True], ids=["after the pair", "with the pair"])
def test_a_price_starts_on_the_day_a_temporary_price_ends(api, entry, day, together):
    start, last, end, after = day(10), day(19), day(20), day(21)
    days = [day(9), start, last, end, after]
    _publish(api, entry, _drafted(api, entry, "30.00", day(1)))
    promo, back = _drafted(api, entry, "20.00", start, end)
    if not together:
        _publish(api, entry, [promo, back])
        assert _sells(api, entry, days) == ["30", "20", "20", "30", "30"]

    # The new price from the end: the listing says that the return goes away.
    [following] = _drafted(api, entry, "35.00", end)
    r = api.get(f"{PRICING}/price-books/{entry['book']}/publish-changes")
    assert r.status_code == 200, r.text
    listed = {p["price"]["id"]: p["displaces_price_ids"] for p in r.json()["prices"]}
    assert listed[following] == [back], r.text
    unit = _publish(api, entry, [promo, back, following] if together else [following])["unit"]
    content = {p["price_id"]: p["after"] for p in unit["snapshot"]["prices"]}
    assert content[following]["displaces_price_ids"] == [back], unit
    assert _sells(api, entry, days) == ["30", "20", "20", "35", "35"]
    gone = _row(api, entry, back)
    assert (gone["state"], gone["cancelled_by_unit_id"]) == ("cancelled", unit["id"]), gone

    # Cancelling it brings the earlier money back on the same day.
    r = _cancel(api, following)
    assert r.status_code == 201, r.text
    _publish(api, entry, [r.json()["id"]])
    assert _sells(api, entry, days) == ["30", "20", "20", "30", "30"]
    restored = _row(api, entry, _row(api, entry, promo)["paired_price_id"])
    assert restored["id"] != back, restored
    assert (restored["state"], restored["effective_from"]) == ("approved", end), restored

    # The return of a promotion that stands is not cancelled alone.
    r = _cancel(api, restored["id"])
    assert r.status_code == 400, r.text
    assert "TEMPORARY_PRICE_FIXED" in r.text, r.text
    assert f"schedule an ordinary price with eligibility all that starts on {end}" in r.text, r.text
    assert f"or cancel temporary price {promo}, which takes this price with it" in r.text, r.text

    # The cancel of the promotion takes its return: the earlier money sells on every day.
    r = _cancel(api, promo)
    assert r.status_code == 201, r.text
    _publish(api, entry, [r.json()["id"]])
    assert _row(api, entry, restored["id"])["state"] == "cancelled"
    assert _sells(api, entry, days) == ["30", "30", "30", "30", "30"]


@pytest.mark.timeout(120)
def test_two_other_prices_never_share_a_start(api, entry, day):
    _publish(api, entry, _drafted(api, entry, "30.00", day(1)))
    _publish(api, entry, _drafted(api, entry, "20.00", day(10), day(20)))
    r = _draft(api, entry, "25.00", day(20), day(30))
    assert r.status_code == 400, r.text
    assert "WINDOW_OVERLAP" in r.text, r.text
    _publish(api, entry, _drafted(api, entry, "35.00", day(20)))
    r = _draft(api, entry, "36.00", day(20))
    assert r.status_code == 400, r.text
    assert "WINDOW_OVERLAP" in r.text, r.text


@pytest.mark.timeout(120)
def test_a_price_for_new_sales_waits_a_day_for_the_return(api, entry, day):
    """The return keeps the earlier money for existing subscriptions, and the refusal says so."""
    _publish(api, entry, _drafted(api, entry, "30.00", day(1)))
    _publish(api, entry, _drafted(api, entry, "20.00", day(10), day(20)))
    r = _draft(api, entry, "35.00", day(20), eligibility="new")
    assert r.status_code == 400, r.text
    [violation] = r.json()["context"]["field_violations"]
    assert (violation["field"], violation["reason"]) == ("effective_from", "WINDOW_OVERLAP")
    assert "use eligibility all, or start the price one day later" in violation["description"]
    r = _draft(api, entry, "35.00", day(21), eligibility="new")
    assert r.status_code == 201, r.text
    _publish(api, entry, [r.json()["items"][0]["id"]])
    assert _sells(api, entry, [day(19), day(20), day(21)]) == ["20", "30", "35"]

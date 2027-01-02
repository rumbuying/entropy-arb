from datetime import UTC, datetime, timedelta
from tempfile import TemporaryDirectory
from unittest.mock import patch

import test_bot

mi = {"X": {"mid_px": 100.0, "sz_decimals": 2}}
now = datetime.now(UTC)


def make(td):
    b, _cfg = test_bot.TestCtaBarbell()._make_live_bot(td)
    b.state.update(
        peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0
    )
    b.fetch_bbo = lambda s, m: (99, 101)
    return b


def acct(q):
    return {
        "marginSummary": {"accountValue": "1540"},
        "assetPositions": [{"position": {"coin": "X", "szi": str(q), "entryPx": "100"}}]
        if q
        else [],
    }


def test_cancel_fill_unknown_account():
    with TemporaryDirectory() as td:
        b = make(td)
        order = {"coin": "X", "oid": 7}
        b.info.open_orders.side_effect = [[order], [order], [], [], [], [], []]
        b.exchange.cancel.side_effect = TimeoutError("order filled while cancelling")
        b.info.user_state.side_effect = [
            acct(0),
            TimeoutError("post cancel account unavailable"),
            acct(1),
        ]
        b.check_drawdown_guard(mi, now)
        pending = b.state["pending_flatten"]
        _, p, _ = b.check_drawdown_guard(mi, now + timedelta(seconds=300))
        print(
            "cancel race + failed position check:",
            pending,
            p,
            b.state["pending_flatten"],
            b.exchange.order.call_count,
        )
        assert pending


def test_missing_positions_after_rejection():
    with TemporaryDirectory() as td:
        b = make(td)
        b.info.open_orders.return_value = []
        b.exchange.order.return_value = {
            "status": "ok",
            "response": {"data": {"statuses": [{"error": "rejected"}]}},
        }
        b.info.user_state.side_effect = [
            acct(1),
            acct(1),
            acct(1),
            {"marginSummary": {"accountValue": "1540"}},
            acct(1),
        ]
        b.check_drawdown_guard(mi, now)
        pending = b.state["pending_flatten"]
        _, p, _ = b.check_drawdown_guard(mi, now + timedelta(seconds=300))
        print(
            "missing positions after rejection:",
            pending,
            p,
            b.state["pending_flatten"],
            b.exchange.order.call_count,
        )
        assert pending


def test_existing_live_order():
    with TemporaryDirectory() as td:
        b = make(td)
        b.get_live_account_state = lambda: (1800, {})
        oo = [{"coin": "X", "oid": 5, "side": "B", "sz": "1"}]
        b.info.open_orders.side_effect = lambda a: list(oo)
        b.exchange.cancel.side_effect = TimeoutError("old order still open")
        calls = []

        def order(*args, **kw):
            calls.append((args[0], args[1], args[2], len(oo)))
            oo.append({"coin": "X", "oid": 6})
            return {
                "status": "ok",
                "response": {"data": {"statuses": [{"resting": {"oid": 6}}]}},
            }

        b.exchange.order.side_effect = order
        t = [1000.0]
        with (
            patch("bot.time.time", side_effect=lambda: t[0]),
            patch("bot.time.sleep", side_effect=lambda s: t.__setitem__(0, t[0] + 200)),
        ):
            b._execute_delta_live({"X": 1}, mi)
        print("prior open order on startup:", calls, "open at end:", len(oo))
        assert not calls

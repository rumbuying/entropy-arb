from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import pytest
from repro_cta import make, mi


@pytest.mark.parametrize("target", [0.0, 1.0])
def test_no_delta_with_leftover_order(target):
    with TemporaryDirectory() as td:
        b = make(td)
        b.fetch_meta_and_ctxs = lambda: (mi, ["X"])
        b.fetch_candles_universe = lambda *args: {}
        b.get_live_account_state = lambda: (1800.0, {"X": target} if target else {})
        book = [{"coin": "X", "oid": 123, "side": "B", "sz": "1"}]
        b.info.open_orders.side_effect = lambda _: list(book)

        def cancel(sym, oid):
            if sym == "X" and oid == 123:
                book.clear()
            return {"status": "ok"}

        b.exchange.cancel.side_effect = cancel
        plan = SimpleNamespace(
            w_net={"X": 100 / 1800} if target else {},
            last_close={},
            new_longs=["X"] if target else [],
            new_shorts=[],
            eligible_symbols=["X"],
            gross_lev=target * 100 / 1800,
            net_lev=target * 100 / 1800,
        )
        with patch("bot.compute_signals_and_targets", return_value=plan):
            b.run_rebalance(True, "test")
        print(
            "target",
            target,
            "queries",
            b.info.open_orders.call_count,
            "open",
            len(book),
            "slot",
            b.state.get("last_rebal_slot"),
        )
        assert not book
        assert b.exchange.order.call_count == 0

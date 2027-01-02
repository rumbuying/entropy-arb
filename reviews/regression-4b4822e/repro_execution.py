from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import pytest
from repro_cta import make, mi


@pytest.mark.parametrize("phase", ["above_limit", "before_first_order", "before_ioc"])
def test_fresh_equity_during_execution(phase):
    with TemporaryDirectory() as td:
        bot = make(td)
        bot.fetch_meta_and_ctxs = lambda: (mi, ["X"])
        bot.fetch_candles_universe = lambda *args: {}
        bot.info.open_orders.return_value = []
        position = 0.0
        equity = 1800.0
        readings = []
        orders = []

        def fetch_signals(*args, **kwargs):
            nonlocal equity
            if phase == "before_first_order":
                equity = 1550.0
            return SimpleNamespace(
                w_net={"X": 100 / 1800},
                last_close={},
                new_longs=["X"],
                new_shorts=[],
                eligible_symbols=["X"],
                gross_lev=100 / 1800,
                net_lev=100 / 1800,
            )

        def account():
            readings.append(equity)
            return equity, {"X": position} if position else {}

        def order(symbol, buy, size, px, order_type, **kw):
            nonlocal position, equity
            tif = order_type["limit"]["tif"]
            orders.append((tif, readings[-1], kw.get("reduce_only", False)))
            if tif == "Alo":
                equity = 1551.0 if phase == "above_limit" else 1550.0
                return {
                    "status": "ok",
                    "response": {"data": {"statuses": [{"error": "Post only"}]}},
                }
            position += size if buy else -size
            filled = {"totalSz": str(size), "avgPx": str(px)}
            return {
                "status": "ok",
                "response": {"data": {"statuses": [{"filled": filled}]}},
            }

        bot.get_live_account_state = account
        bot.exchange.order.side_effect = order
        with patch("bot.compute_signals_and_targets", side_effect=fetch_signals):
            bot.run_rebalance(True, "test")
        print(
            phase, readings, orders, "halted", bot.state.get("halted"), "net", position
        )
        if phase == "above_limit":
            assert not bot.state.get("halted") and position == 1
        else:
            assert not any(eq <= 1550 and not reduce for _, eq, reduce in orders)
            assert bot.state.get("halted") and position == 0

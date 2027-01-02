from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import pytest
from repro_cta import make, mi


@pytest.mark.parametrize("equity", [1551.0, 1550.0, 1540.0])
def test_drawdown_after_cancel(equity):
    with TemporaryDirectory() as td:
        bot = make(td)
        bot.fetch_meta_and_ctxs = lambda: (mi, ["X"])
        bot.fetch_candles_universe = lambda *args: {}
        book = [{"coin": "X", "oid": 7, "side": "B", "sz": "1"}]
        bot.info.open_orders.side_effect = lambda addr: list(book)
        position = 0.0
        bot.get_live_account_state = lambda: (
            1800.0 if book else equity,
            {"X": position} if position else {},
        )

        def cancel(symbol, oid):
            book.clear()
            return {"status": "ok"}

        def order(symbol, buy, size, px, order_type, **kw):
            nonlocal position
            if order_type["limit"]["tif"] == "Alo":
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

        bot.exchange.cancel.side_effect = cancel
        bot.exchange.order.side_effect = order
        plan = SimpleNamespace(
            w_net={"X": 100 / 1800},
            last_close={},
            new_longs=["X"],
            new_shorts=[],
            eligible_symbols=["X"],
            gross_lev=100 / 1800,
            net_lev=100 / 1800,
        )
        with patch("bot.compute_signals_and_targets", return_value=plan):
            bot.run_rebalance(True, "test")
        print(
            "equity",
            equity,
            "halted",
            bot.state.get("halted"),
            "net",
            position,
            "order_count",
            bot.exchange.order.call_count,
        )
        assert not book
        if equity <= 1550:
            assert bot.state.get("halted") and position == 0
        else:
            assert not bot.state.get("halted") and position == 1

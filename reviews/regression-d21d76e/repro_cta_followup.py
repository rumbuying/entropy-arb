from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

import pytest
from repro_cta import acct, make, mi, now


class EndLoop(BaseException):
    pass


def test_halted_daemon_restart():
    with TemporaryDirectory() as td:
        b = make(td)
        b.state.update(halted=True, pending_flatten=False)
        b._save_state()
        b = make(td)
        assert b.state["halted"] and not b.state["pending_flatten"]
        b.info.open_orders.return_value = []
        b.info.user_state.return_value = acct(0)
        b.fetch_meta_and_ctxs = lambda: (mi, ["X"])
        with (
            patch("bot.signal.signal"),
            patch("bot.time.sleep", side_effect=EndLoop),
            pytest.raises(EndLoop),
        ):
            b.run_daemon()


@pytest.mark.parametrize("filled", [1.0, 0.4, 0.0])
def test_rebalance_preflight_fill(filled):
    with TemporaryDirectory() as td:
        b = make(td)
        b.fetch_meta_and_ctxs = lambda: (mi, ["X"])
        b.fetch_candles_universe = lambda *a: {}
        position = 0.0
        book = [{"coin": "X", "oid": 123, "side": "B", "sz": "1"}]

        def account():
            return 1800.0, {"X": position} if position else {}

        b.get_live_account_state = account
        b.info.open_orders.side_effect = lambda a: list(book)

        def cancel(sym, oid):
            nonlocal position
            for o in book.copy():
                if o["oid"] == oid:
                    if oid == 123:
                        position += filled
                    book.remove(o)
            return {"status": "ok"}

        b.exchange.cancel.side_effect = cancel

        def order(sym, buy, sz, px, order_type, **kw):
            nonlocal position
            if order_type["limit"]["tif"] == "Alo":
                book.append(
                    {
                        "coin": sym,
                        "oid": 456,
                        "side": "B" if buy else "S",
                        "sz": str(sz),
                    }
                )
                return {
                    "status": "ok",
                    "response": {"data": {"statuses": [{"resting": {"oid": 456}}]}},
                }
            position += sz if buy else -sz
            return {
                "status": "ok",
                "response": {
                    "data": {
                        "statuses": [{"filled": {"totalSz": str(sz), "avgPx": str(px)}}]
                    }
                },
            }

        clock = 1000.0

        def advance(seconds):
            nonlocal position, clock
            clock += seconds
            for o in book.copy():
                if o["oid"] == 456:
                    position += float(o["sz"]) * (1 if o["side"] == "B" else -1)
                    book.remove(o)

        b.exchange.order.side_effect = order
        plan = SimpleNamespace(
            w_net={"X": 100 / 1800},
            last_close={},
            new_longs=["X"],
            new_shorts=[],
            eligible_symbols=["X"],
            gross_lev=100 / 1800,
            net_lev=100 / 1800,
        )
        with (
            patch("bot.compute_signals_and_targets", return_value=plan),
            patch("bot.time.time", side_effect=lambda: clock),
            patch("bot.time.sleep", side_effect=advance),
        ):
            b.run_rebalance(True, "test")
        print(
            "preflight old fill",
            filled,
            "new sizes",
            [c.args[2] for c in b.exchange.order.call_args_list],
            "target=1 final",
            position,
        )
        assert position == pytest.approx(1.0)
        assert not book


def test_open_orders_unknown():
    with TemporaryDirectory() as td:
        b = make(td)
        b.info.user_state.return_value = acct(0)
        b.info.open_orders.return_value = None
        b.check_drawdown_guard(mi, now)
        print(
            "invalid open_orders payload: halted",
            b.state["halted"],
            "pending",
            b.state["pending_flatten"],
        )
        assert b.state["pending_flatten"]

import json
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import server


class SnapshotTests(unittest.TestCase):
    def test_readers_do_not_wait_for_a_rebuild(self):
        cached = dict(ts=time.monotonic() - 3, payload=b"previous", portal=b"small")
        with patch.object(server, "_STATE_PAYLOAD_CACHE", cached), patch.object(server, "build_state") as build:
            self.assertEqual(server.state_payload(), b"previous")
            self.assertEqual(server.state_payload(portal=True), b"small")
            build.assert_not_called()
            build.return_value = dict(carry={}, service={}, us_equity_session="", daily={}, logs_tail=["test"])
            server.state_payload(refresh=True)
            self.assertNotIn("logs_tail", json.loads(server.state_payload(portal=True)))
            self.assertEqual(json.loads(server.state_payload())["logs_tail"], ["test"])
            cached["ts"] -= 15
            server.state_payload()
            self.assertEqual(build.call_count, 2)

    def test_incremental_drawdown_matches_full_recalculation(self):
        with tempfile.TemporaryDirectory() as folder, patch.multiple(
                server, LOGS_DIR=Path(folder), _JSONL_INC_CACHE={}, _EQUITY_CACHE={"sig": None}), patch.object(
                server, "_read_ledger_arb_flows", return_value=[]) as flows:
            path = Path(folder) / "equity.jsonl"
            for i, amount in enumerate((500, 585, 420, 520, 510, 600)):
                venues = {"arcus": amount}
                if i >= 2:
                    venues["bulk"] = 40
                row = dict(ts_us=(i+1)*1000000, venues=venues, total_equity_usd=sum(venues.values()))
                if i == 4:
                    flows.return_value = [(4000000.0, "arcus", 100.0)]
                if i == 5:
                    path.rename(path.with_suffix(".old"))
                with path.open("a") as f:
                    print(json.dumps(row), file=f)
                actual = server.parse_equity()
                with patch.object(server, "_EQUITY_CACHE", {"sig": None}):
                    self.assertEqual(actual, server.parse_equity())

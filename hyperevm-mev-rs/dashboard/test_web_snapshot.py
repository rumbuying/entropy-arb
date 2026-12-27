import json
import time
import unittest
from unittest.mock import patch

import server


class DashboardCache(unittest.TestCase):
    def test_read_last_snapshot_until_age_limit(self):
        cache = {"base": {"ts": time.monotonic() - 6, "data": {"ready": True}}}
        with patch.object(server, "_STATE_CACHE", cache), patch.object(
                server, "_read_config", side_effect=RuntimeError("rebuild")):
            self.assertTrue(server.build_chain_state("base")["ready"])
            for options in ({"refresh": True}, {"force": True}):
                with self.assertRaisesRegex(RuntimeError, "rebuild"):
                    server.build_chain_state("base", **options)
            cache["base"]["ts"] -= 20
            with self.assertRaisesRegex(RuntimeError, "rebuild"):
                server.build_chain_state("base")

    def test_encoded_state_has_fresh_extras_and_snapshot_identity(self):
        st = {"watchlist": ["测试"] * 6, "scanner": {"rpc_p50_ms": 10}}
        cached = {"base": {"data": st, "encoded": server._encode(st)}}
        with patch.object(server, "_STATE_CACHE", cached), patch.object(
                server, "edge_summary", side_effect=[{"seq": 1}, {"seq": 2}]) as edge:
            for i, snapshot in enumerate((st, {"new": True}), 1):
                response = json.loads(server._state_payload("base", snapshot, {"seq": i}, False))
                self.assertEqual(response, {**snapshot, "chains_overview": {"seq": i}, "base_edge": {"seq": i}})
            portal = json.loads(server._state_payload("base", st, {}, True))
            self.assertEqual(len(portal["watchlist"]), 4)
            self.assertNotIn("base_edge", portal)
            self.assertEqual(edge.call_count, 2)
            self.assertNotIn("chains_overview", st)

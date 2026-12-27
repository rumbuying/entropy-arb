import unittest
from copy import deepcopy

from edge_service import cursor, database, metrics, observe, reconcile, save_replay
from test_edge_report import sample


class ServiceTest(unittest.TestCase):
    def setUp(self):
        self.db = database(":memory:")
        self.addCleanup(self.db.close)
        self.replay = sample()
        self.replay["observed_ms"] = 900000
        fifth = deepcopy(self.replay["samples"][0])
        fifth.update(block=15, block_hash="c")
        self.replay["samples"].append(fifth)
        self.event = dict(market="Btc", block=10, hash="a", kind="morpho")
        self.live = dict(self.replay, mode="shadow", trigger=dict(self.event, kind="swap"),
                         samples=self.replay["samples"][:2], head_after_quote=11, first_pass_ms=110)
        self.scan = dict(mode="scan", to=11, safe=12, events=[self.event])
        self.scan["from"] = 9

    def test_confirm_reclassify_dedupe_and_check_route(self):
        observe(self.db, self.live, 900)
        self.assertEqual(metrics(self.db, 905)["live"], 0)
        reconcile(self.db, self.scan, 910)
        save_replay(self.db, 10, "a", self.replay)
        reconcile(self.db, self.scan, 920)
        stats = metrics(self.db, 921)
        self.assertEqual(stats["live"], 1)
        self.assertEqual(stats["liquidation_candidates"], 1)
        self.assertEqual(stats["p50"], 110)
        self.assertEqual(stats["b1"], 0)
        self.assertEqual(stats["b5"], 1)
        self.assertEqual(stats["head_pass"], 0)
        self.assertEqual(cursor(self.db), (11, 910))
        self.assertEqual(metrics(self.db, 90000)["live"], 0)

    def test_gap_replayed_separately(self):
        reconcile(self.db, self.scan, 910)
        observe(self.db, self.live, 911)
        self.assertEqual(metrics(self.db, 920)["pending"], 1)
        save_replay(self.db, 10, "a", self.replay)
        stats = metrics(self.db, 921)
        self.assertEqual(stats["backfill"], 1)
        self.assertEqual(stats["replay_candidates"], 1)
        self.assertEqual(stats["candidates"], 0)
        self.assertEqual(stats["b5"], 0)

    def test_reorg(self):
        observe(self.db, self.live, 900)
        reconcile(self.db, self.scan, 910)
        self.event["hash"] = "replacement"
        reconcile(self.db, self.scan, 920)
        self.assertEqual(metrics(self.db, 921)["live"], 0)
        with self.assertRaises(ValueError):
            save_replay(self.db, 10, "replacement", self.replay)
        observe(self.db, dict(mode="invalidation", block=10, hash="a"), 922)
        self.assertEqual(metrics(self.db, 923)["pending"], 1)
        reconcile(self.db, dict(self.scan, events=[]), 925)
        self.assertEqual(metrics(self.db, 926)["pending"], 0)

    def test_cursor_atomic_and_no_gap(self):
        reconcile(self.db, self.scan, 910)
        with self.assertRaises(ValueError):
            reconcile(self.db, dict(self.scan, to=12, events=[dict(self.event, block=13)]), 920)
        self.assertEqual(cursor(self.db), (11, 910))
        self.assertEqual(metrics(self.db, 921)["pending"], 1)
        with self.assertRaises(ValueError):
            reconcile(self.db, dict(self.scan, **{"from": 14, "to": 15, "safe": 15}), 930)

    def test_quote_mismatch(self):
        with self.assertRaises(ValueError):
            observe(self.db, dict(self.live, trigger=dict(self.event, hash="bad")), 900)
        self.live["samples"][0]["rows"] = []
        with self.assertRaises(ValueError):
            observe(self.db, self.live, 901)

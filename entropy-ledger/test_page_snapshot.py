import json
import unittest
from unittest.mock import Mock, patch

import server


class PageSnapshotTests(unittest.TestCase):
    def setUp(self):
        self.store = Mock()
        self.store.get_summary.return_value = {"amount": 1}
        self.store.query_periods.return_value = {"periods": []}
        self.store.list_cash_flows.return_value = [{"id": 2}]
        self.store.get_daily_report.return_value = {"date": "today"}
        mock = patch.multiple(server, STORE=self.store, _PAGE_SNAPSHOT=None)
        mock.start()
        self.addCleanup(mock.stop)
        server._publish_page_snapshot()

    def test_exact_query_and_expiry(self):
        read = server._page_payload
        self.assertEqual(json.loads(read("/api/cashflows", {"limit":["100"]}))["cash_flows"][0]["id"], 2)
        self.assertIsNone(read("/api/cashflows", {}))
        self.assertIsNone(read("/api/daily-report", {"date":["yesterday"]}))
        self.assertIsNone(read("/api/periods", {"start":["2025-01-01"]}))
        self.assertIsNone(read("/api/periods", {"granularity":["year"]}))
        with patch.object(server, "today_cst", return_value="2099-01-01"):
            self.assertIsNone(read("/api/summary", {}))
        with patch.object(server.time, "monotonic", return_value=server._PAGE_SNAPSHOT[1]+1000):
            self.assertIsNone(read("/api/summary", {}))

    def test_change_and_reporting_error(self):
        self.store.get_summary.return_value = {"amount": 3}
        self.assertTrue(server._change_flow(lambda: True))
        self.assertEqual(json.loads(server._page_payload("/api/summary", {}))["amount"], 3)
        self.store.rebuild_daily_ledger.assert_called_once()
        self.store.get_daily_report.side_effect = ValueError()
        self.assertTrue(server._change_flow(lambda: True))
        self.assertIsNone(server._page_payload("/api/summary", {}))

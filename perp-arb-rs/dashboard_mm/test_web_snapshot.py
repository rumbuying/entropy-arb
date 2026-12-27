import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import server


class TailTest(unittest.TestCase):
    def test_partial_utf8_and_large_rows(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "data"
            path.write_text('{"i":0}\n{"a":"' + "字"*30000 + '"}\n\ninvalid\n{"i":2}\n{')
            self.assertEqual(server._read_jsonl_tail(path, 2), [{"a": "字"*30000}, {"i": 2}])
            self.assertEqual(server._read_jsonl_tail(path, 0), [])

    def test_portal_omits_logs(self):
        with patch.object(server, "_read_jsonl_tail") as read, patch.object(server, "_read_service_status", return_value={}):
            self.assertNotIn("fills", server._build_api_state(portal=True))
            read.assert_not_called()

    def test_snapshot_reuse_refresh_and_expiry(self):
        with patch.object(server, "_snapshot", {}) as cache, patch.object(
                server, "_build_api_state", side_effect=[{"i": i} for i in range(3)]) as build:
            self.assertEqual(json.loads(server._state_payload()), {"i": 0})
            self.assertEqual(json.loads(server._state_payload()), {"i": 0})
            server._state_payload(refresh=True)
            self.assertEqual(json.loads(server._state_payload()), {"i": 1})
            cache["ts"] -= 5
            self.assertEqual(json.loads(server._state_payload()), {"i": 2})
            self.assertEqual(build.call_count, 3)

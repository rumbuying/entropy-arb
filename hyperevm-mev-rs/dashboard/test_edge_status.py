import json
import tempfile
import time
import unittest
from pathlib import Path

from server import edge_summary


class EdgeStatus(unittest.TestCase):
    def test_missing_stale_and_safe_fields(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "status.json"
            self.assertIsNone(edge_summary(path))
            for content in ("{", "null", "[]", '{"ts":1,"height":2,"warnings":[]}'):
                path.write_text(content)
                self.assertIsNone(edge_summary(path))
            data = dict(ts=int(time.time()), height=123, warnings=["订阅中断"])
            path.write_text(json.dumps(dict(data, private="hidden")))
            self.assertEqual(edge_summary(path), data)

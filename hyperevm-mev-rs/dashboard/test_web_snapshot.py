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

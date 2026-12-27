import json
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

try:
    import edge_live as live
except ModuleNotFoundError as err:
    if err.name not in ("eth_account", "eth_utils", "requests"):
        raise
    raise unittest.SkipTest("pilot tests require production Python dependencies")

from test_edge_report import sample


def signal():
    record = sample()
    now = int(time.time()*1000)
    block_hash = "0x" + "23"*32
    record.update(mode="shadow", head_after_quote=10, observed_ms=now)
    record["trigger"].update(hash=block_hash, kind="morpho")
    first = record["samples"][0]
    first.update(block_hash=block_hash, eth_usdc=1700)
    first["rows"].extend([dict(status="below_gate", gross_usdc=-1)] * 4)
    record["samples"] = [first]
    return record


class PilotTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        p = live.Pilot.__new__(live.Pilot)
        p.key = live.Account.create()
        p.path = Path(tmp.name)/"pilot.json"
        p.contract = live.to_checksum_address("0x" + "17"*20)
        p.rpc = Mock()
        p.status, p.trades, p.last_check = "armed", [], time.monotonic()
        self.p = p
        self.event = signal()
        self.header = dict(number="0xa", hash=self.event["trigger"]["hash"],
                           timestampMs=hex(self.event["observed_ms"]), baseFeePerGas=hex(6000000))
        self.val = lambda n: "0x" + ("%064x" % n)
        self.batch = ["0x2105", self.header, "0x1", hex(live.MAX_COST),
                      self.val(1500000000), self.val(0), self.val(5000000)]
        p.rpc.batch.return_value = self.batch

    def reject(self):
        with self.assertRaises(live.Guard):
            self.p.execute(self.event)
        self.p.rpc.send.assert_not_called()

    def test_replay_or_incomplete_or_stale(self):
        for mode in ("replay", "scan", "incomplete"):
            self.event["mode"] = mode
            self.reject()
        self.event["mode"] = "shadow"
        self.event["observed_ms"] -= 1000
        self.reject()

    def test_wrong_chain_nonce_fee_or_fork(self):
        for i, bad in [(0,"0x1"), (2,"0x2"), (3,"0x1"), (4,self.val(10**16)),
                       (5,self.val(10**16)), (6,self.val(2000000))]:
            old, self.batch[i] = self.batch[i], bad
            self.reject()
            self.batch[i] = old
        self.header["hash"] = "0x" + "11"*32
        self.reject()

    def test_unknown_broadcast_is_durable(self):
        self.p.rpc.send.side_effect = TimeoutError
        with self.assertRaises(TimeoutError):
            self.p.execute(self.event)
        self.assertEqual(self.p.status, "pending")
        self.assertEqual(json.loads(self.p.path.read_text()), self.p.trades)
        with self.assertRaises(live.Guard):
            self.p.execute(self.event)
        self.p.rpc.send.assert_called_once()

    def test_revert_stops_and_does_not_repeat(self):
        self.p.execute(self.event)
        receipt = {"status":"0x0", "from":self.p.key.address, "to":self.p.contract,
                   "transactionHash":self.p.trades[0]["hash"], "blockNumber":"0xc",
                   "l1Fee":"0x5", "effectiveGasPrice":"0xa", "gasUsed":"0x20"}
        self.p.rpc.batch.return_value = [receipt, "0x18"]
        with patch.object(live, "verify"):
            self.p.refresh()
        self.assertEqual(self.p.status, "stopped")
        self.assertEqual(self.p.trades[0]["cost"], 325)
        with self.assertRaises(live.Guard):
            self.p.execute(self.event)
        self.p.rpc.send.assert_called_once()

    def test_pilot_limit(self):
        self.p.trades = [dict(state="settled", block=1)] * live.LIMIT
        with patch.object(live, "verify"):
            self.p.refresh()
        self.assertEqual(self.p.status, "completed")
        self.reject()

    def test_stale_followup(self):
        self.event["head_after_quote"] = 11
        self.reject()

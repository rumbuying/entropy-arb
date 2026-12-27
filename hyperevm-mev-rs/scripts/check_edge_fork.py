"""Exercise the signed pilot against an isolated Anvil fork using a disposable test key."""
import json
import os
import subprocess
import tempfile
import time
from pathlib import Path
from unittest.mock import patch

import edge_live as live
from edge_live import Account, Pilot, RPC, check, transaction, txid, verify, keccak


def run():
    code = json.loads(Path("contracts/out/BaseEdge.sol/BaseEdge.json").read_text())["bytecode"]["object"]
    check(keccak(hexstr=code).hex() == live.INIT, "init")
    proc = subprocess.Popen(["anvil", "--host", "127.0.0.1", "--port", "19372", "--accounts", "0",
                             "--fork-url", live.RPC_URL, "--fork-block-number", "65502081",
                             "--chain-id", "8453", "--silent"], stdout=subprocess.DEVNULL)
    try:
        with tempfile.TemporaryDirectory() as tmp, patch.object(live, "RPC_URL", "http://127.0.0.1:19372"):
            rpc = RPC()
            for _ in range(40):
                time.sleep(.25)
                check(proc.poll() is None, "anvil exited")
                try:
                    if rpc.call("eth_chainId") == "0x2105":
                        break
                except Exception:
                    continue
            check(proc.poll() is None, "anvil")
            key = Account.create()
            rpc.call("anvil_setBalance", key.address, hex(300_000_000_000_000))
            signed = key.sign_transaction(transaction(0, 1100000, 50000000, data=code))
            rpc.send(signed)
            for i in range(20):
                time.sleep(.25)
                try:
                    receipt = rpc.call("eth_getTransactionReceipt", txid(signed))
                    if receipt:
                        break
                except live.Guard:
                    if i == 19:
                        raise
            check(receipt["status"] == "0x1", "deploy")
            contract = receipt["contractAddress"]
            verify(rpc, contract, key.address)
            print("fork deploy gas", int(receipt["gasUsed"], 16))
            pilot = Pilot.__new__(Pilot)
            pilot.rpc, pilot.key, pilot.contract = rpc, key, live.to_checksum_address(contract)
            pilot.trades, pilot.path = [], Path(tmp) / "ledger.json"
            pilot.refresh()
            check(pilot.status == "armed", "pilot not armed")
            header = rpc.call("eth_getBlockByNumber", "latest", False)
            b = int(header["number"], 16)
            rows = [dict(status="candidate" if size == 2500 and buy == "Aero" else "below_gate",
                         route=dict(input=size*10**6, buy=buy, sell=sell),
                         gross_usdc=11.39068, scenario_net_usd=9.2)
                    for size in [100, 500, 2500] for buy, sell in [("Aero","Uni"), ("Uni","Aero")]]
            event = dict(mode="shadow", trigger=dict(block=b, hash=header["hash"], market="Btc", kind="swap"),
                         samples=[dict(block=b, block_hash=header["hash"], market="Btc", eth_usdc=1600,
                                       quote_ms=55, rows=rows)], head_after_quote=b, observed_ms=0)
            original = rpc.batch

            def local_batch(calls):
                out = original(calls)
                for (method, _), result in zip(calls, out):
                    # Anvil omits Base millisecond timestamps and L1 receipt fields.
                    if method == "eth_getBlockByNumber":
                        result.setdefault("timestampMs", "0x0")
                    if method == "eth_getTransactionReceipt" and result:
                        result.setdefault("l1Fee", "0x0")
                return out

            rpc.batch = local_batch
            with patch.object(live, "age_ms", lambda _: 20):
                pilot.execute(event)
            check(pilot.status == "pending", "pending")
            time.sleep(1)
            rpc.call("anvil_mine", "0xb")
            pilot.refresh()
            check(pilot.status == "armed" and pilot.trades[0]["profit"] == 11390680, "settle")
            print("fork trade", pilot.trades[0]["state"], pilot.trades[0]["profit"])
    finally:
        proc.terminate()
        proc.wait(timeout=10)


if __name__ == "__main__":
    run()

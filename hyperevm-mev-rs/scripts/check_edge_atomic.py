"""Read-only archive verification of the compiled runtime against the research cohort."""
import csv
import json
from decimal import Decimal
from pathlib import Path

from edge_live import GAS, RUNTIME, RPC, Guard, check, execution_data, keccak, word


def run():
    runtime = json.loads(Path("contracts/out/BaseEdge.sol/BaseEdge.json").read_text())["deployedBytecode"]["object"]
    check(keccak(hexstr=runtime).hex() == RUNTIME, "compile")
    rpc = RPC()
    sender = "0x" + "17" * 20
    target = "0x" + "35" * 20
    override = {target: {"code": runtime, "stateDiff": {"0x" + "00"*32: "0x" + "00"*12 + sender[2:]}}}
    passed = {0: 0, 1: 0, 5: 0}
    cases = 0
    with open("reports/2026-12-27-edge/cbbtc.csv") as stream:
        for row in csv.DictReader(stream):
            if not int(row["candidate_count"]):
                continue
            b = int(row["block"])
            data = execution_data(dict(row, block=b, input_usdc=float(row["input_usdc"])))
            call = {"from": sender, "to": target, "data": data, "gas": hex(GAS)}
            for offset, name in [(0, "gross_usdc"), (1, "b1_gross"), (5, "b5_gross")]:
                expected = int(Decimal(row[name]) * 10**6)
                try:
                    profit = word(rpc.call("eth_call", call, hex(b + offset), override))
                except Guard as e:
                    if str(e) != "simulation_reverted" or (offset <= 3 and expected >= 2250000):
                        raise
                else:
                    check(offset <= 3 and profit == expected and profit >= 2250000, "unexpected result")
                    passed[offset] += 1
                cases += 1
    print("Archive checks", cases, "settled", passed)
    check(cases == 33 and passed == {0: 11, 1: 3, 5: 0}, "cohort")


if __name__ == "__main__":
    run()

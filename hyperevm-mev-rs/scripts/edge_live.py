"""Capped Base pilot. Only a fresh, verified WS quote can enter the signing path."""
import json
import os
import time
from pathlib import Path

import requests
from eth_account import Account
from eth_utils import keccak, to_checksum_address

from edge_report import select

RPC_URL = "https://base-rpc.publicnode.com"
OWNER = "0x5ba92fbcF76cD31B0eC03490dBc497b0A881186d"
GPO = "0x420000000000000000000000000000000000000F"
RUNTIME = "7d38d9757876084af91632bc7330c1f3495d0d6384826d4d6e2035fddddd9eea"
INIT = "33a07ea47ea302c270b46200446cd9137933f200147efaeba9ff403c5113fb70"
FLOOR = 2_250_000
TIP = 20_000_000
GAS = 700_000
MAX_COST = 25_000_000_000_000
LIMIT = 5
SETTLED = "0x" + keccak(text="Settled(bool,uint256,uint256)").hex()


class Guard(Exception):
    pass


def check(ok, message):
    if not ok:
        raise Guard(message)


def selector(sig):
    return keccak(text=sig)[:4].hex()


def calldata(sig, *nums):
    return "0x" + selector(sig) + "".join(int(n).to_bytes(32, "big").hex() for n in nums)


def word(x):
    check(isinstance(x, str) and len(x) == 66 and x.startswith("0x"), "abi")
    return int(x, 16)


def age_ms(start):
    return int(time.time() * 1000) - start


class RPC:
    def __init__(self):
        self.session = requests.Session()
        self.session.trust_env = False

    def batch(self, calls):
        body = [dict(jsonrpc="2.0", id=i, method=m, params=p) for i, (m, p) in enumerate(calls)]
        reply = self.session.post(RPC_URL, json=body, timeout=4, allow_redirects=False)
        check(reply.status_code == 200, "http")
        records = reply.json()
        check(isinstance(records, list) and len(records) == len(body), "batch")
        by_id = {r["id"]: r for r in records}
        out = []
        for i, (method, _) in enumerate(calls):
            r = by_id[i]
            if "error" in r:
                if method == "eth_call" and "revert" in str(r["error"]).lower():
                    raise Guard("simulation_reverted")
                raise Guard("rpc_" + method)
            out.append(r["result"])
        return out

    def call(self, method, *params):
        return self.batch([(method, list(params))])[0]

    def send(self, signed):
        # Exactly one POST. Never re-sign, replace, redirect or retry a broadcast.
        body = dict(jsonrpc="2.0", id=1, method="eth_sendRawTransaction",
                    params=["0x" + signed.raw_transaction.hex()])
        reply = self.session.post(RPC_URL, json=body, timeout=6, allow_redirects=False)
        check(reply.status_code == 200 and reply.json().get("result") == txid(signed),
              "broadcast_unconfirmed")


def txid(signed):
    return "0x" + signed.hash.hex()


def fee_calls(length, gas):
    return [("eth_call", [{"to": GPO, "data": calldata(sig, arg)}, "latest"])
            for sig, arg in [("getL1FeeUpperBound(uint256)", length), ("getOperatorFee(uint256)", gas)]]


def fees(header, l1, operator, gas, limit):
    base = int(header["baseFeePerGas"], 16)
    check(base > 0 and word(l1) > 0, "fee_oracle")
    ceiling = (5 * base + 3) // 4 + TIP
    budget = ceiling * gas + 2 * (word(l1) + word(operator))
    check(budget <= limit, "gas_limit")
    return ceiling, budget


def transaction(nonce, gas, ceiling, to=None, data="0x", value=0):
    tx = dict(type=2, chainId=8453, nonce=nonce, gas=gas, value=value, data=data,
              maxPriorityFeePerGas=TIP, maxFeePerGas=ceiling)
    if to:
        tx["to"] = to
    return tx


def verify(rpc, contract, sender):
    chain, code, operator, dst, wallet_code = rpc.batch([
        ("eth_chainId", []), ("eth_getCode", [contract, "latest"]),
        ("eth_call", [{"to": contract, "data": calldata("operator()")}, "latest"]),
        ("eth_call", [{"to": contract, "data": calldata("BENEFICIARY()")}, "latest"]),
        ("eth_getCode", [sender, "latest"])])
    check(chain == "0x2105" and keccak(hexstr=code).hex() == RUNTIME, "code")
    check(word(operator) == int(sender, 16) and word(dst) == int(OWNER, 16)
          and sender.lower() != OWNER.lower() and wallet_code == "0x", "identity")


def choose(record):
    check(record["mode"] == "shadow" and record["trigger"]["kind"] in ("morpho", "aave", "swap"),
          "source")
    r = select(record)
    check(r["market"] == "Btc" and r["block_hash"] == record["trigger"]["hash"]
          and r["initial_quotes"] == 6 and r["candidate_count"], "quote")
    check(0 <= record["head_after_quote"] - r["block"] <= 1, "moved")
    if record["head_after_quote"] != r["block"]:
        check(r.get("head_status") == "candidate" and r["head_block"] == record["head_after_quote"],
              "expired")
    check({r["buy"], r["sell"]} == {"Uni", "Aero"} and r["input_usdc"] in (100, 500, 2500),
          "route")
    check(r["scenario_net_usd"] >= 2 and r["gross_usdc"] >= 2.25
          and 0 < record["samples"][0]["eth_usdc"] < 5000, "economics")
    return r


def execution_data(r):
    return calldata("execute(bool,uint256,uint256,bytes32)", r["buy"] == "Aero",
                    int(r["input_usdc"]) * 10**6, r["block"], word(r["block_hash"]))


def actual_fee(receipt):
    return (int(receipt["gasUsed"], 16) * int(receipt["effectiveGasPrice"], 16)
            + int(receipt["l1Fee"], 16) + int(receipt.get("operatorFee", "0x0"), 16))


def save(path, data):
    tmp = path.with_suffix(".tmp")
    with tmp.open("w") as stream:
        json.dump(data, stream, allow_nan=False)
        stream.flush()
        os.fsync(stream.fileno())
    tmp.replace(path)
    fd = os.open(path.parent, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


class Pilot:
    def __init__(self, state):
        config = json.loads(Path("pilot.json").read_text())
        self.contract = to_checksum_address(config["contract"])
        self.key = Account.from_key((Path(os.environ["CREDENTIALS_DIRECTORY"]) / "edge.key").read_bytes())
        check(self.key.address == config["sender"] and self.key.address != OWNER, "sender")
        self.rpc = RPC()
        self.path = state / "pilot-ledger.json"
        self.trades = json.loads(self.path.read_text()) if self.path.exists() else []
        self.status = "checking"
        self.last_check = 0
        self.last_skip = ""
        self.balance = 0

    def stats(self):
        return dict(pilot=self.status, attempts=len(self.trades),
                    successes=sum(t["state"] == "settled" for t in self.trades),
                    last_tx=self.trades[-1]["hash"] if self.trades else "",
                    profit_raw=sum(t.get("profit", 0) for t in self.trades),
                    spent_wei=sum(t.get("cost", 0) for t in self.trades),
                    gas_wei=self.balance, last_skip=self.last_skip)

    def refresh(self):
        self.status = "checking"
        verify(self.rpc, self.contract, self.key.address)
        if self.trades and self.trades[-1]["state"] == "pending":
            self.confirm(self.trades[-1])
        if any(t["state"] != "settled" for t in self.trades):
            self.status = "pending" if self.trades[-1]["state"] == "pending" else "stopped"
            return
        if len(self.trades) >= LIMIT:
            self.status = "completed"
            return
        addr = self.key.address
        nonce, pending, balance = self.rpc.batch([
            ("eth_getTransactionCount", [addr, "latest"]), ("eth_getTransactionCount", [addr, "pending"]),
            ("eth_getBalance", [addr, "latest"])])
        self.balance = int(balance, 16)
        check(self.balance >= MAX_COST and int(nonce, 16) == int(pending, 16) == 1 + len(self.trades),
              "nonce_or_balance")
        self.last_check = time.monotonic()
        self.status = "armed"

    def confirm(self, trade):
        receipt, head = self.rpc.batch([("eth_getTransactionReceipt", [trade["hash"]]),
                                        ("eth_blockNumber", [])])
        if not receipt or int(head, 16) < int(receipt["blockNumber"], 16) + 10:
            return
        check(receipt["transactionHash"] == trade["hash"] and
              receipt["to"].lower() == self.contract.lower() and
              receipt["from"].lower() == self.key.address.lower(), "receipt")
        trade.update(cost=actual_fee(receipt), state="stopped")
        if receipt["status"] == "0x1":
            logs = [log for log in receipt["logs"] if log["address"].lower() == self.contract.lower()
                    and log["topics"] == [SETTLED]]
            if len(logs) == 1 and len(logs[0]["data"]) == 194:
                data = logs[0]["data"][2:]
                if int(data[:64], 16) == trade["aero"] and int(data[64:128], 16) == trade["amount"]:
                    trade["profit"] = int(data[128:], 16)
                    if trade["profit"] >= FLOOR and trade["cost"] <= MAX_COST:
                        trade["state"] = "settled"
        save(self.path, self.trades)

    def execute(self, record):
        check(self.status == "armed" and time.monotonic() - self.last_check < 60
              and len(self.trades) < LIMIT and all(t["state"] == "settled" for t in self.trades), "paused")
        r = choose(record)
        check(0 <= age_ms(record["observed_ms"]) <= 400, "delay")
        check(not self.trades or r["block"] > self.trades[-1]["block"] + 50, "cooldown")
        addr = self.key.address
        data = execution_data(r)
        call = dict(to=self.contract, data=data, gas=hex(GAS), **{"from": addr})
        chain, header, nonce, balance, l1, operator, simulated = self.rpc.batch([
            ("eth_chainId", []), ("eth_getBlockByNumber", ["latest", False]),
            ("eth_getTransactionCount", [addr, "pending"]), ("eth_getBalance", [addr, "latest"]),
            *fee_calls(400, GAS), ("eth_call", [call, "latest"])])
        delta = int(header["number"], 16) - r["block"]
        check(chain == "0x2105" and 0 <= delta <= 1 and
              (header["hash"] if delta == 0 else header["parentHash"]) == r["block_hash"], "fork")
        check(-200 <= age_ms(int(header["timestampMs"], 16)) <= 500, "stale")
        check(int(nonce, 16) == 1 + len(self.trades) and int(balance, 16) >= MAX_COST, "account")
        ceiling, budget = fees(header, l1, operator, GAS, MAX_COST)
        check(word(simulated) >= FLOOR, "simulation")
        tx = transaction(int(nonce, 16), GAS, ceiling, self.contract, data)
        signed = self.key.sign_transaction(tx)
        check(len(signed.raw_transaction) <= 400 and 0 <= age_ms(record["observed_ms"]) <= 450, "delay")
        self.status = "pending"
        self.trades.append(dict(block=r["block"], hash=txid(signed), amount=int(r["input_usdc"])*10**6,
                                aero=r["buy"] == "Aero", budget=budget, state="pending"))
        save(self.path, self.trades)
        print("Base edge submitting", txid(signed))
        self.rpc.send(signed)

"""Summarize base_edge JSONL by market/block. Never select a route using future outcomes."""
import argparse
import csv
import json
from collections import Counter
from pathlib import Path


def identity(row):
    r = row["route"]
    return r["input"], r["buy"], r["sell"]


def select(record):
    snapshots = record["samples"]
    trigger = record["trigger"]
    initial = snapshots[0]
    if initial["block"] != trigger["block"] or initial["market"] != trigger["market"]:
        raise ValueError("trigger mismatch")
    candidates = [r for r in initial["rows"] if r["status"] == "candidate"]
    # ONE route per block. The same size, buy and sell venues must pass again.
    pick = max(candidates, key=lambda r: r["scenario_net_usd"], default=None)
    row = dict(block=initial["block"], market=initial["market"], block_hash=initial["block_hash"],
               candidate_count=len(candidates), quote_ms=initial["quote_ms"])
    gross = [r["gross_usdc"] for r in initial["rows"] if "gross_usdc" in r]
    row["initial_quotes"] = len(gross)
    row["best_gross_usdc"] = max(gross, default=None)
    if pick:
        amount, buy, sell = identity(pick)
        row.update(input_usdc=amount / 1e6, buy=buy, sell=sell, gross_usdc=pick["gross_usdc"],
                   scenario_net_usd=pick["scenario_net_usd"])
    for later in snapshots[1:]:
        if later["market"] != row["market"] or later["block"] <= row["block"]:
            raise ValueError("inconsistent follow-up")
        prefix = "head" if record["mode"] == "shadow" else f'b{later["block"] - row["block"]}'
        row[prefix + "_block"] = later["block"]
        if pick:
            same = [r for r in later["rows"] if identity(r) == identity(pick)]
            if len(same) != 1:
                raise ValueError("missing/duplicate follow-up route")
            row[prefix + "_status"] = same[0]["status"]
            row[prefix + "_gross"] = same[0].get("gross_usdc")
            row[prefix + "_net"] = same[0].get("scenario_net_usd")
    return row


def summarize(records):
    unique, invalid = {}, set()
    counts = Counter()
    for record in records:
        mode = record["mode"]
        counts[mode] += 1
        if mode == "invalidation":
            invalid.add(record["hash"])
        elif mode in ("shadow", "replay"):
            row = select(record)
            key = (row["market"], row["block"], row["block_hash"])
            if key in unique:
                raise ValueError("duplicate market/block. Do not mix overlapping runs")
            unique[key] = (row, Counter(r["status"] for s in record["samples"] for r in s["rows"]))
    result = []
    for row, statuses in unique.values():
        if row["block_hash"] not in invalid:
            result.append(row)
            counts.update(statuses)
    counts["valid_blocks"] = len(result)
    counts["initial_candidates"] = sum(bool(r["candidate_count"]) for r in result)
    for row in result:
        for key, val in row.items():
            if key.endswith("_status"):
                counts[key[:-7] + "_same_route_pass"] += int(val == "candidate")
    return result, counts


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("input", type=Path)
    p.add_argument("--csv", type=Path)
    args = p.parse_args()
    with args.input.open() as stream:
        rows, summary = summarize(json.loads(line) for line in stream if line.strip())
    print(json.dumps(summary, sort_keys=True))
    if args.csv and rows:
        with args.csv.open("w", newline="") as out:
            writer = csv.DictWriter(out, fieldnames=list(dict.fromkeys(k for r in rows for k in r)), lineterminator="\n")
            writer.writeheader()
            writer.writerows(rows)

"""Supervise read-only workers and an optional, separately funded pilot."""
import asyncio
import json
import math
import os
import sqlite3
import time
from pathlib import Path

from edge_report import select

STATE = Path(os.environ.get("STATE_DIRECTORY", "/var/lib/entropy-base-edge"))
CMD = ("./base_edge", "--btc-only", "--swap-min-usdc", "1000")
WINDOW = 1200
OVERLAP = 32


def database(path):
    db = sqlite3.connect(path)
    db.executescript("""
        CREATE TABLE IF NOT EXISTS audit(id INTEGER PRIMARY KEY, height INTEGER, updated INTEGER);
        CREATE TABLE IF NOT EXISTS events(
          block INTEGER PRIMARY KEY, hash TEXT NOT NULL, kind TEXT, confirmed INTEGER DEFAULT 0,
          seen INTEGER, live TEXT, replay TEXT, retry INTEGER DEFAULT 0, attempts INTEGER DEFAULT 0);
    """)
    return db


def cursor(db):
    return db.execute("SELECT height,updated FROM audit WHERE id=1").fetchone() or (0, 0)


def reconcile(db, scan, now):
    start, end = scan["from"], scan["to"]
    previous, updated = cursor(db)
    if (scan["mode"] != "scan" or not 0 < start <= end <= scan["safe"]
            or end - start >= WINDOW or (previous and not start <= previous + 1 <= end + 1)):
        raise ValueError("invalid audit range")
    with db:
        db.execute("UPDATE events SET confirmed=0 WHERE block BETWEEN ? AND ?", (start, end))
        for event in scan["events"]:
            b, h = event["block"], event["hash"]
            if not start <= b <= end or event["market"] != "Btc" or not h:
                raise ValueError("invalid event")
            db.execute("DELETE FROM events WHERE block=? AND hash<>?", (b, h))
            db.execute("""INSERT INTO events(block,hash,kind,seen,confirmed) VALUES (?,?,?,?,1)
                          ON CONFLICT(block) DO UPDATE SET confirmed=1,kind=excluded.kind""",
                       (b, h, event["kind"], now))
        db.execute("DELETE FROM events WHERE block BETWEEN ? AND ? AND confirmed=0", (start, end))
        db.execute("INSERT OR REPLACE INTO audit VALUES(1,?,?)", (end, now if end > previous else updated))
        db.execute("DELETE FROM events WHERE seen<?", (now - 7 * 86400,))
        db.execute("DELETE FROM events WHERE block < (SELECT block FROM events ORDER BY block DESC LIMIT 1 OFFSET 9999)")


def quote_summary(record):
    row = select(record)
    sample = record["samples"][0]
    if row["market"] != "Btc" or not row["initial_quotes"] or not row["block_hash"]:
        raise ValueError("unusable quote")
    row["time"] = (sample.get("timestamp_ms") or record["observed_ms"]) // 1000
    if record["mode"] == "shadow":
        if row["block_hash"] != record["trigger"]["hash"]:
            raise ValueError("wrong fork")
        row["quote_ms"] = record["first_pass_ms"]
        row["head_delta"] = record["head_after_quote"] - row["block"]
        if sample.get("timestamp_ms"):
            row["arrival_ms"] = record["observed_ms"] - sample["timestamp_ms"]
    return row


def observe(db, record, now):
    with db:
        if record["mode"] == "invalidation":
            db.execute("DELETE FROM events WHERE block=? AND hash=?", (record["block"], record["hash"]))
        elif record["mode"] == "shadow":
            row = quote_summary(record)
            b, h = row["block"], row["block_hash"]
            if b <= cursor(db)[0]:
                return  # a late WS delivery is never counted as real time
            db.execute("""INSERT OR REPLACE INTO events(block,hash,kind,seen,live)
                          VALUES (?,?,?,?,?)""", (b, h, record["trigger"]["kind"], now, json.dumps(row)))


def save_replay(db, b, h, record):
    row = quote_summary(record)
    if (record["mode"] != "replay" or row["block"] != b or row["block_hash"] != h
            or row.get("b1_block") != b+1 or row.get("b5_block") != b+5):
        raise ValueError("replay mismatch")
    with db:
        db.execute("UPDATE events SET replay=? WHERE block=? AND hash=? AND confirmed=1",
                   (json.dumps(row), b, h))


def metrics(db, now):
    height, updated = cursor(db)
    data = dict(height=height, audit_ts=updated, live=0, backfill=0, pending=0, liquidations=0,
                swaps=0, candidates=0, b1=0, b5=0, replay_candidates=0, advanced=0,
                partial=0, latest=0, failed=0, liquidation_candidates=0, head_checked=0, head_pass=0, last_candidate=0)
    times, arrivals = [], []
    for b, kind, live, replay, attempts in db.execute(
            "SELECT block,kind,live,replay,attempts FROM events WHERE confirmed=1 AND seen>=?",
            (now - 86400,)):
        row = json.loads(live or replay or "{}")
        if row.get("time", now) < now - 86400:
            continue
        data["latest"] = max(data["latest"], b)
        data["swaps" if kind == "swap" else "liquidations"] += 1
        if not replay:
            data["pending"] += 1
            data["failed"] += int(attempts >= 3)
        if not row:
            continue
        data["partial"] += int(row["initial_quotes"] < 6)
        if not live:
            data["backfill"] += 1
            data["replay_candidates"] += bool(row["candidate_count"])
            continue
        data["live"] += 1
        times.append(row["quote_ms"])
        if "arrival_ms" in row:
            arrivals.append(row["arrival_ms"])
        data["advanced"] += int(row["head_delta"] > 0)
        if not row["candidate_count"]:
            continue
        data["candidates"] += 1
        if b > data["last_candidate"]:
            data.update(last_candidate=b, last_usdc=int(row["input_usdc"]),
                        last_net_cents=round(100*row["scenario_net_usd"]),
                        last_buy_aero=int(row["buy"] == "Aero"))
        data["head_checked"] += "head_status" in row
        data["head_pass"] += row.get("head_status") == "candidate"
        data["liquidation_candidates"] += kind != "swap"
        follow = json.loads(replay or "{}")
        # A retry that picks another route must never validate the real-time choice.
        if all(row[k] == follow.get(k) for k in ("buy", "sell", "input_usdc")):
            for delay in ("b1", "b5"):
                data[delay] += int(follow[delay + "_status"] == "candidate")
    arrivals.sort()
    data["arrival_p50"] = arrivals[(len(arrivals)-1)//2] if arrivals else None
    times.sort()
    for p in (50, 95):
        data[f"p{p}"] = times[math.ceil(len(times)*p/100)-1] if times else None
    return data


async def run_once(*args):
    proc = await asyncio.create_subprocess_exec(*CMD, *args, stdout=asyncio.subprocess.PIPE)
    try:
        out, _ = await asyncio.wait_for(proc.communicate(), 45)
        if proc.returncode:
            raise ValueError("worker failed")
        return json.loads(out)
    finally:
        if proc.returncode is None:
            proc.kill()
            await proc.wait()


async def watch(db, health, signals=None):
    while True:
        proc = await asyncio.create_subprocess_exec(*CMD, "--watch-secs", "0",
                                                    stdout=asyncio.subprocess.PIPE)
        try:
            while True:
                raw = await asyncio.wait_for(proc.stdout.readline(), 55)
                if not raw:
                    break
                event = json.loads(raw)
                mode = event["mode"]
                now = int(time.time())
                if mode in ("ready", "heartbeat"):
                    health["ws_ts"] = now
                elif mode in ("skipped", "incomplete", "interrupted"):
                    health["misses"] += 1
                else:
                    observe(db, event, now)
                    if (signals is not None and mode == "shadow" and event["trigger"]["block"] > cursor(db)[0]
                            and select(event)["candidate_count"] and health.get("pilot") == "armed"
                            and not signals.full() and now - health["ws_ts"] <= 45
                            and now - cursor(db)[1] <= 120 and not health["lag"]):
                        signals.put_nowait(event)
        except (asyncio.TimeoutError, ValueError) as err:
            print("WS observation interrupted", type(err).__name__)
        finally:
            if proc.returncode is None:
                proc.kill()
            await proc.wait()
        health["ws_ts"] = 0
        health["reconnects"] += 1
        print("restarting WS worker", proc.returncode)
        await asyncio.sleep(4)


async def audit(db, health):
    while True:
        start = cursor(db)[0]
        args = ["--discover", "--recent-blocks", str(WINDOW)]
        if start:
            args += ["--since-block", str(max(1, start - OVERLAP + 1))]
        try:
            scan = await run_once(*args)
            reconcile(db, scan, int(time.time()))
            health["lag"] = scan["safe"] - scan["to"]
        except (asyncio.TimeoutError, ValueError) as err:
            health["audit_errors"] += 1
            print("audit failed, retaining cursor", type(err).__name__)
            await asyncio.sleep(20)
            continue
        await asyncio.sleep(5 if health["lag"] else 45)


async def replay(db):
    while True:
        now = int(time.time())
        job = db.execute("""SELECT block,hash FROM events WHERE confirmed=1 AND replay IS NULL
                           AND retry<=? ORDER BY attempts,block DESC LIMIT 1""", (now,)).fetchone()
        if job:
            try:
                save_replay(db, *job, await run_once("--blocks", str(job[0])))
            except (asyncio.TimeoutError, ValueError) as err:
                print("retry replay", job[0], type(err).__name__)
                with db:
                    db.execute("""UPDATE events SET attempts=attempts+1,
                                retry=?+min(3600,60 << min(attempts,6)) WHERE block=? AND hash=?""",
                               (now, *job))
        await asyncio.sleep(5)


async def publish(db, health):
    previous = None
    while True:
        now = int(time.time())
        stats = metrics(db, now)
        warnings = []
        if now - health["ws_ts"] > 45:
            warnings.append("订阅中断")
        if now - stats["audit_ts"] > 120 or health["lag"]:
            warnings.append("区块核对滞后")
        if stats["failed"]:
            warnings.append("复核多次失败")
        if warnings != previous:
            print("Base edge", warnings or "ready")
            previous = warnings
        status = dict(stats, **health, ts=now, warnings=warnings)
        tmp = STATE / "status.tmp"
        tmp.write_text(json.dumps(status, allow_nan=False))
        tmp.replace(STATE / "status.json")
        await asyncio.sleep(5)


async def trade(signals, health):
    # One consumer, no catch-up or retries. A connection error after submission
    # leaves a durable pending entry, preventing competing nonces on restart.
    from edge_live import Pilot, Guard
    pilot = Pilot(STATE)
    while True:
        try:
            await asyncio.to_thread(pilot.refresh)
            health.update(pilot.stats())
            if pilot.status != "armed":
                await asyncio.sleep(5 if pilot.status == "pending" else 60)
                continue
            try:
                signal = await asyncio.wait_for(signals.get(), 35)
            except asyncio.TimeoutError:
                continue
            await asyncio.to_thread(pilot.execute, signal)
            pilot.last_skip = ""
        except Exception as exc:
            pilot.last_skip = str(exc) if isinstance(exc, Guard) else type(exc).__name__
            print("Base pilot guard", pilot.last_skip)
            if pilot.status == "checking":
                await asyncio.sleep(5)
        finally:
            health.update(pilot.stats())


async def main():
    db = database(STATE / "edge.sqlite3")
    health = dict(ws_ts=0, lag=0, misses=0, reconnects=0, audit_errors=0)
    enabled = os.getenv("BASE_EDGE_PILOT") == "base-8453-five"
    health["pilot"] = "checking" if enabled else "off"
    signals = asyncio.Queue(maxsize=1) if enabled else None
    tasks = [watch(db, health, signals), audit(db, health), replay(db), publish(db, health)]
    if enabled:
        tasks.append(trade(signals, health))
    await asyncio.gather(*tasks)


if __name__ == "__main__":
    asyncio.run(main())

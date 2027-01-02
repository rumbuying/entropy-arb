#!/usr/bin/env python3
"""Interactive Telegram query bot (outbound long-polling, zero webhook exposure).

Runs as a lightweight daemon thread inside `entropy-ledger`:
- Strictly whitelists ONLY the configured `TG_CHAT_ID` (ignores all other chats).
- Registers Telegram `/` command menu via `setMyCommands`.
- Supports `/today`, `/yesterday`, `/day YYYY-MM-DD`, `/summary`, `/pos`, `/health`, `/help`
  plus natural Chinese shortcuts (今日/昨日/盈利/总览/余额/持仓/状态/帮助).
"""
from __future__ import annotations

import json
import re
import sys
import threading
import time
import urllib.error
import urllib.request
from typing import Callable

ARB_API_URL = "http://127.0.0.1:9101/api/state"
VOL_API_URL = "http://127.0.0.1:8795/api/status"
GRID_STATUS_URL = "http://127.0.0.1:8789/api/status"
GRID_LIST_URL = "http://127.0.0.1:8789/api/grids"
MEV_OVERVIEW_URL = "http://127.0.0.1:9103/api/overview"
TICK_HEALTH_URL = "http://127.0.0.1:9105/health"

SHORT_VENUE = {
    "hl-arb": "HL-套利",
    "hl-grid": "HL-网格",
    "hl-main": "HL",
    "entropy-io": "HL-IO",
    "hyperliquid": "HL-网格",
    "lighter-main": "Lighter-M",
    "lighter-rh": "Lighter-RH",
    "bulk-arb": "Bulk-Arb",
    "bulk": "Bulk",
    "popdex": "PopDEX",
    "arcus": "Arcus",
    "backpack": "Backpack",
    "ondo": "Ondo",
    "mev-hyperevm": "HyperEVM-清算",
    "mev-base": "Base-清算",
    "mev-arbitrum": "Arbitrum-清算",
}

BOT_COMMANDS = [
    {"command": "today", "description": "今日实时盈利与各大服务明细"},
    {"command": "yesterday", "description": "昨日完整复盘日报"},
    {"command": "summary", "description": "总资产、本月/今年累计与全资金池余额"},
    {"command": "pos", "description": "套利Carry、刷量、网格与多链清算概览"},
    {"command": "mev", "description": "HyperEVM / Base / Arbitrum 多链清算实时状态"},
    {"command": "health", "description": "全部服务健康度、空闲保证金与Gas余额"},
    {"command": "day", "description": "查指定日期复盘 (例: /day 2026-12-19)"},
    {"command": "help", "description": "显示全部查询指令"},
]

DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")


def _http_get_json(url: str, timeout: float = 3.5) -> dict | list | None:
    req = urllib.request.Request(url, headers={"User-Agent": "entropy-tg-bot/1.0"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            if resp.status == 200:
                return json.loads(resp.read().decode("utf-8"))
    except Exception:
        return None
    return None


def _tg_api_post(token: str, method: str, payload: dict, timeout: float = 15.0) -> dict | None:
    url = f"https://api.telegram.org/bot{token}/{method}"
    data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        headers={"Content-Type": "application/json", "User-Agent": "entropy-tg-bot/1.0"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def split_telegram_message(text: str, limit: int = 3900) -> list[str]:
    if len(text) <= limit:
        return [text]
    chunks: list[str] = []
    cur: list[str] = []
    cur_len = 0
    for line in text.splitlines():
        add = len(line) + 1
        if cur and cur_len + add > limit:
            chunks.append("\n".join(cur))
            cur = [line]
            cur_len = len(line)
        else:
            cur.append(line)
            cur_len += add
    if cur:
        chunks.append("\n".join(cur))
    return chunks


def parse_command(raw_text: str) -> tuple[str, str] | None:
    """Parse slash commands or Chinese keywords into `(action, arg)` or None."""
    s = (raw_text or "").strip()
    if not s:
        return None

    # Slash command: `/today`, `/today@MyBot`, `/day 2026-12-19`
    if s.startswith("/"):
        parts = s.split(None, 1)
        cmd = parts[0][1:].split("@", 1)[0].strip().lower()
        arg = parts[1].strip() if len(parts) > 1 else ""
        alias_map = {
            "today": "today",
            "t": "today",
            "pnl": "today",
            "yesterday": "yesterday",
            "y": "yesterday",
            "yday": "yesterday",
            "day": "day",
            "d": "day",
            "date": "day",
            "summary": "summary",
            "s": "summary",
            "bal": "summary",
            "balance": "summary",
            "pos": "pos",
            "p": "pos",
            "positions": "pos",
            "mev": "mev",
            "liq": "mev",
            "liquidation": "mev",
            "health": "health",
            "h": "health",
            "status": "health",
            "help": "help",
            "start": "help",
            "menu": "help",
        }
        action = alias_map.get(cmd)
        if action:
            return action, arg
        return "unknown", cmd

    # Bare date like `2026-12-19`
    if DATE_RE.match(s):
        return "day", s

    low = s.lower()
    if any(k in low for k in ("昨日", "昨天")):
        return "yesterday", ""
    if any(k in low for k in ("今日", "今天", "盈利", "收益", "赚了多少", "亏了多少", "盈亏")):
        return "today", ""
    if any(k in low for k in ("总览", "总资产", "余额", "账本", "累计", "月报", "资产")):
        return "summary", ""
    if any(k in low for k in ("清算", "mev", "闪电贷")):
        return "mev", ""
    if any(k in low for k in ("持仓", "仓位", "carry", "套利", "刷量", "网格")):
        return "pos", ""
    if any(k in low for k in ("状态", "巡检", "健康", "保证金", "安全")):
        return "health", ""
    if any(k in low for k in ("帮助", "菜单", "指令", "命令")) or low in ("?", "？"):
        return "help", ""

    return None


def format_summary_reply(summary: dict, public_url: str) -> str:
    eq = float(summary.get("portfolio_equity_usd") or 0.0)
    today_p = (summary.get("today") or {}).get("portfolio") or {}
    month_s = summary.get("month") or {}
    month_p = month_s.get("portfolio") or {}
    year_p = (summary.get("year") or {}).get("portfolio") or {}
    all_p = (summary.get("all_time") or {}).get("portfolio") or {}

    def _fmt_period(lbl: str, p: dict) -> str:
        pnl = float(p.get("pnl_usd") or 0.0)
        roi = float(p.get("roi_pct") or 0.0)
        days = int(p.get("active_days") or 0)
        wins = int(p.get("win_days") or 0)
        extra = f" · 胜 {wins}/{days}天" if days > 1 else ""
        return f"• {lbl}: ${pnl:+,.2f} ({roi:+.2f}%){extra}"

    lines = [
        f"💰 Entropy 资产与收益总览 · {summary.get('today_cst') or '--'}",
        f"当前总权益 ({len(summary.get('venues') or [])} 池去重): ${eq:,.2f}",
        "",
        "多周期真实净收益 (已剔除出入金):",
        _fmt_period("今日", today_p),
        _fmt_period(f"本月 ({summary.get('this_month') or ''})", month_p),
        _fmt_period(f"今年 ({summary.get('this_year') or ''})", year_p),
        _fmt_period("累计", all_p),
    ]

    m_arb = float((month_s.get("arb") or {}).get("pnl_usd") or 0.0)
    m_vol = float((month_s.get("vol") or {}).get("pnl_usd") or 0.0)
    m_grid = float((month_s.get("grid") or {}).get("pnl_usd") or 0.0)
    m_mev = float((month_s.get("mev") or {}).get("pnl_usd") or 0.0)
    lines.extend([
        "",
        f"本月策略拆分: 套利 ${m_arb:+.2f} · 刷量 ${m_vol:+.2f} · 网格 ${m_grid:+.2f} · 清算 ${m_mev:+.2f}",
    ])

    venues = summary.get("venues") or []
    if venues:
        lines.append("")
        lines.append(f"{len(venues)} 资金池当前余额:")
        for v in venues[:12]:
            vkey = str(v.get("venue") or "")
            lbl = SHORT_VENUE.get(vkey, str(v.get("label") or vkey).split(" (")[0])
            if vkey == "bulk":
                lbl = "Bulk-Grid"
            lines.append(
                f"• {lbl}: ${float(v.get('equity_usd') or 0.0):,.2f} ({float(v.get('share_pct') or 0.0):.1f}%)"
            )

    lines.extend(["", f"总账本: {public_url}"])
    return "\n".join(lines)


def format_mev_reply(mev_overview: dict | None, public_url: str) -> str:
    mev_url = public_url.replace("/ledger/", "/mev/") if "/ledger/" in public_url else public_url
    if not isinstance(mev_overview, dict) or not mev_overview:
        return "⚡ 【链上闪电清算】⚠️ 无法连接 hyperevm-mev-web (9103)"
    lines = ["⚡ Entropy 多链闪电清算状态 (HyperEVM + Base + Arbitrum)"]
    tot_claim = 0.0
    tot_liqs = 0
    for k in ("hyperevm", "base", "arbitrum"):
        c = mev_overview.get(k)
        if not isinstance(c, dict):
            continue
        tot_claim += float(c.get("claimable_usd") or 0.0)
        tot_liqs += int(c.get("liquidations_count") or 0)
        mode = "🟢 LIVE" if (c.get("active") and c.get("live_armed")) else ("🟡 SHADOW" if c.get("active") else "🔴 离线")
        sym = c.get("native_symbol") or ""
        w_nat = float(c.get("wallet_native") or 0.0)
        w_usd = float(c.get("wallet_usd") or 0.0)
        hf = c.get("min_hf")
        hf_s = f"MinHF {hf:.4f} ({c.get('min_hf_protocol') or '--'})" if hf is not None else "MinHF --"
        lines.append("")
        lines.append(f"【{c.get('label', k)} · Chain {c.get('chain_id')}】{mode}")
        lines.append(f"• 合约可提: ${float(c.get('claimable_usd') or 0.0):.2f} ({int(c.get('liquidations_count') or 0)} 笔成交)")
        lines.append(f"• 热钱包 Gas: {w_nat:.5f} {sym} (${w_usd:.2f}) · RPC P50 {float(c.get('rpc_p50_ms') or 0.0):.1f}ms")
        lines.append(f"• 盯盘: {int(c.get('active_debt_borrowers') or 0)} 负债 · {int(c.get('hot_count') or 0)} 高危 · {hf_s}")
    lines.extend(["", f"多链合计: 可提取 ${tot_claim:.2f} · 累计 {tot_liqs} 笔成交", f"清算控制台: {mev_url}"])
    return "\n".join(lines)


def format_positions_reply(
    arb_state: dict | None,
    vol_status: dict | None,
    grid_list: dict | None,
    mev_overview: dict | None = None,
) -> str:
    lines = ["📊 Entropy 实时持仓与运行概览"]

    # 1. Arb Carry positions
    lines.append("")
    if isinstance(arb_state, dict):
        carry = arb_state.get("carry") or {}
        positions = carry.get("active_positions") or []
        port_not = float(carry.get("portfolio_notional_usd") or 0.0)
        w_apr = float(carry.get("weighted_live_apr_pct") or 0.0)
        est_daily = float(carry.get("est_daily_usd") or 0.0)
        accrued = float(carry.get("total_est_accrued_usd") or 0.0)
        lines.append(
            f"【套利 Carry】{len(positions)} 笔 · 单腿名义 ${port_not:,.0f}"
        )
        lines.append(
            f"加权实时 APR {w_apr:+.1f}% · 预估日收 ${est_daily:+.2f} · 持仓累计资费 ${accrued:+.2f}"
        )
        if positions:
            sorted_pos = sorted(
                positions,
                key=lambda x: float(x.get("notional_usd") or 0.0),
                reverse=True,
            )
            for p in sorted_pos:
                sym = str(p.get("symbol") or "?")
                sv = SHORT_VENUE.get(str(p.get("short_venue") or ""), str(p.get("short_venue") or ""))
                lv = SHORT_VENUE.get(str(p.get("long_venue") or ""), str(p.get("long_venue") or ""))
                notional = float(p.get("notional_usd") or 0.0)
                apr = float(p.get("last_live_apr_pct") or 0.0)
                fund = float(p.get("est_cum_funding_usd") or 0.0)
                liq = p.get("min_liq_dist_pct")
                liq_s = f"强平{float(liq):.0f}%" if liq is not None else "强平--"
                warn_tag = "⚠️" if (liq is not None and float(liq) < 60.0) or apr < 0 else "•"
                lines.append(
                    f"{warn_tag} {sym} ${notional:.0f} 空{sv}/多{lv} | APR {apr:+.0f}% · 资费 ${fund:+.2f} · {liq_s}"
                )
        else:
            lines.append("• 当前无活跃 Carry 持仓")
    else:
        lines.append("【套利 Carry】⚠️ 无法连接 perp-arb-web (9101)")

    # 2. Vol running tasks
    lines.append("")
    if isinstance(vol_status, dict):
        ts = vol_status.get("today_summary") or {}
        tasks = vol_status.get("tasks") or []
        running = [t for t in tasks if t.get("status") == "RUNNING"]
        lines.append(
            f"【刷量任务】运行中 {len(running)}/{len(tasks)} · 今日有效量 ${float(ts.get('target_volume_usd') or 0.0):,.0f} "
            f"· 磨损 {float(ts.get('wear_bps') or 0.0):.2f}bp · 净盈亏 ${float(ts.get('net_pnl_usd') or 0.0):+.2f}"
        )
        for t in running:
            cfg = t.get("config") or {}
            name = str(cfg.get("name") or cfg.get("id") or "?")
            tvol = float(t.get("today_target_vol_usd") or 0.0)
            tpnl = float(t.get("today_net_pnl_usd") or 0.0)
            rwear = float(t.get("rolling_wear_bps") or 0.0)
            lines.append(f"• {name}: 量 ${tvol:,.0f} · 盈亏 ${tpnl:+.2f} · 滚动磨损 {rwear:.2f}bp")
        if not running:
            lines.append("• 当前无运行中的刷量任务")
    else:
        lines.append("【刷量任务】⚠️ 无法连接 perp-vol-rs (8795)")

    # 3. Grid active instances
    lines.append("")
    if isinstance(grid_list, dict):
        grids = grid_list.get("grids") or []
        active_grids = []
        for g in grids:
            rec = g.get("record") if isinstance(g.get("record"), dict) else {}
            st = str(rec.get("status") or g.get("status") or "")
            if st and st != "STOPPED":
                active_grids.append((g, rec, st))
        lines.append(f"【网格策略】活跃 {len(active_grids)}/{len(grids)}")
        for g, rec, st in active_grids:
            cfg = rec.get("config") if isinstance(rec.get("config"), dict) else {}
            venue = SHORT_VENUE.get(str(cfg.get("venue") or ""), str(cfg.get("venue") or ""))
            sym = str(cfg.get("symbol") or "?")
            net_pnl = float(g.get("net_pnl_usd") or 0.0)
            upnl = float(g.get("unrealized_pnl_usd") or 0.0)
            lines.append(f"• {venue} {sym} [{st}]: 总盈亏 ${net_pnl:+.2f} (浮盈 ${upnl:+.2f})")
        if not active_grids:
            lines.append("• 当前无活跃网格实例")
    else:
        lines.append("【网格策略】⚠️ 无法连接 perp-grid-rs (8789)")

    # 4. Multi-chain MEV Liquidation
    lines.append("")
    if isinstance(mev_overview, dict) and mev_overview:
        tot_claim = sum(float((c or {}).get("claimable_usd") or 0.0) for c in mev_overview.values())
        tot_liqs = sum(int((c or {}).get("liquidations_count") or 0) for c in mev_overview.values())
        lines.append(f"【链上清算】合约待提 ${tot_claim:.2f} · 累计 {tot_liqs} 笔")
        for k in ("hyperevm", "base", "arbitrum"):
            c = mev_overview.get(k)
            if not isinstance(c, dict):
                continue
            st = "LIVE" if (c.get("active") and c.get("live_armed")) else ("SHADOW" if c.get("active") else "OFF")
            hf = c.get("min_hf")
            hf_s = f"MinHF {hf:.4f}" if hf is not None else "MinHF --"
            lines.append(
                f"• {c.get('label', k)} [{st}]: Gas {float(c.get('wallet_native') or 0.0):.4f} {c.get('native_symbol','')} · "
                f"{int(c.get('hot_count') or 0)} 高危 · {hf_s}"
            )
    else:
        lines.append("【链上清算】⚠️ 无法连接 hyperevm-mev-web (9103)")

    return "\n".join(lines)


def format_health_reply(
    arb_state: dict | None,
    vol_status: dict | None,
    grid_status: dict | None,
    tick_health: dict | None,
    last_sample_ts: float,
    last_sample_err: str,
    mev_overview: dict | None = None,
) -> str:
    arb_ok = isinstance(arb_state, dict)
    vol_ok = isinstance(vol_status, dict)
    grid_ok = isinstance(grid_status, dict)
    mev_ok = isinstance(mev_overview, dict) and any((c or {}).get("active") for c in mev_overview.values())
    tick_ok = isinstance(tick_health, dict) and bool(tick_health.get("ok"))
    ledger_ok = not bool(last_sample_err)

    def _dot(ok: bool) -> str:
        return "✅" if ok else "❌"

    lines = [
        "🩺 Entropy 系统健康巡检",
        f"服务状态: 套利{_dot(arb_ok)} · 刷量{_dot(vol_ok)} · 网格{_dot(grid_ok)} · 清算{_dot(mev_ok)} · 账本{_dot(ledger_ok)} · 录波{_dot(tick_ok)}",
    ]

    if arb_ok:
        halted = bool((arb_state.get("health") or {}).get("halted"))
        if halted:
            lines.append("🚨 套利引擎处于 HALTED 全局熔断状态！")
        pools = (arb_state.get("carry") or {}).get("pool_balances") or []
        if pools:
            lines.append("")
            lines.append("套利 6 资金池 (权益 / 空闲保证金率):")
            for pb in pools:
                vkey = str(pb.get("venue") or "")
                lbl = SHORT_VENUE.get(vkey, vkey)
                if vkey == "bulk":
                    lbl = "Bulk-Arb"
                eq = float(pb.get("equity_usd") or 0.0)
                fr = float(pb.get("free_margin_ratio") or 0.0) * 100.0
                flag = "⚠️" if fr < 40.0 else "•"
                lines.append(f"{flag} {lbl}: ${eq:,.2f} (空闲 {fr:.1f}%)")

    if grid_ok:
        g_venues = grid_status.get("venues") or []
        if g_venues:
            lines.append("")
            lines.append("网格独立资金池 (权益 / 空闲率):")
            for gv in g_venues:
                acct = gv.get("account") or {}
                eq = float(acct.get("equity_usd") or 0.0)
                if eq < 1.0:
                    continue
                vkey = str(gv.get("venue") or "")
                lbl = "HL-网格" if vkey == "hyperliquid" else ("Bulk-Grid" if vkey == "bulk" else vkey)
                free = float(acct.get("free_margin_usd") or 0.0)
                fr = (free / eq * 100.0) if eq > 0 else 0.0
                flag = "⚠️" if fr < 30.0 else "•"
                lines.append(f"{flag} {lbl}: ${eq:,.2f} (空闲 {fr:.1f}%)")

    if isinstance(mev_overview, dict) and mev_overview:
        lines.append("")
        lines.append("链上清算引擎 (模式 / Gas / RPC):")
        for k in ("hyperevm", "base", "arbitrum"):
            c = mev_overview.get(k)
            if not isinstance(c, dict):
                continue
            st = "LIVE" if (c.get("active") and c.get("live_armed")) else ("SHADOW" if c.get("active") else "OFF")
            lines.append(
                f"• {c.get('label', k)} [{st}]: {float(c.get('wallet_native') or 0.0):.4f} {c.get('native_symbol','')} "
                f"(${float(c.get('wallet_usd') or 0.0):.2f}) · RPC {float(c.get('rpc_p50_ms') or 0.0):.1f}ms"
            )

    if tick_ok:
        streams = tick_health.get("streams") or {}
        on_cnt = sum(1 for v in streams.values() if v)
        lines.append("")
        lines.append(
            f"录波服务: {on_cnt}/{len(streams)} 路在线 · 累计写入 {int(tick_health.get('records_written') or 0):,} 条"
        )

    if last_sample_ts > 0:
        age = max(0, int(time.time() - last_sample_ts))
        lines.append(f"账本最近采样: {age}s 前" + (f" (错误: {last_sample_err})" if last_sample_err else ""))

    return "\n".join(lines)


def format_help_reply(public_url: str) -> str:
    portal_url = public_url.replace("/ledger/", "/") if "/ledger/" in public_url else public_url
    return "\n".join([
        "🤖 Entropy 查询指令菜单",
        "",
        "• /today (或发「今日」「盈利」) — 今日实时收益与四大服务明细",
        "• /yesterday (或发「昨日」) — 昨日完整复盘日报",
        "• /day 2026-12-19 — 查询任意历史日期复盘",
        "• /summary (或发「总览」「余额」) — 总资产、本月/今年收益与全资金池余额",
        "• /pos (或发「持仓」) — 套利Carry、刷量、网格与清算概览",
        "• /mev (或发「清算」) — HyperEVM + Base 双链清算实时状态",
        "• /health (或发「状态」) — 服务健康度、空闲保证金与 Gas 余额",
        "• /help — 显示本菜单",
        "",
        f"总控门户: {portal_url}",
        f"通知开关: {public_url}notifications",
    ])


class TelegramQueryBot:
    """Outbound long-polling Telegram command dispatcher."""

    def __init__(
        self,
        *,
        load_credentials: Callable[[], tuple[str, str] | None],
        get_store: Callable[[], object],
        format_daily_digest: Callable[[dict], str],
        refresh_if_stale: Callable[[float], None],
        get_sampler_status: Callable[[], tuple[float, str]],
        public_url: str,
        stop_event: threading.Event,
    ) -> None:
        self._load_creds = load_credentials
        self._get_store = get_store
        self._format_daily_digest = format_daily_digest
        self._refresh_if_stale = refresh_if_stale
        self._get_sampler_status = get_sampler_status
        self._public_url = public_url
        self._stop_event = stop_event
        self._registered_token: str | None = None

    def handle_text(self, raw_text: str) -> str | None:
        parsed = parse_command(raw_text)
        if not parsed:
            return None
        action, arg = parsed
        store = self._get_store()

        if action == "help":
            return format_help_reply(self._public_url)

        if action == "unknown":
            return f"❓ 未识别指令 `/{arg}`，发 /help 查看可用查询指令。"

        if action == "today":
            try:
                self._refresh_if_stale(20.0)
            except Exception:
                pass
            rep = store.get_daily_report(date_cst="today")
            return self._format_daily_digest(rep)

        if action == "yesterday":
            rep = store.get_daily_report(date_cst="yesterday")
            return self._format_daily_digest(rep)

        if action == "day":
            if not DATE_RE.match(arg):
                return "📅 用法：`/day 2026-12-20`（YYYY-MM-DD 北京时间日期）"
            rep = store.get_daily_report(date_cst=arg)
            if not rep.get("has_data"):
                return f"📅 {arg} 暂无账本快照数据。"
            return self._format_daily_digest(rep)

        if action == "summary":
            try:
                self._refresh_if_stale(20.0)
            except Exception:
                pass
            return format_summary_reply(store.get_summary(), self._public_url)

        if action == "mev":
            mev_overview = _http_get_json(MEV_OVERVIEW_URL)
            return format_mev_reply(mev_overview, self._public_url)

        if action == "pos":
            arb_state = _http_get_json(ARB_API_URL)
            vol_status = _http_get_json(VOL_API_URL)
            grid_list = _http_get_json(GRID_LIST_URL)
            mev_overview = _http_get_json(MEV_OVERVIEW_URL)
            return format_positions_reply(arb_state, vol_status, grid_list, mev_overview)

        if action == "health":
            arb_state = _http_get_json(ARB_API_URL)
            vol_status = _http_get_json(VOL_API_URL)
            grid_status = _http_get_json(GRID_STATUS_URL)
            tick_health = _http_get_json(TICK_HEALTH_URL)
            mev_overview = _http_get_json(MEV_OVERVIEW_URL)
            last_ts, last_err = self._get_sampler_status()
            return format_health_reply(arb_state, vol_status, grid_status, tick_health, last_ts, last_err, mev_overview)

        return None

    def _register_commands(self, token: str) -> None:
        if self._registered_token == token:
            return
        try:
            res = _tg_api_post(token, "setMyCommands", {"commands": BOT_COMMANDS}, timeout=10.0)
            if isinstance(res, dict) and res.get("ok"):
                self._registered_token = token
                print("[entropy-tg-bot] registered Telegram slash command menu (7 commands)", flush=True)
        except Exception as exc:
            print(f"[entropy-tg-bot] setMyCommands warning: {exc}", file=sys.stderr, flush=True)

    def _send_reply(self, token: str, chat_id: str, text: str) -> None:
        for chunk in split_telegram_message(text):
            try:
                _tg_api_post(
                    token,
                    "sendMessage",
                    {
                        "chat_id": chat_id,
                        "text": chunk,
                        "disable_web_page_preview": True,
                    },
                    timeout=12.0,
                )
            except Exception as exc:
                print(f"[entropy-tg-bot] sendMessage error: {exc}", file=sys.stderr, flush=True)

    def _drain_backlog(self, token: str) -> int:
        """Advance update offset past messages received before service startup."""
        try:
            res = _tg_api_post(
                token,
                "getUpdates",
                {"offset": -1, "timeout": 0, "allowed_updates": ["message"]},
                timeout=10.0,
            )
            updates = (res or {}).get("result") or []
            if updates:
                return int(updates[-1]["update_id"]) + 1
        except Exception:
            pass
        return 0

    def run_forever(self) -> None:
        offset = 0
        drained = False
        backoff = 2.0
        while not self._stop_event.is_set():
            creds = self._load_creds()
            if not creds:
                self._stop_event.wait(timeout=15.0)
                continue
            token, allowed_chat_id = creds
            self._register_commands(token)
            if not drained:
                offset = self._drain_backlog(token)
                drained = True

            try:
                payload: dict = {"timeout": 20, "allowed_updates": ["message"]}
                if offset > 0:
                    payload["offset"] = offset
                res = _tg_api_post(token, "getUpdates", payload, timeout=30.0)
                backoff = 2.0
                if not isinstance(res, dict) or not res.get("ok"):
                    self._stop_event.wait(timeout=3.0)
                    continue
                for upd in res.get("result") or []:
                    uid = int(upd.get("update_id") or 0)
                    if uid >= offset:
                        offset = uid + 1
                    msg = upd.get("message")
                    if not isinstance(msg, dict):
                        continue
                    chat = msg.get("chat") or {}
                    chat_id = str(chat.get("id") or "")
                    if chat_id != str(allowed_chat_id):
                        continue
                    text = msg.get("text")
                    if not isinstance(text, str) or not text.strip():
                        continue
                    if parse_command(text) is None:
                        continue
                    try:
                        _tg_api_post(token, "sendChatAction", {"chat_id": chat_id, "action": "typing"}, timeout=5.0)
                    except Exception:
                        pass
                    try:
                        reply = self.handle_text(text)
                        if reply:
                            self._send_reply(token, chat_id, reply)
                    except Exception as exc:
                        print(f"[entropy-tg-bot] command error ({text!r}): {exc}", file=sys.stderr, flush=True)
                        self._send_reply(token, chat_id, f"⚠️ 查询执行出错: {exc}")
            except urllib.error.HTTPError as exc:
                # 409 Conflict if another poller momentarily exists -> back off calmly
                print(f"[entropy-tg-bot] HTTP {exc.code} during getUpdates", file=sys.stderr, flush=True)
                self._stop_event.wait(timeout=min(30.0, backoff))
                backoff = min(30.0, backoff * 2.0)
            except Exception as exc:
                if not self._stop_event.is_set():
                    print(f"[entropy-tg-bot] poll error: {exc}", file=sys.stderr, flush=True)
                    self._stop_event.wait(timeout=min(30.0, backoff))
                    backoff = min(30.0, backoff * 2.0)

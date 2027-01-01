#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Personal Mac-user-grade CLI for Asterinas Agentic OS (`aster`).

Talks directly to the live Aster Cockpit (`http://127.0.0.1:7700`):
  aster status                       Show OS, shield, active universes, pending approvals, cost
  aster work [--repo .] [--agent ..] "prompt"
  aster try <N> [--repo .] [--verify ".."] "prompt"
  aster ls                           List all persistent universes
  aster timeline <universe>          Show automatic per-turn timeline snapshots
  aster diff <universe>              Show unified diff vs host repository
  aster undo <universe> <step>       10ms Time-Machine rewind to historical step
  aster fork <universe> <step> <new> 5ms COW fork from historical step
  aster merge <universe>             Atomically merge Universe changes to host repo
  aster approvals                    List pending irreversible approvals
  aster approve <id> [--domain]      Approve held irreversible request (resumes Agent!)
  aster deny <id>                    Deny held irreversible request
  aster radar                        Show recent Safe-Rust Agent-LSM & Gate security events
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

BASE = os.environ.get("ASTER_COCKPIT_URL", "http://127.0.0.1:7700").rstrip("/")


def call(method: str, path: str, body: dict | None = None, timeout: int = 300):
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req = urllib.request.Request(
        BASE + path,
        data=data,
        headers={"Content-Type": "application/json"},
        method=method,
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def main() -> int:
    ap = argparse.ArgumentParser(prog="aster", description="Asterinas Personal Agentic OS CLI")
    sub = ap.add_subparsers(dest="cmd", required=True)

    sub.add_parser("status")
    sub.add_parser("ls")
    sub.add_parser("approvals")
    sub.add_parser("radar")

    p_w = sub.add_parser("work")
    p_w.add_argument("prompt")
    p_w.add_argument("--repo", default=os.getcwd())
    p_w.add_argument("--agent", default="aster")
    p_w.add_argument("--verify", default="")
    p_w.add_argument("--name", default="")

    p_t = sub.add_parser("try")
    p_t.add_argument("n", type=int)
    p_t.add_argument("prompt")
    p_t.add_argument("--repo", default=os.getcwd())
    p_t.add_argument("--verify", default="")

    p_tl = sub.add_parser("timeline")
    p_tl.add_argument("universe")

    p_df = sub.add_parser("diff")
    p_df.add_argument("universe")

    p_un = sub.add_parser("undo")
    p_un.add_argument("universe")
    p_un.add_argument("step")

    p_fk = sub.add_parser("fork")
    p_fk.add_argument("universe")
    p_fk.add_argument("step")
    p_fk.add_argument("new_name")

    p_mg = sub.add_parser("merge")
    p_mg.add_argument("universe")

    p_ap = sub.add_parser("approve")
    p_ap.add_argument("id")
    p_ap.add_argument("--domain", action="store_true")

    p_dn = sub.add_parser("deny")
    p_dn.add_argument("id")

    args = ap.parse_args()
    try:
        if args.cmd == "status":
            st = call("GET", "/api/state")
            print(f"OS: {st['uname']} | Cockpit: {BASE} | Shield: {st['shield']['enabled']}")
            print(f"Universes: {len(st['universes'])} | Pending Approvals: {sum(1 for a in st['approvals'] if a['status']=='pending')} | Cost: ¥{st['cost']['rmb']:.4f}")
        elif args.cmd == "ls":
            for u in call("GET", "/api/state")["universes"]:
                print(f"{u['name']:22s} {u['status']:10s} step={u['current_step']:4s} diff={u.get('diff_stat','clean'):18s} preview=:{u['preview_port']}({'ON' if u.get('preview_active') else 'off'})")
        elif args.cmd == "work":
            res = call("POST", "/api/universes/work", {
                "repo_path": os.path.abspath(args.repo),
                "prompt": args.prompt,
                "agent": args.agent,
                "verify_cmd": args.verify,
                "name": args.name,
                "sync": True,
            })
            print(json.dumps({k: res.get(k) for k in ("name", "status", "current_step", "verify_passed", "spent_rmb", "summary")}, indent=2, ensure_ascii=False))
        elif args.cmd == "try":
            res = call("POST", "/api/universes/try", {
                "repo_path": os.path.abspath(args.repo),
                "prompt": args.prompt,
                "n": args.n,
                "verify_cmd": args.verify,
                "sync": True,
            })
            print(f"Group {res['group_id']} forked {res['n']} universes in {res['fork_total_ms']} ms (wall {res['total_s']} s):")
            for u in res["universes"]:
                print(f"  - {u['name']:20s} verify={u['verify_passed']} preview=/preview/{u['name']}/ spent=¥{u.get('spent_rmb',0):.4f}")
        elif args.cmd == "timeline":
            tl = call("GET", f"/api/universes/{urllib.parse.quote(args.universe)}/timeline")
            for s in tl["timeline"]:
                mark = "*" if s["step"] == tl["current_step"] else " "
                print(f"{mark} {s['step']:4s} [{s['time_str']}] snap={s['snap_ms']:5.1f}ms rc={s['exit_code']} {s['diff_stat']:16s} | {s['label']}")
        elif args.cmd == "diff":
            d = call("GET", f"/api/universes/{urllib.parse.quote(args.universe)}/diff")
            print(d["unified"] or "(clean)")
        elif args.cmd == "undo":
            print(json.dumps(call("POST", f"/api/universes/{urllib.parse.quote(args.universe)}/rewind", {"step": args.step}), indent=2))
        elif args.cmd == "fork":
            print(json.dumps(call("POST", f"/api/universes/{urllib.parse.quote(args.universe)}/fork", {"step": args.step, "new_name": args.new_name}), indent=2))
        elif args.cmd == "merge":
            print(json.dumps(call("POST", f"/api/universes/{urllib.parse.quote(args.universe)}/merge", {}), indent=2))
        elif args.cmd == "approvals":
            for a in call("GET", "/api/state")["approvals"]:
                print(f"[{a['status']:13s}] {a['id']} ({a['universe']}) {a['method']} {a['target']}")
        elif args.cmd == "approve":
            dec = "allow_domain" if args.domain else "approve_once"
            print(json.dumps(call("POST", f"/api/approvals/{urllib.parse.quote(args.id)}/decide", {"decision": dec}), indent=2))
        elif args.cmd == "deny":
            print(json.dumps(call("POST", f"/api/approvals/{urllib.parse.quote(args.id)}/decide", {"decision": "deny"}), indent=2))
        elif args.cmd == "radar":
            for r in call("GET", "/api/state")["radar"][:20]:
                print(f"[{r['time_str']}] {r['severity']:8s} {r['category']:11s} ({r['universe']}) {r['title']} — {r['detail'][:90]}")
    except urllib.error.URLError as e:
        sys.stderr.write(f"Cannot reach Aster Cockpit at {BASE}: {e}\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

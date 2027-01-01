#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M3: Asterinas Agent Cockpit — macOS-Grade Personal Agentic OS Control Center.

Runs natively on Asterinas (`0.0.0.0:7700`) with zero external dependencies:
  - Live Universes Dashboard (status, cgroup RAM, diff stats, 1-click Merge / Fork / Kill)
  - Live Irreversibility Approval Inbox (Approve Once / Allow Domain / Deny -> resumes held Agent!)
  - Interactive Visual Time-Machine Scrubber (inspect turn diffs + 10ms Rewind / Fork from any turn)
  - Side-by-Side `aster try N` Comparator + Transparent Reverse-Proxy Preview (`/preview/<universe>/`)
  - Live Safe-Rust Agent-LSM Security Radar (real-time SSE stream)
  - One-click Mission Launcher (YOLO `aster work` or Parallel `aster try 3`)
"""

from __future__ import annotations

import argparse
import http.client
import http.server
import json
import os
import queue
import signal
import subprocess
import sys
import threading
import time
import urllib.parse
from pathlib import Path
from typing import Any

from aster_gate import ApprovalInbox, AsterGateServer, SecurityRadar
from aster_universe import DEFAULT_ROOT, UniverseManager, detect_agent_adapters

COCKPIT_HTML = r"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Asterinas Agent Cockpit — Personal Agentic OS</title>
<style>
  :root {
    --bg: #0b0e14;
    --bg-elev: rgba(20, 25, 36, 0.82);
    --card: rgba(26, 32, 46, 0.78);
    --border: rgba(255, 255, 255, 0.08);
    --text: #eef2f8;
    --muted: #8b95a8;
    --accent: #4f8cff;
    --green: #34d399;
    --amber: #fbbf24;
    --rose: #fb7185;
    --purple: #a78bfa;
    --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
    --sans: -apple-system, BlinkMacSystemFont, "SF Pro Text", "Inter", system-ui, sans-serif;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0; font-family: var(--sans); background: radial-gradient(circle at 15% 0%, #151e33 0%, var(--bg) 55%);
    color: var(--text); min-height: 100vh; font-size: 13.5px; line-height: 1.45;
  }
  header {
    position: sticky; top: 0; z-index: 20; backdrop-filter: blur(16px);
    background: rgba(11, 14, 20, 0.78); border-bottom: 1px solid var(--border);
    padding: 12px 22px; display: flex; align-items: center; justify-content: space-between; gap: 16px;
  }
  .brand { display: flex; align-items: center; gap: 12px; }
  .logo {
    width: 32px; height: 32px; border-radius: 9px;
    background: linear-gradient(135deg, #4f8cff, #a78bfa);
    display: grid; place-items: center; font-weight: 800; color: #fff; font-size: 16px;
    box-shadow: 0 4px 16px rgba(79,140,255,0.35);
  }
  .brand h1 { margin: 0; font-size: 15px; font-weight: 650; letter-spacing: -0.01em; }
  .brand .sub { font-size: 11.5px; color: var(--muted); }
  .pills { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
  .pill {
    padding: 4px 10px; border-radius: 999px; font-size: 11.5px; font-weight: 500;
    background: rgba(255,255,255,0.05); border: 1px solid var(--border); color: var(--text);
    display: inline-flex; align-items: center; gap: 6px;
  }
  .dot { width: 7px; height: 7px; border-radius: 50%; background: var(--green); }
  .dot.amber { background: var(--amber); box-shadow: 0 0 8px var(--amber); }
  .dot.rose { background: var(--rose); }

  main { max-width: 1460px; margin: 0 auto; padding: 18px 22px 48px; display: grid; grid-template-columns: 1.55fr 1fr; gap: 18px; }
  @media (max-width: 1020px) { main { grid-template-columns: 1fr; } }
  .col { display: flex; flex-direction: column; gap: 16px; }
  .panel {
    background: var(--card); border: 1px solid var(--border); border-radius: 14px;
    padding: 15px 16px; backdrop-filter: blur(12px);
    box-shadow: 0 10px 30px rgba(0, 0, 0, 0.25);
  }
  .panel-hdr { display: flex; align-items: center; justify-content: space-between; margin-bottom: 12px; gap: 8px; }
  .panel-title { font-size: 13.5px; font-weight: 650; display: flex; align-items: center; gap: 8px; }
  .badge {
    font-size: 11px; padding: 2px 8px; border-radius: 999px; font-weight: 600;
    background: rgba(79,140,255,0.16); color: #9ec0ff;
  }
  .badge.green { background: rgba(52,211,153,0.15); color: var(--green); }
  .badge.amber { background: rgba(251,191,36,0.18); color: var(--amber); }
  .badge.rose { background: rgba(251,113,133,0.18); color: var(--rose); }

  .launch-grid { display: grid; grid-template-columns: 1fr 120px 90px; gap: 8px; margin-bottom: 8px; }
  input, select, textarea {
    background: rgba(9, 12, 18, 0.8); color: var(--text); border: 1px solid var(--border);
    border-radius: 9px; padding: 8px 10px; font-family: inherit; font-size: 12.5px; width: 100%;
  }
  input:focus, textarea:focus, select:focus { outline: none; border-color: var(--accent); }
  .btn {
    border: 1px solid var(--border); background: rgba(255,255,255,0.06); color: var(--text);
    padding: 6px 11px; border-radius: 8px; cursor: pointer; font-size: 12px; font-weight: 550;
    transition: all 0.14s ease; display: inline-flex; align-items: center; gap: 5px;
  }
  .btn:hover { background: rgba(255,255,255,0.12); transform: translateY(-0.5px); }
  .btn.primary { background: var(--accent); border-color: transparent; color: #fff; }
  .btn.primary:hover { background: #3b7bf5; }
  .btn.green { background: rgba(52,211,153,0.18); border-color: rgba(52,211,153,0.35); color: var(--green); }
  .btn.amber { background: rgba(251,191,36,0.18); border-color: rgba(251,191,36,0.35); color: var(--amber); }
  .btn.rose { background: rgba(251,113,133,0.16); border-color: rgba(251,113,133,0.35); color: var(--rose); }

  .univ-list { display: flex; flex-direction: column; gap: 10px; }
  .univ-card {
    background: rgba(12, 16, 24, 0.7); border: 1px solid var(--border); border-radius: 11px;
    padding: 12px 13px; cursor: pointer; transition: border-color 0.15s;
  }
  .univ-card.selected { border-color: var(--accent); box-shadow: 0 0 0 1px rgba(79,140,255,0.4); }
  .univ-top { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
  .univ-name { font-family: var(--mono); font-weight: 650; font-size: 13px; }
  .univ-meta { font-size: 11.5px; color: var(--muted); margin-top: 4px; display: flex; gap: 10px; flex-wrap: wrap; }
  .univ-actions { margin-top: 9px; display: flex; gap: 6px; flex-wrap: wrap; }

  .timeline-track {
    display: flex; gap: 8px; overflow-x: auto; padding: 6px 2px 10px;
  }
  .step-node {
    min-width: 124px; padding: 8px 10px; border-radius: 9px;
    background: rgba(12, 16, 24, 0.8); border: 1px solid var(--border); cursor: pointer;
    flex-shrink: 0;
  }
  .step-node.active { border-color: var(--purple); background: rgba(167,139,250,0.12); }
  .step-node .sid { font-family: var(--mono); font-size: 12px; font-weight: 700; color: var(--purple); }
  .step-node .slbl { font-size: 11px; color: var(--muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; margin-top: 2px; }
  .step-node .sms { font-size: 10.5px; color: var(--green); margin-top: 4px; }

  pre.codebox {
    background: rgba(7, 9, 14, 0.9); border: 1px solid var(--border); border-radius: 9px;
    padding: 10px 12px; font-family: var(--mono); font-size: 11.5px; overflow-x: auto;
    max-height: 250px; overflow-y: auto; margin: 8px 0 0; white-space: pre-wrap; color: #cdd6e8;
  }

  .approval-card {
    background: rgba(44, 28, 12, 0.45); border: 1px solid rgba(251,191,36,0.45);
    border-radius: 11px; padding: 12px; margin-bottom: 10px;
  }
  .approval-card.resolved {
    background: rgba(15, 20, 30, 0.55); border-color: var(--border); opacity: 0.78;
  }
  .radar-list { display: flex; flex-direction: column; gap: 7px; max-height: 330px; overflow-y: auto; }
  .radar-item {
    padding: 8px 10px; border-radius: 8px; background: rgba(10, 14, 21, 0.75);
    border-left: 3px solid var(--accent); font-size: 12px;
  }
  .radar-item.blocked { border-left-color: var(--rose); }
  .radar-item.warn { border-left-color: var(--amber); }
  .radar-item.timetravel { border-left-color: var(--purple); }
  .radar-item .rtime { font-family: var(--mono); font-size: 10.5px; color: var(--muted); }
  .empty { color: var(--muted); font-size: 12px; padding: 12px 4px; text-align: center; }
</style>
</head>
<body>
<header>
  <div class="brand">
    <div class="logo">A</div>
    <div>
      <h1>Asterinas Agent Cockpit</h1>
      <div class="sub" id="sys-sub">Connecting to Asterinas Personal Agentic OS...</div>
    </div>
  </div>
  <div class="pills">
    <span class="pill"><span class="dot" id="sse-dot"></span><span id="sse-lbl">Live SSE</span></span>
    <span class="pill" id="shield-pill">Foreground Shield: ...</span>
    <span class="pill" id="lsm-pill">Safe-Rust Agent-LSM: Armed</span>
    <span class="pill" id="cost-pill">API Cost: ¥0.000</span>
  </div>
</header>

<main>
  <div class="col">
    <!-- New Mission / Parallel Try Launcher -->
    <div class="panel">
      <div class="panel-hdr">
        <div class="panel-title">Launch Safe-YOLO Mission / Parallel Universes</div>
        <span class="badge green">0-Approval Local Work · COW Isolated</span>
      </div>
      <div class="launch-grid">
        <input id="m-repo" placeholder="/data/demo_repo (host project path)" value="/data/demo_webapp" />
        <select id="m-agent">
          <option value="aster">aster (native)</option>
          <option value="dsh">dsh (DeepSeek)</option>
          <option value="opencode">opencode</option>
          <option value="pi">pi</option>
          <option value="claude">claude</option>
        </select>
        <select id="m-n">
          <option value="1">1× Work</option>
          <option value="2">2× Try</option>
          <option value="3">3× Try</option>
        </select>
      </div>
      <textarea id="m-prompt" rows="2" placeholder="Describe the task (e.g., Add /stats endpoint and run pytest)..."></textarea>
      <div style="display:flex;gap:8px;margin-top:8px;align-items:center;">
        <input id="m-verify" placeholder="Optional verify command (e.g. pytest -q)" style="flex:1;" />
        <button class="btn primary" onclick="launchMission()">Run in Universe</button>
      </div>
    </div>

    <!-- Active Universes -->
    <div class="panel">
      <div class="panel-hdr">
        <div class="panel-title">Parallel Agent Universes <span class="badge" id="univ-count">0</span></div>
        <button class="btn" onclick="refreshState()">Refresh</button>
      </div>
      <div class="univ-list" id="univ-list"><div class="empty">No active universes yet.</div></div>
    </div>

    <!-- Time-Machine Scrubber + Live Diff -->
    <div class="panel">
      <div class="panel-hdr">
        <div class="panel-title">Time-Machine Timeline &amp; Live Host Diff <span class="badge" id="sel-univ-badge">None</span></div>
        <div style="display:flex;gap:6px;">
          <button class="btn amber" id="btn-rewind" onclick="rewindSelected()" disabled>Rewind to Step (~10 ms)</button>
          <button class="btn" id="btn-fork" onclick="forkSelected()" disabled>Fork from Step</button>
          <button class="btn green" id="btn-merge" onclick="mergeSelected()" disabled>Atomic Merge to Host</button>
        </div>
      </div>
      <div class="timeline-track" id="timeline-track"><div class="empty">Select a Universe above to inspect its automatic per-turn timeline.</div></div>
      <pre class="codebox" id="diff-box">Select a Universe to inspect unified diff vs host repository.</pre>
    </div>
  </div>

  <div class="col">
    <!-- Irreversibility Approval Inbox -->
    <div class="panel">
      <div class="panel-hdr">
        <div class="panel-title">Irreversibility Approval Inbox <span class="badge amber" id="appr-badge">0 pending</span></div>
        <span style="font-size:11px;color:var(--muted);">Only pauses truly irreversible ops</span>
      </div>
      <div id="approval-list"><div class="empty">Zero pending approvals — local reversible work runs at full YOLO speed.</div></div>
    </div>

    <!-- Kernel Security Radar -->
    <div class="panel">
      <div class="panel-hdr">
        <div class="panel-title">Kernel Security Radar <span class="badge rose" id="radar-count">0</span></div>
        <span style="font-size:11px;color:var(--muted);">Agent-LSM · Key-Safe · Gate</span>
      </div>
      <div class="radar-list" id="radar-list"><div class="empty">Monitoring kernel security events...</div></div>
    </div>

    <!-- Adapters & Shared Cache -->
    <div class="panel">
      <div class="panel-hdr">
        <div class="panel-title">Ecosystem Adapters &amp; Shared Cache</div>
      </div>
      <div id="adapter-list" style="display:flex;flex-wrap:wrap;gap:6px;"></div>
    </div>
  </div>
</main>

<script>
let STATE = null;
let selectedUniv = null;
let selectedStep = null;

async function api(path, opts = {}) {
  const res = await fetch(path, {
    headers: { 'Content-Type': 'application/json' },
    ...opts,
  });
  return res.json();
}

function esc(s) {
  return String(s ?? '').replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));
}

async function refreshState() {
  STATE = await api('/api/state');
  renderAll();
  if (selectedUniv) await loadDiff(selectedUniv);
}

function renderAll() {
  if (!STATE) return;
  document.getElementById('sys-sub').textContent =
    `${STATE.uname} · Persistent Root: ${STATE.root} · Gate: ${STATE.gate_url}`;
  document.getElementById('shield-pill').textContent =
    `Foreground Shield: ${STATE.shield.enabled ? 'Active (cgroup v2)' : 'Standard'}`;
  document.getElementById('cost-pill').textContent =
    `API Cost: ¥${(STATE.cost.rmb || 0).toFixed(4)} (${STATE.cost.calls || 0} calls)`;

  // Universes
  const ulist = STATE.universes || [];
  document.getElementById('univ-count').textContent = ulist.length;
  if (!selectedUniv && ulist.length > 0) {
    selectedUniv = ulist[0].name;
    selectedStep = ulist[0].current_step;
  }
  const uel = document.getElementById('univ-list');
  if (!ulist.length) {
    uel.innerHTML = '<div class="empty">No active universes yet. Launch a mission above or run `aster work`.</div>';
  } else {
    uel.innerHTML = ulist.map(u => {
      const sel = u.name === selectedUniv ? 'selected' : '';
      const vbadge = u.verify_passed === true ? '<span class="badge green">Tests PASS</span>'
        : u.verify_passed === false ? '<span class="badge rose">Tests FAIL</span>' : '';
      const sbadge = u.merged ? '<span class="badge green">Merged</span>'
        : u.status === 'running' ? '<span class="badge amber">Running</span>'
        : `<span class="badge">${esc(u.status)}</span>`;
      const prevBtn = u.preview_active
        ? `<a class="btn green" href="/preview/${encodeURIComponent(u.name)}/" target="_blank" onclick="event.stopPropagation()">Preview :${u.preview_port}</a>`
        : '';
      return `<div class="univ-card ${sel}" onclick="selectUniv('${esc(u.name)}')">
        <div class="univ-top">
          <div class="univ-name">${esc(u.name)} <span style="color:var(--muted);font-weight:400;">(${esc(u.agent)})</span></div>
          <div style="display:flex;gap:5px;">${vbadge}${sbadge}</div>
        </div>
        <div class="univ-meta">
          <span>Step: <b>${esc(u.current_step)}</b> (${(u.timeline||[]).length} snaps)</span>
          <span>Diff: <b>${esc(u.diff_stat || 'clean')}</b></span>
          <span>Create: ${u.create_ms} ms</span>
          <span>RAM: ${Math.round((u.mem_kb||0)/1024*10)/10} MB</span>
        </div>
        <div style="font-size:12px;color:#b8c4d9;margin-top:4px;">${esc((u.prompt||'').slice(0,110))}</div>
        <div class="univ-actions">
          ${prevBtn}
          <button class="btn green" onclick="event.stopPropagation();mergeUniv('${esc(u.name)}')">Merge</button>
          <button class="btn rose" onclick="event.stopPropagation();delUniv('${esc(u.name)}')">Delete</button>
        </div>
      </div>`;
    }).join('');
  }

  // Timeline for selected universe
  const cur = ulist.find(x => x.name === selectedUniv);
  document.getElementById('sel-univ-badge').textContent = cur ? `${cur.name} @ ${cur.current_step}` : 'None';
  document.getElementById('btn-rewind').disabled = !cur || !selectedStep;
  document.getElementById('btn-fork').disabled = !cur || !selectedStep;
  document.getElementById('btn-merge').disabled = !cur;
  const tel = document.getElementById('timeline-track');
  if (!cur) {
    tel.innerHTML = '<div class="empty">Select a Universe above.</div>';
  } else {
    tel.innerHTML = (cur.timeline || []).map(s => {
      const act = s.step === selectedStep ? 'active' : '';
      return `<div class="step-node ${act}" onclick="selectStep('${esc(s.step)}')">
        <div class="sid">${esc(s.step)} · ${esc(s.time_str)}</div>
        <div class="slbl" title="${esc(s.command)}">${esc(s.label)}</div>
        <div class="sms">snap ${s.snap_ms} ms · ${esc(s.diff_stat || 'base')}</div>
      </div>`;
    }).join('');
  }

  // Approvals
  const apprs = STATE.approvals || [];
  const pend = apprs.filter(a => a.status === 'pending');
  document.getElementById('appr-badge').textContent = `${pend.length} pending`;
  const ael = document.getElementById('approval-list');
  if (!apprs.length) {
    ael.innerHTML = '<div class="empty">Zero pending approvals — local reversible work runs at full YOLO speed.</div>';
  } else {
    ael.innerHTML = apprs.slice(0, 8).map(a => {
      const isP = a.status === 'pending';
      return `<div class="approval-card ${isP ? '' : 'resolved'}">
        <div style="display:flex;justify-content:space-between;align-items:center;">
          <b>${esc(a.method)} · ${esc(a.universe)}</b>
          <span class="badge ${isP ? 'amber' : (a.status === 'denied' ? 'rose' : 'green')}">${esc(a.status)}</span>
        </div>
        <div style="font-family:var(--mono);font-size:11.5px;margin-top:4px;color:#ffdca8;">${esc(a.target)}</div>
        <div style="font-size:11.5px;color:var(--muted);margin-top:3px;">${esc(a.risk_reason)}</div>
        <pre class="codebox" style="max-height:110px;">${esc(a.preview)}</pre>
        ${isP ? `<div style="display:flex;gap:6px;margin-top:8px;">
          <button class="btn green" onclick="decideApproval('${esc(a.id)}','approve_once')">Approve Once</button>
          <button class="btn primary" onclick="decideApproval('${esc(a.id)}','allow_domain')">Allow Domain</button>
          <button class="btn rose" onclick="decideApproval('${esc(a.id)}','deny')">Deny</button>
        </div>` : `<div style="font-size:11px;color:var(--muted);margin-top:5px;">Held ${a.wait_ms} ms</div>`}
      </div>`;
    }).join('');
  }

  // Radar
  const radar = STATE.radar || [];
  document.getElementById('radar-count').textContent = radar.length;
  document.getElementById('radar-list').innerHTML = radar.slice(0, 30).map(r => `
    <div class="radar-item ${esc(r.severity)} ${esc(r.category)}">
      <div style="display:flex;justify-content:space-between;">
        <b>${esc(r.title)}</b>
        <span class="rtime">${esc(r.time_str)}</span>
      </div>
      <div style="color:var(--muted);font-size:11.5px;margin-top:2px;">${esc(r.detail)}</div>
    </div>
  `).join('') || '<div class="empty">No events yet.</div>';

  // Adapters
  document.getElementById('adapter-list').innerHTML = (STATE.adapters || []).map(ad =>
    `<span class="pill"><span class="dot ${ad.available ? '' : 'rose'}"></span>${esc(ad.name)}</span>`
  ).join('');
}

async function selectUniv(name) {
  selectedUniv = name;
  const u = (STATE?.universes || []).find(x => x.name === name);
  selectedStep = u ? u.current_step : 't0';
  renderAll();
  await loadDiff(name);
}

function selectStep(step) {
  selectedStep = step;
  renderAll();
}

async function loadDiff(name) {
  const d = await api(`/api/universes/${encodeURIComponent(name)}/diff`);
  document.getElementById('diff-box').textContent = d.unified || '(No changes vs host repo yet)';
}

async function decideApproval(id, decision) {
  await api(`/api/approvals/${encodeURIComponent(id)}/decide`, {
    method: 'POST', body: JSON.stringify({ decision }),
  });
  await refreshState();
}

async function rewindSelected() {
  if (!selectedUniv || !selectedStep) return;
  const r = await api(`/api/universes/${encodeURIComponent(selectedUniv)}/rewind`, {
    method: 'POST', body: JSON.stringify({ step: selectedStep }),
  });
  await refreshState();
}

async function forkSelected() {
  if (!selectedUniv || !selectedStep) return;
  const newName = `${selectedUniv}-f${Math.floor(Math.random()*90+10)}`;
  await api(`/api/universes/${encodeURIComponent(selectedUniv)}/fork`, {
    method: 'POST', body: JSON.stringify({ step: selectedStep, new_name: newName }),
  });
  selectedUniv = newName;
  await refreshState();
}

async function mergeUniv(name) {
  await api(`/api/universes/${encodeURIComponent(name)}/merge`, { method: 'POST', body: '{}' });
  await refreshState();
}
async function mergeSelected() { if (selectedUniv) await mergeUniv(selectedUniv); }
async function delUniv(name) {
  await api(`/api/universes/${encodeURIComponent(name)}`, { method: 'DELETE' });
  if (selectedUniv === name) selectedUniv = null;
  await refreshState();
}

async function launchMission() {
  const repo = document.getElementById('m-repo').value.trim();
  const agent = document.getElementById('m-agent').value;
  const n = parseInt(document.getElementById('m-n').value, 10);
  const prompt = document.getElementById('m-prompt').value.trim();
  const verify = document.getElementById('m-verify').value.trim();
  if (!prompt) return;
  if (n > 1) {
    await api('/api/universes/try', {
      method: 'POST', body: JSON.stringify({ repo_path: repo, prompt, n, verify_cmd: verify }),
    });
  } else {
    await api('/api/universes/work', {
      method: 'POST', body: JSON.stringify({ repo_path: repo, prompt, agent, verify_cmd: verify }),
    });
  }
  await refreshState();
}

// Live SSE connection
function connectSSE() {
  const es = new EventSource('/api/events');
  es.onmessage = () => refreshState();
  es.onerror = () => {
    document.getElementById('sse-dot').className = 'dot amber';
    document.getElementById('sse-lbl').textContent = 'Reconnecting...';
  };
  es.onopen = () => {
    document.getElementById('sse-dot').className = 'dot';
    document.getElementById('sse-lbl').textContent = 'Live SSE';
  };
}

refreshState();
connectSSE();
setInterval(refreshState, 5000);
</script>
</body>
</html>
"""


class CockpitRuntime:
    def __init__(self, root: Path, api_key: str, gate_port: int = 18388) -> None:
        self.root = root
        self.gate_port = gate_port
        self.gate_url = f"http://127.0.0.1:{gate_port}"
        self._sse_lock = threading.Lock()
        self._sse_clients: list[queue.Queue] = []

        self.radar = SecurityRadar(root / "security_radar.jsonl", on_event=self.broadcast)
        self.inbox = ApprovalInbox(self.radar, on_event=self.broadcast, hold_timeout_s=120.0)
        self.gate = AsterGateServer(
            host="127.0.0.1",
            port=gate_port,
            inbox=self.inbox,
            radar=self.radar,
            api_key=api_key,
        )
        self.gate.start()
        self.um = UniverseManager(root=root, gate_url=self.gate_url, radar=self.radar, on_event=self.broadcast)
        self.uname = subprocess.run(["uname", "-sr"], text=True, capture_output=True).stdout.strip()

    def broadcast(self, event: dict[str, Any]) -> None:
        payload = f"data: {json.dumps(event, ensure_ascii=False)}\n\n".encode("utf-8")
        with self._sse_lock:
            dead = []
            for q in self._sse_clients:
                try:
                    q.put_nowait(payload)
                except queue.Full:
                    dead.append(q)
            for q in dead:
                self._sse_clients.remove(q)

    def add_sse_client(self) -> queue.Queue:
        q: queue.Queue = queue.Queue(maxsize=64)
        with self._sse_lock:
            self._sse_clients.append(q)
        return q

    def remove_sse_client(self, q: queue.Queue) -> None:
        with self._sse_lock:
            if q in self._sse_clients:
                self._sse_clients.remove(q)

    def snapshot_state(self) -> dict[str, Any]:
        return {
            "uname": self.uname,
            "root": str(self.root),
            "gate_url": self.gate_url,
            "shield": self.um.shield_info,
            "pkg_caches": self.um.pkg_caches,
            "cost": self.um.cost_stats,
            "universes": self.um.list_universes(),
            "approvals": self.inbox.list_all(),
            "radar": self.radar.recent(50),
            "adapters": detect_agent_adapters(),
        }


def run_cockpit_server(host: str, port: int, gate_port: int, root: Path, api_key: str) -> None:
    rt = CockpitRuntime(root=root, api_key=api_key, gate_port=gate_port)

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt: str, *args: Any) -> None:
            pass

        def _read_json(self) -> dict[str, Any]:
            cl = int(self.headers.get("Content-Length", "0") or "0")
            if cl <= 0:
                return {}
            return json.loads(self.rfile.read(cl).decode("utf-8", "replace"))

        def _send_bytes(self, code: int, body: bytes, ctype: str = "application/json") -> None:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def _send_json(self, code: int, obj: Any) -> None:
            self._send_bytes(code, json.dumps(obj, ensure_ascii=False).encode("utf-8"))

        def _handle_preview_proxy(self, uname: str, subpath: str) -> None:
            try:
                meta = rt.um._load_umeta(uname)
                target_port = int(meta["preview_port"])
            except Exception:
                self._send_json(404, {"error": f"Universe '{uname}' not found"})
                return
            try:
                conn = http.client.HTTPConnection("127.0.0.1", target_port, timeout=10)
                conn.request(self.command, subpath or "/")
                resp = conn.getresponse()
                body = resp.read()
                self.send_response(resp.status, resp.reason)
                for hk, hv in resp.getheaders():
                    if hk.lower() in ("transfer-encoding", "connection", "content-length"):
                        continue
                    self.send_header(hk, hv)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)
                conn.close()
            except Exception as exc:
                self._send_bytes(
                    502,
                    f"Preview server for `{uname}` on :{target_port} not listening ({exc})".encode("utf-8"),
                    ctype="text/plain; charset=utf-8",
                )

        def do_GET(self) -> None:
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            if path == "/" or path == "/index.html":
                self._send_bytes(200, COCKPIT_HTML.encode("utf-8"), ctype="text/html; charset=utf-8")
                return
            if path == "/api/state":
                self._send_json(200, rt.snapshot_state())
                return
            if path == "/api/adapters":
                self._send_json(200, {"adapters": detect_agent_adapters(), "caches": rt.um.pkg_caches})
                return
            if path == "/api/events":
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Connection", "keep-alive")
                self.end_headers()
                q = rt.add_sse_client()
                try:
                    self.wfile.write(b"data: {\"type\":\"connected\"}\n\n")
                    self.wfile.flush()
                    while True:
                        try:
                            chunk = q.get(timeout=15)
                            self.wfile.write(chunk)
                            self.wfile.flush()
                        except queue.Empty:
                            self.wfile.write(b": keepalive\n\n")
                            self.wfile.flush()
                except Exception:
                    pass
                finally:
                    rt.remove_sse_client(q)
                return
            if path.startswith("/preview/"):
                rest = path[len("/preview/"):]
                parts = rest.split("/", 1)
                uname = urllib.parse.unquote(parts[0])
                sub = "/" + parts[1] if len(parts) > 1 else "/"
                if parsed.query:
                    sub += "?" + parsed.query
                self._handle_preview_proxy(uname, sub)
                return
            if path.startswith("/api/universes/") and path.endswith("/diff"):
                uname = urllib.parse.unquote(path[len("/api/universes/"):-len("/diff")])
                try:
                    self._send_json(200, rt.um.diff_vs_host(uname))
                except Exception as exc:
                    self._send_json(404, {"error": str(exc)})
                return
            if path.startswith("/api/universes/") and path.endswith("/timeline"):
                uname = urllib.parse.unquote(path[len("/api/universes/"):-len("/timeline")])
                try:
                    meta = rt.um._load_umeta(uname)
                    self._send_json(200, {"universe": uname, "current_step": meta["current_step"], "timeline": meta["timeline"]})
                except Exception as exc:
                    self._send_json(404, {"error": str(exc)})
                return
            self._send_json(404, {"error": "not found"})

        def do_POST(self) -> None:
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            data = self._read_json()
            try:
                if path == "/api/universes/create":
                    meta = rt.um.create_universe(
                        name=data["name"],
                        repo_path=data.get("repo_path"),
                        agent=data.get("agent", "aster"),
                        prompt=data.get("prompt", ""),
                    )
                    self._send_json(200, meta)
                    return
                if path == "/api/universes/work":
                    name = data.get("name") or f"work-{int(time.time()) % 10000}"
                    repo_path = data.get("repo_path")
                    prompt = data.get("prompt", "")
                    agent = data.get("agent", "aster")
                    verify_cmd = data.get("verify_cmd", "")
                    sync_mode = bool(data.get("sync", False))
                    meta = rt.um.create_universe(name=name, repo_path=repo_path, agent=agent, prompt=prompt)
                    def worker():
                        if agent == "aster":
                            rt.um.run_native_agent(name, prompt, verify_cmd=verify_cmd, max_turns=int(data.get("max_turns", 6)))
                        else:
                            rt.um.run_external_agent(name, agent, prompt, verify_cmd=verify_cmd)
                    if sync_mode:
                        worker()
                        self._send_json(200, rt.um._load_umeta(name))
                    else:
                        threading.Thread(target=worker, daemon=True).start()
                        self._send_json(202, meta)
                    return
                if path == "/api/universes/try":
                    repo_path = data["repo_path"]
                    prompt = data["prompt"]
                    n = int(data.get("n", 3))
                    verify_cmd = data.get("verify_cmd", "")
                    preview_cmd = data.get("preview_cmd", "")
                    sync_mode = bool(data.get("sync", False))
                    if sync_mode:
                        res = rt.um.try_parallel(
                            repo_path,
                            prompt,
                            n=n,
                            verify_cmd=verify_cmd,
                            max_turns=int(data.get("max_turns", 6)),
                            preview_cmd=preview_cmd,
                        )
                        self._send_json(200, res)
                    else:
                        threading.Thread(
                            target=rt.um.try_parallel,
                            args=(repo_path, prompt, n, verify_cmd, "try", 6, preview_cmd),
                            daemon=True,
                        ).start()
                        self._send_json(202, {"status": "started", "n": n})
                    return
                if path.startswith("/api/universes/") and path.endswith("/preview/start"):
                    uname = urllib.parse.unquote(path[len("/api/universes/"):-len("/preview/start")])
                    res = rt.um.start_preview_server(uname, data.get("cmd", "python3 app.py"))
                    self._send_json(200, res)
                    return
                if path.startswith("/api/universes/") and path.endswith("/exec"):
                    uname = urllib.parse.unquote(path[len("/api/universes/"):-len("/exec")])
                    cmd = data["cmd"]
                    rc, out = rt.um.exec_in_universe(uname, cmd, timeout=int(data.get("timeout", 30)))
                    if data.get("snapshot", True):
                        rt.um.snapshot_turn(uname, cmd, rc, out)
                    self._send_json(200, {"rc": rc, "output": out})
                    return
                if path.startswith("/api/universes/") and path.endswith("/rewind"):
                    uname = urllib.parse.unquote(path[len("/api/universes/"):-len("/rewind")])
                    res = rt.um.rewind_universe(uname, data["step"])
                    self._send_json(200, res)
                    return
                if path.startswith("/api/universes/") and path.endswith("/fork"):
                    uname = urllib.parse.unquote(path[len("/api/universes/"):-len("/fork")])
                    res = rt.um.fork_from_step(uname, data["step"], data["new_name"])
                    self._send_json(200, res)
                    return
                if path.startswith("/api/universes/") and path.endswith("/merge"):
                    uname = urllib.parse.unquote(path[len("/api/universes/"):-len("/merge")])
                    res = rt.um.merge_to_host(uname)
                    self._send_json(200, res)
                    return
                if path.startswith("/api/approvals/") and path.endswith("/decide"):
                    aid = urllib.parse.unquote(path[len("/api/approvals/"):-len("/decide")])
                    res = rt.inbox.decide(aid, data.get("decision", "deny"))
                    if res is None:
                        self._send_json(404, {"error": "approval not found"})
                    else:
                        self._send_json(200, res)
                    return
                self._send_json(404, {"error": "unknown endpoint"})
            except Exception as exc:
                self._send_json(500, {"error": str(exc)})

        def do_DELETE(self) -> None:
            path = urllib.parse.urlparse(self.path).path
            if path.startswith("/api/universes/"):
                uname = urllib.parse.unquote(path[len("/api/universes/"):])
                rt.um.delete_universe(uname)
                self._send_json(200, {"deleted": uname})
                return
            self._send_json(404, {"error": "not found"})

    class ReusableServer(http.server.ThreadingHTTPServer):
        allow_reuse_address = True
        daemon_threads = True

    srv = ReusableServer((host, port), Handler)
    print(f"ASTER_COCKPIT_READY ui=http://{host}:{port} gate=http://127.0.0.1:{gate_port} root={root}", flush=True)

    def _stop(_sig, _frame):
        rt.gate.stop()
        sys.exit(0)

    signal.signal(signal.SIGTERM, _stop)
    srv.serve_forever()


def main() -> int:
    ap = argparse.ArgumentParser(description="Asterinas Personal Agentic OS Cockpit")
    ap.add_argument("--host", default="0.0.0.0")
    ap.add_argument("--port", type=int, default=7700)
    ap.add_argument("--gate-port", type=int, default=18388)
    ap.add_argument("--root", type=Path, default=DEFAULT_ROOT)
    ap.add_argument("--key-from-stdin", action="store_true")
    args = ap.parse_args()

    api_key = os.environ.get("DEEPSEEK_API_KEY", "").strip()
    if args.key_from_stdin:
        line = sys.stdin.readline().strip()
        if line:
            api_key = json.loads(line).get("key", "").strip()

    run_cockpit_server(args.host, args.port, args.gate_port, args.root, api_key)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

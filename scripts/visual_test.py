#!/usr/bin/env python3
"""Tes visual otomatis dashboard NekoRouter (mobile 390x844).

Default mengetes dashboard ASLI static/dashboard.html (bukan preview
yang bisa basi). Preview hanya dites bila diminta eksplisit lewat
--file. Untuk target file, file disajikan lewat HTTP localhost sesaat
dan /api/** di-mock dengan data contoh kaya (Pool tiga custom
provider berkey, satu custom provider tanpa key, combo ber-members), supaya
dashboard asli bisa dirender tanpa server/kredensial asli. Preview
punya mock sendiri di dalam file, jadi mock route tidak akan terpakai
di sana, tapi pemeriksaan isi yang sama tetap berlaku.

Per tab utama (Status, Model, Add Key, Pool Key, Lainnya) script:
  - mengambil screenshot viewport 390x844 ke visual-tests/
  - memeriksa navigasi tab (.tabs + tombol data-tab) ada dan terlihat
  - memeriksa section tab aktif terlihat
  - mendeteksi overflow horizontal (scrollWidth + elemen yang keluar viewport)
  - mendeteksi teks teknis bocor ke teks terlihat:
    serviceKinds, modelsFetcher, passthroughModels
  - mengumpulkan error console / pageerror / request gagal

Keluar 0 bila semua lulus, 1 bila ada kegagalan, 2 bila setup tidak bisa
jalan (playwright/target tidak ada). Laporan JSON ditulis ke
visual-tests/report.json.

Contoh:
  python3 scripts/visual_test.py --all-tabs       # dashboard asli + sub-tab
  python3 scripts/visual_test.py --file ../../your_files/preview-dashboard-neko-route.html --all-tabs
  VISUAL_TEST_API_KEY=... python3 scripts/visual_test.py --url http://127.0.0.1:20128/
"""

from __future__ import annotations

import argparse
import functools
import http.server
import json
import os
import shutil
import struct
import sys
import threading
import urllib.parse
from datetime import datetime, timezone
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
VIEWPORT = {"width": 390, "height": 844}
LEAKED_TERMS = ["serviceKinds", "modelsFetcher", "passthroughModels", "Headroom", "OAuth", "password master"]
MAIN_TABS = [
    ("status", "Status"),
    ("models", "Model"),
    ("custom", "Add Key"),
    ("pool", "Pool Key"),
    ("more", "Lainnya"),
]
# Sub-tab yang dibuka lewat tombol data-goto di tab "Lainnya".
EXTRA_TABS = [
    ("quota", "Kuota"),
    ("combos", "Combo"),
    ("usage", "Usage"),
    ("logs", "Log"),
    ("playground", "Playground"),
    ("settings", "Atur"),
]

# Respons mock /api/** untuk target file (dashboard asli tanpa server).
# Data contoh kaya, bentuknya mengikuti yang dibaca
# static/dashboard.html: hanya custom provider dan combo. Pool berisi
# tiga custom provider berkey (Tes, Gateway Pribadi Saya Sekali,
# Cadangan); custom provider Tanpa Daftar belum berkey dan tidak boleh
# muncul di Pool. Combo memakai members. Semua key palsu berlabel contoh.
def _pool_key(kid, owner, name, label, status="sehat", enabled=True):
    return {"id": kid, "owner": owner, "owner_name": name, "custom": True,
            "label": label, "masked": "contoh-••••" + label[-4:].lower(),
            "last4": label[-4:].lower(), "status": status,
            "enabled": enabled, "priority": kid, "rate_limit_rpm": 0,
            "cooldown_secs": 600 if status == "istirahat" else 0,
            "last_error": "429 contoh" if status == "istirahat" else "",
            "today": {"requests": 10, "errors": 0, "tokens": 12000,
                      "avg_latency_ms": 800}}


def _mock_models():
    """457 model custom/combo: mayoritas model custom panjang dengan
    badge di luar daftar model + tanpa harga (kombinasi yang membuat
    baris Model tumpang tindih di v0.11.0), sisanya custom lain/combo/
    istirahat/nonaktif. Mock lama cuma sedikit model tanpa badge itu,
    jadi bug layout-nya tidak pernah terpicu di tes."""
    models = [
        {"id": "gateway-pribadi-saya/vendor-istirahat/model-panjang:free",
         "provider": "Gateway Pribadi Saya Sekali",
         "prefix": "gateway-pribadi-saya",
         "model": "vendor-istirahat/model-panjang:free",
         "source": "custom", "status": "istirahat",
         "wake_at": 1798765432, "passthrough": True,
         "pricing_status": "tanpa_harga"},
        {"id": "gateway-pribadi-saya/model-andalan:free",
         "provider": "Gateway Pribadi Saya Sekali",
         "prefix": "gateway-pribadi-saya", "model": "model-andalan:free",
         "source": "custom", "status": "aktif",
         "pricing_status": "tanpa_harga"},
        {"id": "combo-hemat", "provider": "Combo", "prefix": "combo-hemat",
         "model": "combo-hemat", "source": "combo", "status": "aktif",
         "pricing_status": "tergantung_anggota"},
    ]
    for i in range(437):
        models.append({
            "id": f"gateway-pribadi-saya/vendor{i % 37}/model-panjang-{i}:free",
            "provider": "Gateway Pribadi Saya Sekali",
            "prefix": "gateway-pribadi-saya",
            "model": f"vendor{i % 37}/model-panjang-{i}:free",
            "source": "custom", "status": "aktif",
            "passthrough": True, "pricing_status": "tanpa_harga"})
    for i in range(15):
        models.append({
            "id": f"tes/model-{i}", "provider": "Tes",
            "prefix": "tes", "model": f"model-{i}",
            "source": "custom", "status": "aktif"})
    models.append({"id": "tes/model-andalan", "provider": "Tes",
                   "prefix": "tes", "model": "model-andalan",
                   "source": "custom", "status": "aktif"})
    models.append({"id": "cadangan/model-nonaktif", "provider": "Cadangan",
                   "prefix": "cadangan", "model": "model-nonaktif",
                   "source": "custom", "status": "nonaktif"})
    assert len(models) == 457, len(models)
    return models


MOCK_API = [
    ("/api/status", {"version": "0.1.0", "uptime_secs": 3600,
                     "models_active": 455, "models_total": 457,
                     "models_resting": 1,
                     "custom_providers_active": 3,
                     "custom_providers_total": 4,
                     "custom_providers_resting": 0,
                     "combos_total": 1, "requests_total": 42,
                     "pool_summary": {"total_keys": 4, "healthy_keys": 3,
                                      "enabled_keys": 4, "owners": 3,
                                      "resting_keys": 1,
                                      "disabled_keys": 0},
                     "alerts": [], "pool_thin": [],
                     "backups": {"count": 1, "keep": 7,
                                 "last_backup_at": 1700000000}}),
    ("/api/health", {"items": [
        {"label": "Tes 1", "name": "Tes", "owner": "custom:1",
         "custom": True, "health_status": "sehat", "ok": True,
         "latency_ms": 420, "checked_at": 1700000000},
        {"label": "Gateway Pribadi Saya Sekali 1",
         "name": "Gateway Pribadi Saya Sekali", "owner": "custom:2",
         "custom": True, "health_status": "sehat", "ok": True,
         "latency_ms": 610, "checked_at": 1700000000},
    ], "healthy": 2, "total": 2}),
    ("/api/models", {"data": _mock_models(),
                     "passthrough_providers": [
                         {"prefix": "tanpa-daftar",
                          "provider": "Tanpa Daftar",
                          "source": "custom"}]}),
    ("/api/custom-providers", [
        {"id": 1, "name": "Tes", "prefix": "tes",
         "base_url": "https://tes.contoh.id/v1", "format": "openai",
         "models": ["model-andalan", "model-cepat"], "headers": {},
         "enabled": True, "has_key": True, "accounts": 1},
        {"id": 2, "name": "Gateway Pribadi Saya Sekali",
         "prefix": "gateway-pribadi-saya",
         "base_url": "https://gateway.contoh.id/v1",
         "format": "anthropic", "models": ["model-andalan:free"],
         "headers": {}, "enabled": True, "has_key": True, "accounts": 2},
        {"id": 3, "name": "Cadangan", "prefix": "cadangan",
         "base_url": "http://127.0.0.1:11434", "format": "ollama",
         "models": ["model-cadangan"], "headers": {}, "enabled": True,
         "has_key": True, "accounts": 1},
        {"id": 4, "name": "Tanpa Daftar", "prefix": "tanpa-daftar",
         "base_url": "https://tanpa-daftar.contoh.id/v1",
         "format": "gemini", "models": [], "headers": {},
         "enabled": True, "has_key": False, "accounts": 0},
    ]),
    ("/api/combos", [
        {"id": 1, "name": "combo-hemat", "strategy": "fallback",
         "members": ["tes/model-andalan",
                     "gateway-pribadi-saya/model-andalan:free",
                     "cadangan/model-cadangan"]},
    ]),
    ("/api/pool", {
        "keys": [
            _pool_key(1, "custom:1", "Tes", "Tes 1"),
            _pool_key(2, "custom:2", "Gateway Pribadi Saya Sekali",
                      "Gateway Pribadi Saya Sekali 1"),
            _pool_key(3, "custom:2", "Gateway Pribadi Saya Sekali",
                      "Gateway Pribadi Saya Sekali 2",
                      status="istirahat"),
            _pool_key(4, "custom:3", "Cadangan", "Cadangan 1"),
        ],
        "groups": [
            {"owner": "custom:1", "name": "Tes", "custom": True,
             "total": 1, "healthy": 1, "enabled": 1, "disabled": 0,
             "resting": 0, "strategy": "priority", "sticky": 1},
            {"owner": "custom:2", "name": "Gateway Pribadi Saya Sekali",
             "custom": True, "total": 2, "healthy": 1, "enabled": 2,
             "disabled": 0, "resting": 1, "strategy": "round_robin",
             "sticky": 5},
            {"owner": "custom:3", "name": "Cadangan", "custom": True,
             "total": 1, "healthy": 1, "enabled": 1, "disabled": 0,
             "resting": 0, "strategy": "priority", "sticky": 1},
        ]}),
    ("/api/quota", {"items": [
        {"owner": "custom:1", "custom": True, "label": "Tes 1",
         "name": "Tes", "prefix": "tes", "used": 12000, "limit": 100000,
         "remaining": 88000, "unit": "token", "percent_used": 12,
         "available": True, "checked_at": 1700000000,
         "note": "Data lokal contoh."},
        {"owner": "custom:2", "custom": True,
         "label": "Gateway Pribadi Saya Sekali 1",
         "name": "Gateway Pribadi Saya Sekali",
         "prefix": "gateway-pribadi-saya", "used": 450, "limit": 500,
         "remaining": 50, "unit": "request", "percent_used": 90,
         "available": True, "warning": True,
         "checked_at": 1700000000, "note": "Data lokal contoh."},
    ], "warnings": []}),
    ("/api/gateway-keys", {"items": []}),
    ("/api/usage/analytics", {
        "total_requests": 42, "total_tokens_in": 30000,
        "total_tokens_out": 12000, "total_cost_usd": 0.42,
        "total_cost_idr": 6720, "idr_rate": 16000,
        "by_day": [{"day": "2026-12-18", "requests": 42,
                    "tokens_in": 30000, "tokens_out": 12000,
                    "errors": 1, "cost_usd": 0.42}],
        "by_provider": [
            {"provider": "tes", "requests": 25, "tokens_in": 18000,
             "tokens_out": 7000, "errors": 0, "cost_usd": 0.25},
            {"provider": "gateway-pribadi-saya", "requests": 17,
             "tokens_in": 12000, "tokens_out": 5000, "errors": 1,
             "cost_usd": 0.17},
        ],
        "by_model": [
            {"provider": "tes", "model": "model-andalan",
             "source": "custom", "requests": 25, "tokens_in": 18000,
             "tokens_out": 7000, "errors": 0, "cost_usd": 0.25},
        ],
        "by_gateway_key": [],
        "pricing": [{"provider": "tes", "model": "model-andalan",
                     "input_usd_per_1m": 0.5, "output_usd_per_1m": 1.5}],
    }),
    ("/api/usage", {"total_requests": 42, "total_tokens_in": 30000,
                    "total_tokens_out": 12000,
                    "by_provider": [
                        {"provider": "tes", "requests": 25,
                         "tokens_in": 18000, "tokens_out": 7000},
                    ],
                    "recent": [
                        {"ts": 1700000000, "provider": "tes",
                         "model": "tes/model-andalan", "status": 200,
                         "latency_ms": 420},
                    ]}),
    ("/api/pricing", {"ok": True, "saved": 1}),
    ("/api/logs", {"items": []}),
    ("/api/settings", {"rtk_enabled": True, "caveman_enabled": False,
                       "ponytail_enabled": True, "pxpipe_enabled": True}),
    ("/api/backups", {"backups": []}),
    ("/api/search", {"results": []}),
    ("/api/update/check", {"ok": True, "current": "0.1.0",
                           "latest": "0.1.0", "update_available": False}),
]


def mock_payload(path: str):
    for prefix, payload in MOCK_API:
        if path == prefix or path.startswith(prefix + "/") or path.startswith(prefix + "?"):
            return payload
    return {"ok": True, "items": [], "data": []}


def png_size(path: Path):
    try:
        with path.open("rb") as fh:
            head = fh.read(24)
        if head[:8] != b"\x89PNG\r\n\x1a\n":
            return None
        width, height = struct.unpack(">II", head[16:24])
        return [width, height]
    except OSError:
        return None


def chromium_candidates():
    """Kandidat executable Chromium di luar paket Playwright (fallback)."""
    out = []
    for env in ("CHROMIUM_PATH", "PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH"):
        if os.environ.get(env):
            out.append(os.environ[env])
    for name in ("chromium", "chromium-browser", "google-chrome",
                 "google-chrome-stable", "chrome"):
        found = shutil.which(name)
        if found:
            out.append(found)
    cache = Path.home() / ".cache" / "ms-playwright"
    if cache.is_dir():
        # Terbaru dulu; chrome penuh sebelum headless_shell.
        builds = sorted(cache.glob("chromium-*"), reverse=True)
        for build in builds:
            out.extend(str(p) for p in sorted(build.rglob("chrome"))
                       if p.is_file())
        for build in sorted(cache.glob("chromium_headless_shell-*"), reverse=True):
            out.extend(str(p) for p in sorted(build.rglob("headless_shell"))
                       if p.is_file())
    meta = Path("/opt/meta-chromium/chrome")
    if meta.is_file():
        out.append(str(meta))
    seen, unique = set(), []
    for item in out:
        if item not in seen:
            seen.add(item)
            unique.append(item)
    return unique


def launch_browser(playwright):
    """Coba Chromium paket Playwright dulu, lalu kandidat lokal."""
    errors = []
    for exe in [None] + chromium_candidates():
        try:
            kwargs = {"headless": True,
                      "args": ["--no-sandbox", "--disable-dev-shm-usage"]}
            if exe:
                kwargs["executable_path"] = exe
            browser = playwright.chromium.launch(**kwargs)
            return browser, (exe or "playwright-bundled")
        except Exception as exc:  # noqa: BLE001 - dicoba kandidat berikutnya
            errors.append(f"{exe or 'playwright-bundled'}: {exc}")
    raise RuntimeError("Tidak bisa launch Chromium:\n" + "\n".join(errors))


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):  # noqa: D102
        pass


def serve_file(path: Path):
    """Sajikan folder file target di 127.0.0.1 port acak. Return (url, server)."""
    handler = functools.partial(QuietHandler, directory=str(path.parent))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    quoted = urllib.parse.quote(path.name)
    return f"http://127.0.0.1:{server.server_address[1]}/{quoted}", server


# Pemeriksaan DOM per tab, dijalankan di halaman.
INSPECT_JS = """
({tab, leakedTerms, expectedWidth}) => {
  // Acuan overflow adalah lebar viewport target, BUKAN window.innerWidth:
  // konten yang terlalu lebar bisa melebarkan layout viewport mobile
  // (innerWidth ikut membesar), sehingga overflow-nya tersembunyi bila
  // dibandingkan ke innerWidth sendiri.
  const vw = expectedWidth;
  const visible = (el) => {
    if (!el) return false;
    const cs = getComputedStyle(el);
    const r = el.getBoundingClientRect();
    return cs.display !== 'none' && cs.visibility !== 'hidden' &&
           Number(cs.opacity) !== 0 && r.width > 0 && r.height > 0;
  };
  const nav = document.querySelector('.tabs');
  const navButtons = [...document.querySelectorAll('.tabs button[data-tab]')].map((b) => {
    const r = b.getBoundingClientRect();
    return {
      tab: b.dataset.tab,
      label: (b.innerText || '').trim(),
      visible: visible(b),
      left: Math.round(r.left), right: Math.round(r.right),
      width: Math.round(r.width), height: Math.round(r.height),
    };
  });
  const section = document.getElementById('tab-' + tab);
  const login = document.getElementById('login');
  const pinLock = document.getElementById('pin-lock');

  // Overflow horizontal: lebar dokumen + elemen terlihat yang keluar
  // viewport dan tidak di-clip ancestor yang bisa scroll-x / hidden.
  const clipped = (el) => {
    let node = el.parentElement;
    while (node && node !== document.body) {
      const ox = getComputedStyle(node).overflowX;
      if (ox === 'auto' || ox === 'scroll' || ox === 'hidden' || ox === 'clip') return true;
      node = node.parentElement;
    }
    return false;
  };
  const offenders = [];
  for (const el of document.querySelectorAll('body *')) {
    if (!visible(el)) continue;
    const r = el.getBoundingClientRect();
    if (r.right <= vw + 1 && r.left >= -1) continue;
    if (clipped(el)) continue;
    // Lewati ancestor yang hanya ikut melebar karena anaknya; laporkan
    // elemen terdalam saja supaya daftarnya bisa ditindaklanjuti.
    offenders.push({
      tag: el.tagName.toLowerCase(),
      id: el.id || '',
      className: String(el.className && el.className.baseVal !== undefined
                        ? el.className.baseVal : el.className || '').slice(0, 80),
      left: Math.round(r.left), right: Math.round(r.right),
      width: Math.round(r.width),
      text: (el.innerText || el.value || '').trim().replace(/\\s+/g, ' ').slice(0, 80),
      depth: (() => { let d = 0, n = el; while (n.parentElement) { d++; n = n.parentElement; } return d; })(),
    });
  }
  offenders.sort((a, b) => b.depth - a.depth);
  const deepest = [];
  for (const o of offenders) {
    if (deepest.length >= 10) break;
    deepest.push(o);
  }

  // Tumpang tindih vertikal: isi baris/kartu yang meluber keluar
  // wadahnya menimpa baris berikutnya. Ini kelas bug Model v0.11.0:
  // tinggi baris virtual tetap, badge membungkus dua baris, isinya
  // keluar wadah. Pemeriksaan overflow horizontal lama tidak
  // menangkapnya karena tidak ada yang keluar viewport menyamping.
  const overlaps = [];
  const rowSel = '.model-row,.pool-row,.data-row,.item,' +
                 '.log-row,.health-row,.switch-row,.passthrough-row,.alert-btn';
  const sectionEl = document.getElementById('tab-' + tab);
  if (sectionEl && visible(sectionEl)) {
    for (const row of sectionEl.querySelectorAll(rowSel)) {
      if (!visible(row)) continue;
      const rr = row.getBoundingClientRect();
      for (const el of row.querySelectorAll('*')) {
        if (!visible(el)) continue;
        const pos = getComputedStyle(el).position;
        if (pos === 'absolute' || pos === 'fixed') continue;
        const r = el.getBoundingClientRect();
        if (r.bottom > rr.bottom + 1 || r.top < rr.top - 1 ||
            r.right > rr.right + 1 || r.left < rr.left - 1) {
          overlaps.push({
            row: String(row.className).slice(0, 40),
            rowText: (row.innerText || '').trim().replace(/\\s+/g, ' ').slice(0, 60),
            el: el.tagName.toLowerCase() + '.' + String(el.className).slice(0, 40),
            elText: (el.innerText || '').trim().replace(/\\s+/g, ' ').slice(0, 60),
            overflowBottom: Math.round(Math.max(r.bottom - rr.bottom,
                                               r.right - rr.right)),
          });
          break; // satu laporan per baris cukup
        }
      }
      if (overlaps.length >= 8) break;
    }
    // Baris virtual berurutan tidak boleh saling menimpa.
    const mrows = [...sectionEl.querySelectorAll('.model-row')].filter(visible)
      .sort((a, b) => a.getBoundingClientRect().top - b.getBoundingClientRect().top);
    for (let i = 1; i < mrows.length; i++) {
      const prev = mrows[i - 1].getBoundingClientRect();
      const cur = mrows[i].getBoundingClientRect();
      if (cur.top < prev.bottom - 1) {
        overlaps.push({row: 'model-row berurutan', rowText: '',
                       el: 'model-row', elText: (mrows[i].innerText || '').slice(0, 60),
                       overflowBottom: Math.round(prev.bottom - cur.top)});
        break;
      }
    }
  }

  const bodyText = document.body ? (document.body.innerText || '') : '';
  return {
    overlaps,
    innerWidth: window.innerWidth,
    expectedWidth: vw,
    innerHeight: window.innerHeight,
    scrollWidth: document.documentElement.scrollWidth,
    bodyScrollWidth: document.body ? document.body.scrollWidth : null,
    navVisible: visible(nav),
    navButtons,
    sectionVisible: visible(section),
    loginVisible: visible(login),
    pinLockVisible: visible(pinLock),
    offenders: deepest,
    leaked: leakedTerms.filter((t) => bodyText.includes(t)),
    title: document.title,
  };
}
"""


def content_checks(page, tab):
    """Cek isi spesifik tab; [] bila lulus. Berlaku untuk mock dashboard
    asli maupun preview contoh (hanya custom provider dan combo)."""
    failures = []
    if tab == "models":
        count = page.inner_text("#model-count")
        if "457" not in count:
            failures.append(
                f"Model: hitungan harus 457 model custom/combo mock, dapat '{count}'")
        rows = page.evaluate(
            "document.querySelectorAll('.model-row').length")
        if rows < 5:
            failures.append(
                f"Model: baris virtual ter-render cuma {rows}, harusnya banyak")
        page.fill("#model-search", "")
        page.wait_for_timeout(400)
        page.evaluate(
            "const v = document.getElementById('model-virtual');"
            "if (v) { v.scrollTop = 0; v.dispatchEvent(new Event('scroll')); }")
        page.wait_for_timeout(300)
        info2 = page.evaluate(INSPECT_JS, {"tab": "models",
                                           "leakedTerms": LEAKED_TERMS,
                                           "expectedWidth": 100000})
        for o in info2.get("overlaps", []):
            failures.append(
                f"Model tanpa pencarian tumpang tindih: '{o['elText']}' "
                f"meluber {o['overflowBottom']}px keluar .{o['row']}")
        badges = page.evaluate(
            "[...document.querySelectorAll('.model-row .badge')]"
            ".map((e) => e.textContent.trim())")
        for want in ("Di luar daftar model", "Tanpa harga"):
            if not any(want in b for b in badges):
                failures.append(
                    f"Model: badge '{want}' tidak tampil pada hasil pencarian "
                    f"Free (badge: {sorted(set(badges))})")
    elif tab == "pool":
        owners = page.evaluate(
            "[...document.querySelectorAll('[data-pool-provider]')]"
            ".map((e) => e.dataset.poolProvider)")
        names = page.evaluate(
            "[...document.querySelectorAll('[data-pool-provider] summary h3')]"
            ".map((e) => e.textContent.trim())")
        for want in ("Tes", "Gateway Pribadi Saya Sekali", "Cadangan"):
            if not any(want.lower() in n.lower() for n in names):
                failures.append(
                    f"Pool tidak menampilkan custom provider berkey '{want}' "
                    f"(kartu: {names})")
        if owners != ["custom:1", "custom:2", "custom:3"]:
            failures.append(
                "Pool harus tepat 3 kartu custom berkey "
                f"(custom:1/custom:2/custom:3), dapat {owners}")
        if any("tanpa daftar" in n.lower() for n in names):
            failures.append(
                "Pool menampilkan custom provider Tanpa Daftar yang "
                f"belum berkey (kartu: {names})")
    elif tab == "custom":
        legacy = page.evaluate(
            "[...document.querySelectorAll('[id]')]"
            ".map((e) => e.id).filter((id) => id.startsWith('built' + 'in'))")
        if legacy:
            failures.append(f"Add Key: panel provider lama masih ada {legacy}")
        for field in ("#cp-name", "#cp-prefix", "#cp-base", "#cp-key",
                      "#cp-format", "#cp-models", "#cp-test",
                      "#cp-fetch-models", "#cp-submit"):
            if page.query_selector(field) is None:
                failures.append(f"Add Key: field/tombol custom {field} hilang")
        formats = page.evaluate(
            "[...document.querySelectorAll('#cp-format option')]"
            ".map((e) => e.value)")
        if formats != ["openai", "anthropic", "gemini", "ollama"]:
            failures.append(
                f"Add Key: format custom harus OpenAI/Anthropic/Gemini/"
                f"Ollama, dapat {formats}")
        text = page.inner_text("#tab-custom")
        for want in ("Tes", "Gateway Pribadi Saya Sekali", "Cadangan",
                     "Tanpa Daftar", "Ambil model dari Base URL",
                     "Tes koneksi"):
            if want not in text:
                failures.append(f"Add Key: teks custom '{want}' tidak tampil")
    elif tab == "status":
        text = page.inner_text("#tab-status")
        for want in ("Custom provider aktif", "Kesehatan custom provider"):
            if want not in text:
                failures.append(f"Status: label '{want}' tidak tampil")
    elif tab == "quota":
        text = page.inner_text("#tab-quota")
        for want in ("Tes 1", "Gateway Pribadi Saya Sekali 1",
                     "Data lokal"):
            if want not in text:
                failures.append(f"Kuota: data lokal custom '{want}' tidak tampil")
    elif tab == "usage":
        text = page.inner_text("#tab-usage")
        for want in ("Per custom provider", "tes"):
            if want not in text:
                failures.append(f"Usage: teks custom '{want}' tidak tampil")
    elif tab == "settings":
        # Lima bagian Atur: panel Hemat Token, panel Data, seksi Key
        # gateway (h2 di gateway-slot), panel Update, panel Notifikasi.
        # Sub-panel gateway (Key baru dibuat/Buat key gateway) bukan
        # bagian tersendiri.
        headings = page.evaluate(
            "['#settings-panel > h3', '#backup-panel > h3',"
            " '#gateway-slot .page-head h2', '#update-panel > h3',"
            " '#notification-panel > h3']"
            ".map((sel) => { const e = document.querySelector(sel);"
            " return e ? e.textContent.trim() : ''; })")
        for want in ("Hemat Token", "Data", "Key gateway", "Update",
                     "Notifikasi"):
            if not any(want.lower() in h.lower() for h in headings):
                failures.append(
                    f"Atur: bagian '{want}' hilang (panel: {headings})")
        if len(headings) != 5:
            failures.append(
                f"Atur harus lima bagian, dapat {len(headings)}: {headings}")
    elif tab == "combos":
        text = page.inner_text("#combo-body")
        for member in ("tes/model-andalan",
                       "gateway-pribadi-saya/model-andalan:free",
                       "cadangan/model-cadangan"):
            if member not in text:
                failures.append(
                    f"Combo: member '{member}' tidak tampil (members kosong?)")
        if "model anggota" not in text:
            failures.append("Combo: hitungan model anggota tidak tampil")
    return failures


def check_tab(page, tab, label, out_dir, settle_ms, console_errors, page_errors,
              failed_requests, seen_counts, viewport=None, suffix="",
              open_pool=False):
    """Klik tab, screenshot, periksa. Return dict hasil per tab."""
    viewport = viewport or VIEWPORT
    failures = []
    if tab in dict(MAIN_TABS):
        selector = f'.tabs button[data-tab="{tab}"]'
    else:
        # Sub-tab dibuka dari tab Lainnya.
        page.click('.tabs button[data-tab="more"]', timeout=5000)
        page.wait_for_timeout(settle_ms)
        selector = f'#tab-more [data-goto="{tab}"]'
    try:
        page.click(selector, timeout=5000)
    except Exception as exc:  # noqa: BLE001
        first = str(exc).splitlines()[0] if str(exc) else repr(exc)
        failures.append(f"tombol tab '{tab}' ({selector}) tidak bisa diklik: {first}")
    page.wait_for_timeout(settle_ms)
    try:
        page.wait_for_load_state("networkidle", timeout=3000)
    except Exception:  # noqa: BLE001 - polling log bisa menahan networkidle
        pass
    page.wait_for_timeout(250)

    # Interaksi sebelum screenshot: keadaan yang benar-benar dilihat
    # user, bukan tab kosong. Model dicari "Free" seperti screenshot
    # Jack (ratusan hasil berbadge di luar daftar + tanpa harga), Pool
    # dibuka kartunya pada pass tertentu.
    try:
        if tab == "models" and page.query_selector("#model-search"):
            page.fill("#model-search", "Free")
            page.wait_for_timeout(400)
            # Gulir daftar virtual ke tengah, baris hasil gulir juga
            # harus utuh, bukan hanya jendela pertama.
            page.evaluate(
                "const v = document.getElementById('model-virtual');"
                "if (v) { v.scrollTop = 68 * 120; v.dispatchEvent(new Event('scroll')); }")
            page.wait_for_timeout(300)
        if tab == "pool" and open_pool:
            page.evaluate(
                "document.querySelectorAll('details[data-pool-provider]')"
                ".forEach((d) => { d.open = true; })")
            page.wait_for_timeout(300)
    except Exception as exc:  # noqa: BLE001
        failures.append(f"interaksi pra-screenshot tab '{tab}' error: {exc}")

    info = page.evaluate(INSPECT_JS, {"tab": tab, "leakedTerms": LEAKED_TERMS,
                                      "expectedWidth": viewport["width"]})

    shot = out_dir / f"{tab}{suffix}.png"
    page.screenshot(path=str(shot), full_page=False)
    size = png_size(shot)
    if not shot.is_file() or shot.stat().st_size == 0:
        failures.append(f"screenshot {shot.name} kosong/tidak dibuat")
    elif size != [viewport["width"], viewport["height"]]:
        failures.append(f"screenshot {shot.name} ukuran {size}, "
                        f"harusnya {[viewport['width'], viewport['height']]}")

    # Navigasi tab hilang / kepotong.
    if not info["navVisible"]:
        failures.append("navigasi tab (.tabs) tidak terlihat")
    found = {b["tab"]: b for b in info["navButtons"]}
    for want_tab, want_label in MAIN_TABS:
        btn = found.get(want_tab)
        if btn is None:
            failures.append(f"tombol navigasi '{want_tab}' ({want_label}) hilang dari DOM")
        elif not btn["visible"]:
            failures.append(f"tombol navigasi '{want_tab}' ({want_label}) tidak terlihat")
        elif btn["left"] < -1 or btn["right"] > viewport["width"] + 1:
            failures.append(
                f"tombol navigasi '{want_tab}' keluar viewport "
                f"(left={btn['left']}, right={btn['right']}, "
                f"viewport={viewport['width']})")
        elif want_label.lower() not in btn["label"].lower():
            failures.append(f"label tombol '{want_tab}' adalah '{btn['label']}', "
                            f"harusnya mengandung '{want_label}'")

    if not info["sectionVisible"]:
        failures.append(f"section #tab-{tab} tidak terlihat setelah tab diklik")
    if info["loginVisible"]:
        failures.append("overlay login menutupi dashboard")
    if info["pinLockVisible"]:
        failures.append("overlay kunci PIN menutupi dashboard")

    # Overflow horizontal, diukur terhadap lebar viewport target.
    if info["innerWidth"] > viewport["width"] + 1:
        failures.append(f"layout viewport melebar: innerWidth={info['innerWidth']} > "
                        f"viewport={viewport['width']} (indikasi konten overflow)")
    widest = max(info["scrollWidth"], info["bodyScrollWidth"] or 0)
    if widest > viewport["width"] + 1:
        failures.append(f"overflow horizontal: scrollWidth={widest} > "
                        f"viewport={viewport['width']}")
    if info["offenders"]:
        detail = "; ".join(
            f"<{o['tag']}#{o['id']}.{o['className']}> left={o['left']} "
            f"right={o['right']} w={o['width']} '{o['text']}'"
            for o in info["offenders"][:5])
        failures.append(f"elemen keluar viewport horizontal: {detail}")

    if info.get("overlaps"):
        detail = "; ".join(
            f"isi <{o['el']}> '{o['elText']}' meluber {o['overflowBottom']}px "
            f"keluar .{o['row']} '{o['rowText']}'"
            for o in info["overlaps"][:5])
        failures.append(f"tumpang tindih vertikal: {detail}")

    if info["leaked"]:
        failures.append("teks teknis bocor ke UI: " + ", ".join(info["leaked"]))

    # Pemeriksaan isi per tab (mock kaya / preview contoh): Pool hanya
    # custom berkey, Add Key hanya form custom, Atur lima bagian,
    # combo members custom.
    try:
        failures.extend(content_checks(page, tab))
    except Exception as exc:  # noqa: BLE001
        failures.append(f"pemeriksaan isi tab '{tab}' error: {exc}")

    # Error console/page/request yang muncul sejak tab sebelumnya.
    new_console = console_errors[seen_counts["console"]:]
    new_page = page_errors[seen_counts["page"]:]
    new_failed = failed_requests[seen_counts["failed"]:]
    seen_counts.update(console=len(console_errors), page=len(page_errors),
                       failed=len(failed_requests))
    for err in new_console:
        failures.append(f"console error: {err}")
    for err in new_page:
        failures.append(f"page error: {err}")
    for err in new_failed:
        failures.append(f"request gagal: {err}")

    return {
        "tab": tab,
        "label": label,
        "screenshot": str(shot),
        "screenshot_bytes": shot.stat().st_size if shot.is_file() else 0,
        "screenshot_size": size,
        "ok": not failures,
        "failures": failures,
        "dom": info,
        "console_errors": new_console,
        "page_errors": new_page,
        "failed_requests": new_failed,
    }


def resolve_target(args):
    """Return (kind, value). kind: 'url' atau 'file'."""
    if args.url:
        return "url", args.url
    if args.file:
        return "file", Path(args.file).expanduser()
    if os.environ.get("DASHBOARD_URL"):
        return "url", os.environ["DASHBOARD_URL"]
    if os.environ.get("DASHBOARD_FILE"):
        return "file", Path(os.environ["DASHBOARD_FILE"]).expanduser()
    # Default dashboard ASLI. Preview bisa basi dan hanya dites bila
    # diminta eksplisit (--file / DASHBOARD_FILE).
    return "file", REPO / "static" / "dashboard.html"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--file", help="file HTML dashboard/preview lokal")
    parser.add_argument("--url", help="URL dashboard lokal yang sedang jalan")
    parser.add_argument("--out", default=str(REPO / "visual-tests"),
                        help="folder screenshot + report.json")
    parser.add_argument("--all-tabs", action="store_true",
                        help="ikutkan sub-tab Lainnya (quota/custom/combos/"
                             "usage/logs/playground/settings)")
    parser.add_argument("--tabs", help="daftar tab koma, mis. status,models,pool")
    parser.add_argument("--mock-api", action="store_true",
                        help="mock /api/** (default untuk target file)")
    parser.add_argument("--no-mock-api", action="store_true",
                        help="jangan mock /api/** walau target file")
    parser.add_argument("--settle-ms", type=int, default=700,
                        help="jeda setelah klik tab sebelum screenshot")
    args = parser.parse_args(argv)

    try:
        from playwright.sync_api import sync_playwright
    except ImportError:
        print("ERROR: paket playwright belum terpasang.\n"
              "  pip install playwright && python3 -m playwright install chromium",
              file=sys.stderr)
        return 2

    kind, target = resolve_target(args)
    server = None
    if kind == "file":
        if not target.is_file():
            print(f"ERROR: file target tidak ada: {target}", file=sys.stderr)
            return 2
        url, server = serve_file(target.resolve())
        target_desc = str(target)
    else:
        url, target_desc = target, target

    mock_api = (kind == "file" or args.mock_api) and not args.no_mock_api
    out_dir = Path(args.out).expanduser()
    out_dir.mkdir(parents=True, exist_ok=True)

    if args.tabs:
        wanted = [t.strip() for t in args.tabs.split(",") if t.strip()]
        labels = dict(MAIN_TABS + EXTRA_TABS)
        tabs = [(t, labels.get(t, t)) for t in wanted]
    else:
        tabs = list(MAIN_TABS) + (list(EXTRA_TABS) if args.all_tabs else [])

    console_errors, page_errors, failed_requests = [], [], []
    results = []
    browser_desc = None
    try:
        with sync_playwright() as playwright:
            browser, browser_desc = launch_browser(playwright)
            try:
                # Matriks QC: lebar HP sempit, HP umum, HP lebar gelap,
                # dan layar lebar. Satu lebar terang saja yang meloloskan
                # bug Model v0.11.0. Pass utama semua tab; pass lain
                # tab yang padat badge/baris.
                labels_all = dict(MAIN_TABS + EXTRA_TABS)
                if args.tabs:
                    passes = [(VIEWPORT, "light", "", tabs, False)]
                else:
                    def subset(names):
                        return [(t, labels_all[t]) for t in names
                                if t in labels_all]
                    passes = [
                        (VIEWPORT, "light", "", tabs, False),
                        ({"width": 320, "height": 700}, "light", "-320",
                         subset(["status", "models", "custom", "pool",
                                 "settings"]), True),
                        ({"width": 430, "height": 900}, "dark", "-430-dark",
                         subset(["status", "models", "pool", "settings"]),
                         True),
                        ({"width": 768, "height": 1024}, "light", "-768",
                         subset(["models", "pool"]), True),
                    ]
                api_key = os.environ.get("VISUAL_TEST_API_KEY") or (
                    "visual-test-key-palsu" if mock_api else "")
                seen = {"console": 0, "page": 0, "failed": 0}
                for viewport, scheme, suffix, pass_tabs, open_pool in passes:
                    context = browser.new_context(
                        viewport=viewport,
                        is_mobile=viewport["width"] < 600,
                        has_touch=True,
                        device_scale_factor=1,
                        locale="id-ID",
                        timezone_id="Asia/Jakarta",
                        color_scheme=scheme,
                        reduced_motion="reduce",
                        user_agent=("Mozilla/5.0 (Linux; Android 14; Pixel 8) "
                                    "AppleWebKit/537.36 (KHTML, like Gecko) "
                                    "Chrome/126.0 Mobile Safari/537.36"),
                    )
                    if api_key:
                        context.add_init_script(
                            "try { localStorage.setItem('nekorouter_api_key', "
                            + json.dumps(api_key) + ");"
                            " localStorage.setItem('nekorouter_theme', "
                            + json.dumps(scheme) + "); } catch (e) {}")
                    page = context.new_page()

                    def on_console(msg):
                        if msg.type == "error":
                            console_errors.append(msg.text)

                    page.on("console", on_console)
                    page.on("pageerror",
                            lambda exc: page_errors.append(str(exc)))

                    def on_request_failed(req):
                        if "favicon" not in req.url:
                            failed_requests.append(
                                f"{req.method} {req.url} ({req.failure})")
                    page.on("requestfailed", on_request_failed)

                    if mock_api:
                        def handle_api(route):
                            path = urllib.parse.urlparse(
                                route.request.url).path
                            route.fulfill(
                                status=200,
                                content_type="application/json",
                                body=json.dumps(mock_payload(path)))
                        page.route("**/api/**", handle_api)

                    page.goto(url, wait_until="domcontentloaded",
                              timeout=30000)
                    page.wait_for_timeout(args.settle_ms)
                    try:
                        page.wait_for_load_state("networkidle", timeout=5000)
                    except Exception:  # noqa: BLE001
                        pass

                    for tab, label in pass_tabs:
                        result = check_tab(
                            page, tab, label, out_dir, args.settle_ms,
                            console_errors, page_errors, failed_requests,
                            seen, viewport=viewport, suffix=suffix,
                            open_pool=open_pool)
                        result["viewport"] = viewport
                        result["color_scheme"] = scheme
                        results.append(result)
                        status = "OK  " if result["ok"] else "FAIL"
                        print(f"[{status}] {tab}{suffix} ({label}) -> "
                              f"{result['screenshot']} "
                              f"({result['screenshot_bytes']} bytes)")
                        for failure in result["failures"]:
                            print(f"       - {failure}")
                    context.close()
            finally:
                browser.close()
    except Exception as exc:  # noqa: BLE001 - laporkan sebagai setup error
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    finally:
        if server is not None:
            server.shutdown()

    ok = all(r["ok"] for r in results) and bool(results)
    report = {
        "ok": ok,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "target_kind": kind,
        "target": target_desc,
        "url_opened": url,
        "mock_api": mock_api,
        "viewport": VIEWPORT,
        "browser": browser_desc,
        "leaked_terms_checked": LEAKED_TERMS,
        "tabs": results,
        "console_errors_total": console_errors,
        "page_errors_total": page_errors,
        "failed_requests_total": failed_requests,
    }
    report_path = out_dir / "report.json"
    report_path.write_text(json.dumps(report, indent=2, ensure_ascii=False),
                           encoding="utf-8")
    print(f"\nTarget: {target_desc} (mock_api={mock_api}, browser={browser_desc})")
    print(f"Laporan: {report_path}")
    print("HASIL: " + ("LULUS semua tab" if ok else "ADA KEGAGALAN, lihat di atas"))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())

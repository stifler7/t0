"""Render the t0 brand board and export standalone assets in all formats.

usage: python brag-output/brand/render.py
"""
from pathlib import Path
import subprocess

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
ASSETS = REPO / "assets" / "brand"

ICON = """<html><body style="margin:0;background:transparent">
<div style="width:{s}px;height:{s}px;border-radius:{r}px;background:{bg};display:grid;place-items:center">
<img src="{mark}" width="{m}" height="{m}"></div></body></html>"""

HERO = """<!DOCTYPE html>
<html><head><meta charset="utf-8"><style>
* {{ box-sizing: border-box; margin: 0; padding: 0; }}
body {{
  width: {w}px; height: {h}px; overflow: hidden;
  font-family: Inter, -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
  background:
    radial-gradient(ellipse 46% 85% at 86% 24%, rgba(37,99,235,0.26), transparent 65%),
    radial-gradient(ellipse 38% 72% at 72% 88%, rgba(16,185,129,0.18), transparent 64%),
    #0C0C0E;
  background-image:
    radial-gradient(ellipse 46% 85% at 86% 24%, rgba(37,99,235,0.26), transparent 65%),
    radial-gradient(ellipse 38% 72% at 72% 88%, rgba(16,185,129,0.18), transparent 64%),
    repeating-linear-gradient(90deg, rgba(255,255,255,0.025) 0 1px, transparent 1px 40px);
  background-color: #0C0C0E;
  color: #F4F4F5;
  position: relative;
  padding: {pad}px;
  display: flex; flex-direction: column; justify-content: space-between;
  -webkit-font-smoothing: antialiased;
}}
.mono {{ font-family: 'JetBrains Mono', 'Cascadia Code', Consolas, monospace; font-variant-numeric: tabular-nums; }}
.top {{ display: flex; justify-content: space-between; align-items: center; }}
.brand {{ display: flex; align-items: center; gap: 16px; }}
.brand-name {{ font-size: {bsize}px; font-weight: 700; letter-spacing: -0.03em; }}
.ver {{ font-size: {vsize}px; padding: 6px 14px; border-radius: 999px; border: 1px solid rgba(255,255,255,0.14); background: rgba(255,255,255,0.04); color: #A1A1AA; }}
.url {{ font-size: {usize}px; color: #A1A1AA; }}
.mid {{ display: grid; grid-template-columns: 1.25fr 0.9fr; gap: 40px; align-items: center; }}
h1 {{ font-size: {hsize}px; font-weight: 700; letter-spacing: -0.045em; line-height: 1.02; }}
h1 span {{ color: #10B981; }}
p.sub {{ margin-top: 20px; font-size: {ssize}px; color: #A1A1AA; line-height: 1.45; max-width: 680px; }}
.term {{
  background: rgba(20,20,23,0.92); border: 1px solid rgba(255,255,255,0.1);
  border-radius: 14px; overflow: hidden; box-shadow: 0 28px 64px rgba(0,0,0,0.65);
}}
.t-bar {{ height: 34px; background: #18181C; border-bottom: 1px solid rgba(255,255,255,0.07); padding: 0 14px; display: flex; align-items: center; justify-content: space-between; font-size: 12px; color: #71717A; }}
.dots {{ display: flex; gap: 6px; }}
.dots span {{ width: 9px; height: 9px; border-radius: 50%; background: #32323A; }}
.t-body {{ padding: 18px 20px; font-size: {tsize}px; line-height: 1.75; color: #D4D4D8; }}
.pills {{ display: flex; gap: 14px; }}
.pill {{
  display: inline-flex; align-items: center; gap: 14px; height: {pht}px; padding: 0 12px 0 20px;
  border-radius: 999px; border: 1px solid rgba(255,255,255,0.13); background: rgba(20,20,23,0.85);
  white-space: nowrap;
}}
.pill-k {{ font-size: 11px; letter-spacing: 0.1em; text-transform: uppercase; color: #71717A; }}
.pill-v {{ font-size: {pvsize}px; color: #F4F4F5; }}
.pill-go {{ width: 36px; height: 36px; border-radius: 50%; border: 1px solid rgba(16,185,129,0.5); color: #10B981; display: grid; place-items: center; font-size: 16px; }}
</style></head>
<body>
  <div class="top">
    <div class="brand">
      <img src="{mark}" width="{msize}" height="{msize}">
      <span class="brand-name">Terminal Zero</span>
      <span class="ver mono">v0.2.0</span>
    </div>
    <span class="url mono">github.com/STiFLeR7/t0</span>
  </div>
  <div class="mid">
    <div>
      <h1>Your terminal.<br><span>Zero harness.</span></h1>
      <p class="sub">Single Rust binary adding agent state, 7-profile quotas, SQLite DAG orchestration, bots, and Tailscale-direct mobile approvals to WezTerm, Kitty, Windows Terminal, and tmux.</p>
    </div>
    <div class="term">
      <div class="t-bar mono"><div class="dots"><span></span><span></span><span></span></div><span>t0 ui · acme-api</span><span style="color:#10B981">● 100.64.0.10</span></div>
      <div class="t-body mono">
        <div><span style="color:#10B981">●</span> #14 coord    claude-work  WORK</div>
        <div><span style="color:#EAB308">◐</span> #18 build    codex-plus   APPR</div>
        <div><span style="color:#0EA5E9">◐</span> #19 tests    codex-pers   ASK</div>
        <div style="margin-top:10px;padding-top:10px;border-top:1px solid rgba(255,255,255,0.08);color:#A1A1AA">0 Electron · 0 PTY proxy · 0 cloud</div>
      </div>
    </div>
  </div>
  {pills}
</body></html>"""


def main():
    ASSETS.mkdir(parents=True, exist_ok=True)
    mark_uri = (ASSETS / "mark.svg").as_uri()
    mark_mono_uri = (ASSETS / "mark-mono.svg").as_uri()
    board_png = HERE / "_t0-brand-board.png"

    with sync_playwright() as p:
        chromium_bin = Path(r"C:\Users\stifl\AppData\Local\ms-playwright\chromium_headless_shell-1248\chrome-headless-shell-win64\chrome-headless-shell.exe")
        launch_kwargs = {"executable_path": str(chromium_bin)} if chromium_bin.exists() else {}
        browser = p.chromium.launch(**launch_kwargs)

        # 1. Full 10-section Brand Board
        page = browser.new_page(viewport={"width": 1440, "height": 900}, device_scale_factor=1.5)
        page.goto((HERE / "index.html").as_uri())
        page.evaluate("document.fonts.ready")
        page.screenshot(path=str(board_png), full_page=True)
        page.close()

        # 2. Icons & transparent mark
        for name, size, bg, mark, ratio in [
            ("icon-light-1024", 1024, "#F4F4F5", mark_mono_uri, 0.72),
            ("icon-night-1024", 1024, "#0C0C0E", mark_uri, 0.92),
            ("favicon-32", 32, "transparent", mark_uri, 1.0),
            ("mark-512", 512, "transparent", mark_uri, 1.0),
        ]:
            tmp = HERE / f"_{name}.html"
            tmp.write_text(
                ICON.format(
                    s=size,
                    r=0 if bg == "transparent" else int(size * 0.24),
                    bg=bg,
                    mark=mark,
                    m=int(size * ratio),
                ),
                encoding="utf-8",
            )
            page = browser.new_page(viewport={"width": size, "height": size}, device_scale_factor=1)
            page.goto(tmp.as_uri())
            page.screenshot(path=str(ASSETS / f"{name}.png"), omit_background=True)
            page.close()
            tmp.unlink()

        # 3. README Hero (1600x800) & Social Card (1200x630)
        for name, w, h, with_pills in [
            ("readme-hero", 1600, 800, True),
            ("social-card-1200x630", 1200, 630, False),
        ]:
            pills_html = ""
            if with_pills:
                items = [
                    ("Init", "t0 init"),
                    ("Sidebar", "t0 ui"),
                    ("Mobile", "t0 daemon && t0 pair"),
                    ("License", "MIT · Rust 2024"),
                ]
                pills_html = '<div class="pills">' + "".join(
                    f'<div class="pill"><span class="pill-k mono">{k}</span>'
                    f'<span class="pill-v mono">{v}</span><span class="pill-go">↗</span></div>'
                    for k, v in items
                ) + "</div>"
            else:
                pills_html = '<div class="mono" style="font-size:15px;color:#71717A">WezTerm · Kitty · Windows Terminal · tmux &nbsp;|&nbsp; Rust single binary · MIT</div>'

            big = w >= 1500
            tmp = HERE / f"_{name}.html"
            tmp.write_text(
                HERO.format(
                    w=w,
                    h=h,
                    pad=76 if big else 54,
                    mark=mark_uri,
                    msize=54 if big else 44,
                    bsize=28 if big else 22,
                    vsize=15 if big else 13,
                    usize=18 if big else 14,
                    hsize=84 if big else 62,
                    ssize=24 if big else 19,
                    tsize=17 if big else 13.5,
                    pht=58 if big else 48,
                    pvsize=16 if big else 14,
                    pills=pills_html,
                ),
                encoding="utf-8",
            )
            page = browser.new_page(viewport={"width": w, "height": h}, device_scale_factor=1)
            page.goto(tmp.as_uri())
            page.evaluate("document.fonts.ready")
            page.screenshot(path=str(ASSETS / f"{name}.png"))
            page.close()
            tmp.unlink()

        browser.close()

    # Convert full board PNG -> compact high-quality JPG via ffmpeg
    board_jpg = ASSETS / "t0-brand-board.jpg"
    subprocess.run(
        ["ffmpeg", "-y", "-i", str(board_png), "-q:v", "2", str(board_jpg)],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    print("Exported brand assets to", ASSETS)


if __name__ == "__main__":
    main()

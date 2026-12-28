"""Capture brag-output/work/index.html via local HTTP server with verified fonts.

usage:
  python brag-output/work/capture.py stills 0 16 39 92 168 252 350 396 397 458 534 625 655 656 696 719
  python brag-output/work/capture.py frames
"""
import functools
import http.server
import socketserver
import sys
import threading
from pathlib import Path
from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
BRAND = HERE.parent.parent / "assets" / "brand"
FPS, TOTAL_FRAMES = 30, 720
CHROMIUM = Path(
    r"C:\Users\stifl\AppData\Local\ms-playwright\chromium_headless_shell-1248\chrome-headless-shell-win64\chrome-headless-shell.exe"
)


class LocalHandler(http.server.SimpleHTTPRequestHandler):
    def translate_path(self, path):
        clean = path.split("?", 1)[0]
        if clean in ("/mark.svg", "/mark-white.svg", "/mark-mono.svg"):
            return str(BRAND / clean.lstrip("/"))
        return str(HERE / clean.lstrip("/"))

    def log_message(self, format, *args):
        pass


def main(argv):
    mode = argv[0]
    socketserver.TCPServer.allow_reuse_address = True
    httpd = socketserver.TCPServer(("127.0.0.1", 0), LocalHandler)
    port = httpd.server_address[1]
    threading.Thread(target=httpd.serve_forever, daemon=True).start()

    try:
        kwargs = {"executable_path": str(CHROMIUM)} if CHROMIUM.exists() else {}
        with sync_playwright() as p:
            browser = p.chromium.launch(**kwargs)
            page = browser.new_page(viewport={"width": 1920, "height": 1080}, device_scale_factor=1)
            page.goto(f"http://127.0.0.1:{port}/index.html", wait_until="networkidle")
            loaded = page.evaluate("window.verifyFonts()")
            print("Verified fonts:", loaded, flush=True)

            if mode == "stills":
                out = HERE / "stills"
                out.mkdir(exist_ok=True)
                for fr in map(int, argv[1:]):
                    page.evaluate(f"window.render({fr / FPS:.8f})")
                    page.screenshot(path=str(out / f"f{fr:04d}.png"))
                print(f"Captured {len(argv) - 1} stills to {out}")
            else:
                out = HERE / "frames"
                out.mkdir(exist_ok=True)
                for fr in range(TOTAL_FRAMES):
                    page.evaluate(f"window.render({fr / FPS:.8f})")
                    page.screenshot(path=str(out / f"f{fr:04d}.png"))
                    if fr % 120 == 0:
                        print(f"frame {fr}/{TOTAL_FRAMES}", flush=True)
                print(f"Rendered {TOTAL_FRAMES} frames to {out}")
            browser.close()
    finally:
        httpd.shutdown()


if __name__ == "__main__":
    main(sys.argv[1:])

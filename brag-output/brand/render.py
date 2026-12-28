"""Export t0 brand kit PNG/JPG assets from brag-output/brand/index.html with verified fonts."""
import functools
import http.server
import socketserver
import threading
from pathlib import Path
from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
OUT = ROOT / "assets" / "brand"
SITE_ASSETS = ROOT / "site" / "assets"
FONTS = ROOT / "brag-output" / "work" / "fonts"
CHROMIUM = Path(
    r"C:\Users\stifl\AppData\Local\ms-playwright\chromium_headless_shell-1248\chrome-headless-shell-win64\chrome-headless-shell.exe"
)


class AssetHandler(http.server.SimpleHTTPRequestHandler):
    def translate_path(self, path):
        clean = path.split("?", 1)[0]
        if clean.startswith("/fonts/"):
            return str(FONTS / clean[len("/fonts/"):])
        if clean in ("/mark.svg", "/mark-white.svg", "/mark-mono.svg"):
            return str(OUT / clean.lstrip("/"))
        return str(HERE / clean.lstrip("/"))

    def log_message(self, format, *args):
        pass


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    SITE_ASSETS.mkdir(parents=True, exist_ok=True)

    socketserver.TCPServer.allow_reuse_address = True
    httpd = socketserver.TCPServer(("127.0.0.1", 0), AssetHandler)
    port = httpd.server_address[1]
    t = threading.Thread(target=httpd.serve_forever, daemon=True)
    t.start()

    try:
        kwargs = {"executable_path": str(CHROMIUM)} if CHROMIUM.exists() else {}
        with sync_playwright() as p:
            browser = p.chromium.launch(**kwargs)
            page = browser.new_page(viewport={"width": 1600, "height": 1200}, device_scale_factor=1)
            page.goto(f"http://127.0.0.1:{port}/index.html", wait_until="networkidle")
            loaded = page.evaluate("window.verifyFonts()")
            print("Loaded fonts:", loaded)

            # Brand board (1440px wide)
            board = page.locator("#board")
            board_png = HERE / "_t0-brand-board.png"
            board.screenshot(path=str(board_png))

            # Social card (1200x630)
            social = page.locator("#social")
            social.screenshot(path=str(OUT / "social-card-1200x630.png"))
            (SITE_ASSETS / "social-card-1200x630.png").write_bytes(
                (OUT / "social-card-1200x630.png").read_bytes()
            )

            # Icon exports (512, 192, 32)
            for size, name in [(512, "icon-512.png"), (192, "icon-192.png"), (32, "favicon-32.png")]:
                p2 = browser.new_page(viewport={"width": size, "height": size}, device_scale_factor=1)
                p2.set_content(
                    f'<html style="margin:0;background:transparent"><body style="margin:0;overflow:hidden;background:transparent">'
                    f'<img src="http://127.0.0.1:{port}/mark.svg" width="{size}" height="{size}" style="display:block"></body></html>'
                )
                p2.screenshot(path=str(OUT / name), omit_background=True)
                p2.close()

            browser.close()
    finally:
        httpd.shutdown()

    # Convert board PNG -> high-quality JPG
    import subprocess
    subprocess.run(
        [
            "ffmpeg", "-y", "-i", str(HERE / "_t0-brand-board.png"),
            "-q:v", "2", str(OUT / "t0-brand-board.jpg"),
        ],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    print(f"Exported new brand assets to {OUT}")


if __name__ == "__main__":
    main()

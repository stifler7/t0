"""Render brag-output/work/index.html frame by frame: every frame is pure render(t).

usage: python brag-output/work/capture.py stills 0.8 2.4 5.2 9.6 13.8 17.8
       python brag-output/work/capture.py frames
"""
import sys
from pathlib import Path
from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
FPS, DURATION = 30, 20.0
CHROMIUM = Path(r"C:\Users\stifl\AppData\Local\ms-playwright\chromium_headless_shell-1248\chrome-headless-shell-win64\chrome-headless-shell.exe")


def main(argv):
    mode = argv[0]
    launch_kwargs = {"executable_path": str(CHROMIUM)} if CHROMIUM.exists() else {}
    with sync_playwright() as p:
        browser = p.chromium.launch(**launch_kwargs)
        page = browser.new_page(viewport={"width": 1920, "height": 1080}, device_scale_factor=1)
        page.goto((HERE / "index.html").as_uri())
        page.evaluate("document.fonts.ready")
        if mode == "stills":
            out = HERE / "stills"
            out.mkdir(exist_ok=True)
            for t in map(float, argv[1:]):
                page.evaluate(f"render({t})")
                page.screenshot(path=str(out / f"t{t:05.2f}.png"))
        else:
            out = HERE / "frames"
            out.mkdir(exist_ok=True)
            total = int(FPS * DURATION)
            for f in range(total):
                page.evaluate(f"render({f / FPS})")
                page.screenshot(path=str(out / f"f{f:04d}.png"))
                if f % 120 == 0:
                    print(f"frame {f}/{total}", flush=True)
        browser.close()


if __name__ == "__main__":
    main(sys.argv[1:])

"""Run the browser/WASM playback regression from the repository root."""
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread

from playwright.sync_api import sync_playwright

with ThreadingHTTPServer(("127.0.0.1", 0), SimpleHTTPRequestHandler) as server:
    Thread(target=server.serve_forever, daemon=True).start()
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        page = browser.new_page()
        page.goto(f"http://127.0.0.1:{server.server_port}/tests/playback.html")
        page.wait_for_function("/^(PASS|FAIL)/.test(document.querySelector('pre').textContent)")
        result = page.locator("pre").inner_text()
        print(result)
        if not result.startswith("PASS"):
            raise SystemExit(1)

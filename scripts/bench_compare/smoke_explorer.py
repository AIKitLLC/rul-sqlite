"""Smoke-test the actual Pages build in Chrome, including the WASM worker."""
import argparse
import csv
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import threading

from playwright.sync_api import sync_playwright


def check(browser, base, root):
    errors = []
    page = browser.new_page(viewport={"width": 390, "height": 844}, reduced_motion="reduce")
    page.on("pageerror", lambda exc: errors.append(str(exc)))
    page.goto(base + "#wasm-live")
    page.wait_for_selector("#run-all:enabled")
    page.wait_for_selector("#records tbody tr")
    assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
    assert page.locator("#native-table tbody tr").count() == 8
    assert page.locator("#resource-table tbody tr").count() == 9
    assert "vs best" in page.inner_text("#native-table")
    assert page.locator("#records tbody tr").count() >= 26

    page.click("#run-all")
    page.wait_for_function('document.querySelector("#progress").hidden', timeout=60000)
    status = page.inner_text("#live-status")
    assert "75 results matched" in status, status
    with page.expect_download() as result:
        page.click("#download-run")
    report = json.loads(result.value.path().read_text())
    source = json.loads((root / "benchmark.json").read_text())
    assert report["expected"] == source["expected"]
    assert report["revision"] == source["revision"]
    assert all(len(report["samplesNS"][f"Q{i}"]) == 15 for i in range(1, 6))
    print(status)
    page.set_viewport_size({"width": 1152, "height": 860})
    page.click('[data-qid="Q4"]')
    page.select_option("#rival", "SQLite")
    page.select_option("#stat", "p95")
    page.check("#all")
    assert page.locator(".lane").count() == 8
    page.click("#inspect")
    assert "SELECT amount" in page.inner_text("#query-sql")
    page.keyboard.press("Escape")
    with page.expect_download() as export:
        page.click("#export")
    with export.value.path().open() as f:
        assert len(list(csv.DictReader(f))) == 45
    page.fill("#search", "Q1")
    assert page.locator("#records tbody tr").count() == 1
    for index, key in [(1, "files"), (2, "runs"), (3, None)]:
        page.locator("#collections button").nth(index).click()
        archive = json.loads((root / "run-index.json").read_text())
        assert page.locator("#records tbody tr").count() == (len(archive[key]) if key else 2)
    for study in ["memory", "readers", "startup", "taxi"]:
        page.select_option("#study", study)
        page.wait_for_selector("#study-results tbody tr")
    assert not errors, errors
    page.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, default=Path("docs"), nargs="?")
    args = parser.parse_args()
    handler = partial(SimpleHTTPRequestHandler, directory=args.directory)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server, sync_playwright() as pw:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        browser = pw.chromium.launch(channel="chrome", headless=True)
        try:
            check(browser, f"http://127.0.0.1:{server.server_port}/", args.directory)
        finally:
            browser.close()
            server.shutdown()


if __name__ == "__main__":
    main()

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
    assert (
        page.evaluate(
            "document.getAnimations().filter(a => a.effect?.target?.matches?.('.bar, .ball')).length"
        )
        == 0
    )
    assert not errors, errors
    page.close()

    # Reduced motion keeps the static table. A normal load starts a bouncing
    # data ball whose one-way time is set by the selected statistic.
    motion = browser.new_page(viewport={"width": 1280, "height": 900}, reduced_motion="no-preference")
    motion.on("pageerror", lambda exc: errors.append(str(exc)))
    motion.goto(base + "?q=Q5&stat=median#benchmarks")
    motion.wait_for_selector("#lanes .lane")
    assert motion.locator("#plot-title").inner_text() == "Median query time"
    assert motion.locator("#stat").input_value() == "median"
    assert "Pause comparison" in motion.inner_text("#play")
    assert motion.locator("#lanes .ball").count() == 4

    def bounce_animations():
        return motion.evaluate("""() => document.getAnimations()
          .filter(a => a.effect?.target?.matches?.('.bar, .ball'))
          .map(a => ({kind: a.effect.target.classList.contains('ball') ? 'ball' : 'bar',
                      state: a.playState,
                      iterations: String(a.effect.getComputedTiming().iterations),
                      direction: a.effect.getTiming().direction,
                      duration: a.effect.getTiming().duration}))""")

    replay = bounce_animations()
    assert len(replay) == 8, replay
    assert all(
        a["state"] == "running"
        and a["iterations"] == "Infinity"
        and a["direction"] == "alternate"
        for a in replay
    ), replay
    median_durations = sorted({round(a["duration"], 3) for a in replay if a["kind"] == "bar"})
    assert len(median_durations) == 4 and median_durations[0] < median_durations[-1], median_durations
    ball_frames = motion.evaluate("""() => document.querySelector('#lanes .ball').getAnimations()[0]
      .effect.getKeyframes().map(k => k.left)""")
    assert ball_frames == ["0%", "100%"], ball_frames
    # An alternate iteration runs the bar (and its ball) back from the end.
    bounced = motion.evaluate("""() => [...document.querySelectorAll('#lanes .bar')].map(b => {
      const a = b.getAnimations()[0], now = a.currentTime;
      a.currentTime = a.effect.getTiming().duration * 1.5;
      const progress = a.effect.getComputedTiming().progress;
      a.currentTime = now;
      return progress;
    })""")
    assert all(0.49 <= p <= 0.51 for p in bounced), bounced
    motion.select_option("#stat", "mean")
    motion.wait_for_selector("#plot-title:has-text('Mean query time')")
    replay = bounce_animations()
    assert len(replay) == 8 and all(
        a["state"] == "running"
        and a["iterations"] == "Infinity"
        and a["direction"] == "alternate"
        for a in replay
    ), replay
    mean_durations = sorted({round(a["duration"], 3) for a in replay if a["kind"] == "bar"})
    assert mean_durations != median_durations, (median_durations, mean_durations)
    motion.click("#play")
    assert motion.locator("#play").get_attribute("aria-label") == "Play comparison animation"
    assert motion.evaluate("""() => [...document.getAnimations()]
      .filter(a => a.effect?.target?.matches?.('.bar, .ball')).every(a => a.playState === 'paused')""")
    motion.click("#play")
    assert motion.locator("#play").get_attribute("aria-label") == "Pause comparison animation"
    assert motion.evaluate("""() => [...document.getAnimations()]
      .filter(a => a.effect?.target?.matches?.('.bar, .ball')).every(a => a.playState === 'running')""")
    motion.close()
    assert not errors, errors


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
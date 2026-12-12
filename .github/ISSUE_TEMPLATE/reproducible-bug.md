---
name: Reproducible product bug
about: Report a wrong result, rejected input, crash or unexpected cost
title: "[Bug] "
---

## What happened?

Include expected and observed rows, error or resource use. If reporting
latency, include raw samples and the comparison engine on the same machine.

## Smallest reproduction

Include a command, tiny synthetic dataset or generator seed, expected
result and actual output. Remove private code, credentials and local paths.

## Environment

Include the commit (git rev-parse HEAD), OS, architecture, rustc -Vv,
channel (native, browser WASM or MCP) and dataset size. For browser
measurements include the browser version and timer resolution.

## Acceptance test

What would a passing regression test demonstrate? See docs/quality.md
for focused checks. A fix or PR is optional.

---
name: Claim verification
about: Independently re-check a published claim against its evidence
title: ""
labels: claim-check, llm-friendly
assignees: ""
---

## Context

<!-- Quote the claim EXACTLY as published, with its surface (README /
Pages / docs file + section) and the evidence it cites. -->

## Task

<!-- Re-run or re-derive the measurement behind the claim, ideally on a
different machine class than the original. State your machine precisely:
CPU, vCPUs (and whether shared/throttled), RAM, OS, build flags
(RUSTFLAGS="-C target-cpu=native" is required). -->

## Files

<!-- None expected, unless the claim or its evidence link needs a fix —
then name the doc and the exact wording change. -->

## Acceptance tests

<!-- The original correctness gate must pass first (exact equality vs
the reference). Report your numbers next to the published ones, with
the delta — whether they confirm, narrow, or contradict the claim. -->

## Benchmark requirement

<!-- Same protocol as the original measurement (medians, warmup,
repeat runs). A single run inside this project's ±20–50% shared-VM
variance band neither confirms nor refutes — say so if that is the
outcome. -->

## Claim scope

<!-- The verdict, one of: CONFIRMED as scoped / CONFIRMED but scope
must narrow to … / NOT REPRODUCIBLE: … . Post the verdict as a comment
on this issue; a maintainer will update the surface if it changes. -->

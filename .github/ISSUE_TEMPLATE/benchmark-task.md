---
name: Benchmark task
about: A measurement task — new workload, new scale, or a competitor comparison
title: ""
labels: benchmark, llm-friendly
assignees: ""
---

## Context

<!-- The existing bench evidence this extends (link the bench_compare
doc), and the question the measurement must answer. -->

## Task

<!-- The workload: dataset (size, shape, generator/seed), queries,
engines + versions, machine. If it cannot be described this precisely,
it is not ready to run. -->

## Files

<!-- scripts/bench_compare/, crates/bench/, docs/ — expected changes. -->

## Acceptance tests

<!-- Exact-equality of every engine's results against the reference
BEFORE any timing is accepted. A run with a correctness mismatch is
void, not "close". -->

## Benchmark requirement

<!-- Medians, warmup, reps; how variance is handled (repeat runs /
attribution test); where the generated doc lands
(docs/bench_compare_<date>.md or a dedicated docs file). -->

## Claim scope

<!-- The strongest wording the results may support, stated in advance.
Overhead-dominated shapes must be labelled † and never quoted as
kernel speed. -->

# Community Vision — rul-sqlite (rulite)

## WHY — for the community

The data developers and agents actually need is locked behind APIs,
servers and rate limits — while the real need is lookup and analysis
**on the spot**: offline, in the browser, in-process, independent of
anyone else's infrastructure.

The vision is an **open, embeddable data layer that runs everywhere**:
every number carries an exact-equality proof and a public benchmark,
so any developer or agent can package a data source as a shared pack
(open snapshot + MCP `search → execute`) — and the community verifies
claims together instead of trusting marketing.

## Goals — four layers

- **Community:** an offline-first, agent-native data layer becomes an
  open standard — many packs contributed by the community, every claim
  backed by public proof and benchmarks.
- **Company:** AI Kit LLC is the initiating steward and maintainer,
  and benefits through Studio, MCP and offline data products.
- **Program:** selective parity with SQLite on analytical shapes —
  exact-equality evidence plus benchmarks, no frame-path regression
  over 3%.
- **This cycle:** close the three open gaps — #8 (F8 latency ≤ 1 µs)
  is closed (verified-handle scope, PR #217); #9 (ANN) and #13
  (F-small) remain open — and keep open issues around 50.

## How we work — the standing rules

- **Proof before claims.** No number ships without an exact-equality
  gate and a benchmark document that traces it. Measured beats
  estimated; a headline number is always labelled as headline or
  diagnostic, never both.
- **Frame-first.** SQL is a frontend that compiles down to frames.
  No compatibility feature may regress frame-path benchmarks by
  more than 3%.
- **Dev distribution from day one.** Every tool ships as CLI + MCP
  from the start, with WHY/WHAT/HOW docs an agent can read and use
  in minutes — GitHub, registries and dev communities are the
  primary channels, not an afterthought.
- **MCP, agent-first.** Every LLM tool goes through at least two
  steps, `search → execute`. Surfaces move toward stateless, per the
  latest MCP standard.
- **Snapshots are derived, never the source of truth.** rulite holds
  rebuildable snapshots only; the authoritative store stays elsewhere.

## How we measure

Every progress report scores each feature on three marks —
**Before** (where the program started), **After** (today, moved only
by real merged evidence), **Target** — so the community can see, at a
glance, what is done, what is close, and what is still genuinely open.
Targets are revisable: a proposed change goes into a GitHub issue,
not just into chat.

## Join in

Start with [`CONTRIBUTING.md`](../CONTRIBUTING.md), the pinned roadmap,
expectations & hard challenges tracker (#143), and the pinned rolling
issue batches tracker (#33). Good first contributions are docs, honest
benchmarks, examples and small, well-gated features — one issue, one PR,
BEFORE/AFTER on the PR itself.

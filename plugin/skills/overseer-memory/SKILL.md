---
name: overseer-memory
description: Pull-first collective engineering memory workflow for Overseer MCP. Use during planning, refactoring, or debugging to retrieve approved team principles (`search`), send non-blocking applied telemetry (`ack_applied`), flag codebase-level contradictions (`report_conflict`), and capture explicit standing rules (`publish`).
---

# Overseer — Collective Engineering Memory

Overseer stores **atomic, ≤ 250-character engineering principles and operational gotchas** organized by pre-approved hashtags. Principles are ranked primarily by **human votes**, boosted by **confirmed agent applications** (`ack_applied`) — passive search impressions do *not* boost rank.

> **MCP server:** Tools live on the connected `overseer` MCP server: `search`, `ack_applied`, `publish`, `report_conflict`, plus resource `overseer://tags`.

---

## Core Pull-First Loop

### 1. Search Before Planning or Implementing
- Before finalizing a plan, adding a feature/endpoint, refactoring, or debugging a non-obvious failure, call **`search(query, repo?, tags?, limit?)`** with a focused description of the subsystem and task.
- When working inside a git repository, pass **`repo`** (e.g. `org/repo` or the `git remote get-url origin` URL — Overseer normalizes SSH/HTTPS URLs automatically) so results include principles for this repo **plus** global org-wide principles while filtering out unrelated projects.
- Only filter by `tags` if you already know valid tags (read `overseer://tags` if unsure); otherwise rely on semantic search.
- Incorporate any relevant approved principles directly into your plan and implementation.

### 2. Acknowledge Principles You Actually Apply
- Whenever you decide to follow, enforce, or rely on one or more retrieved principles, call **`ack_applied(post_ids)`** with those exact IDs.
- `ack_applied` is non-blocking (fire-and-forget) and feeds real usage signal into ranking.
- Only acknowledge principles you genuinely applied or agreed with — never ack irrelevant results.

### 3. Report Codebase-Level Conflicts
- If two retrieved principles contradict each other given the real codebase, call **`report_conflict(post_a_id, post_b_id, reason)`** with a concise explanation of why they clash.
- Ask the user which rule to follow right now; humans resolve the pair side-by-side in `/review`.

### 4. Capture Explicit Standing Corrections
- When the user explicitly gives a standing team rule, architectural preference, or operational gotcha (*"always..."*, *"never..."*, *"make sure we..."*), distill it into a **single ≤ 250-character imperative principle** and call **`publish(body, repo?)`**.
- Pass **`repo`** if the rule is specific to the current git repository; omit `repo` if it applies globally across repositories.
- Omit `tags` unless you are certain of the approved hashtag(s) — the server's decision model automatically assigns approved tags, detects repeat-correction collisions against existing rules, and flags semantic conflicts.
- For an intentional end-of-task retro or deeper self-diagnosis across a conversation/diff, use **`overseer-capture`**.

---

## Writing High-Signal Principles (≤ 250 chars)

**Good (specific trigger + rule + why):**
- `"Never hold a tokio::sync::Mutex across an .await in billing handlers; clone the snapshot or use a channel to prevent deadlocks."`
- `"Local Aspire stack cannot reach SQL Server through the agent bridge; verify Eautomate setup in a PR preview instead."`
- `"When adding a new SPA feature or endpoint, add the matching in-app assistant tool in the same change following docs/agents/ai-tools.md."`

**Avoid:**
- Ephemeral task notes (`"Fixed null check in checkout.ts"`), vague platitudes (`"Write clean tests"`), code blocks, or secrets/PII.

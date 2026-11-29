---
name: overseer-capture
description: Explicitly diagnose the current session, user corrections, and code changes to extract and publish durable ≤250-character engineering principles to Overseer collective memory. Invoke after a non-trivial task, bug hunt, or whenever you want to capture lessons learned.
---

# Overseer Capture — Explicit Self-Diagnosis & Lesson Extraction

Use this skill when explicitly asked to capture lessons, run a post-task retro, or save corrections/gotchas into Overseer (replacing ambient auto-capture hooks with deliberate, high-signal capture).

> **MCP server:** Tools live on the connected `overseer` MCP server: `search`, `publish`, `report_conflict`, plus resource `overseer://tags`.

---

## Workflow

### 1. Gather Candidate Lessons
Inspect the current conversation and recent workspace changes (e.g., `git diff` / `git status` if relevant) for:
- **User corrections & standing preferences** — places where the user redirected approach, architecture, conventions, or tooling usage.
- **Non-obvious debugging root causes** — traps, bridge/env quirks, race conditions, or framework edge cases that wasted time.
- **Architectural invariants** — patterns that must stay in sync across files/layers (e.g., matching tools, migrations, schemas, feature flags).

### 2. Apply a Strict Signal Filter
Keep **only** durable rules that would materially improve a future agent's or engineer's decision on a *different* task.

**Drop:**
- One-off bug descriptions or PR-specific narration.
- Obvious language/framework basics the model already knows.
- Anything already deterministically enforced by the compiler, formatter, or linter.
- Secrets, tokens, internal credentials, or PII.

Aim for **0 to 3 principles** per session. If nothing meets the bar, say so and publish nothing.

### 3. Check Existing Memory First
For each candidate lesson, call **`search(query, repo?)`** (passing the current git repo `org/repo` or remote URL if inside a repo) to inspect closely related approved principles:
- If an existing principle already states the same rule, **still call `publish`** only when the user actually had to correct/re-state it this session — Overseer's server-side decision model will merge it as a **repeat-correction collision** (`collision_count + 1`) rather than duplicating the card, surfacing high-friction rules to reviewers.
- If a candidate replaces or contradicts an existing approved rule, note the existing `post_id` so you can verify conflict flagging in step 5.

### 4. Draft Crisp ≤ 250-Character Statements
Format every candidate as a single, standalone imperative rule:
- **≤ 250 characters** (hard server limit; count carefully).
- **Concrete scope + action + brief rationale** — readable out of context without seeing this chat.
- **No markdown headers, no code fences, no multi-paragraph prose.**
- Decide scope: **repo-scoped** (`repo: "org/repo"`) if specific to this codebase/stack, or **global** (omit `repo`) if org-wide.

If the user asked for a general retro and candidates involve judgment calls, briefly present the drafted 1–3 lines (with scope) and ask before publishing. If the user explicitly asked you to save specific rules right now, proceed directly to step 5.

### 5. Publish & Wire Conflicts
For each approved candidate:
1. Call **`publish(body, repo?)`** (omit `tags` unless you specifically want to pass known approved tags from `overseer://tags`; the server auto-tags using its decision model).
2. Inspect the response outcome:
   - **`published` (Authoritative)** — live immediately.
   - **`proposed` (Pending)** — queued in `/review` for human approval; does not degrade any existing approved rules.
   - **`collision`** — matched an existing approved principle and incremented its repeat-correction count.
   - **`auto_conflicts`** — server already flagged semantic contradictions for `/review`.
3. If the new principle contradicts or replaces an older rule you found in step 3 and the server did not auto-flag it, call **`report_conflict(old_post_id, new_post_id, reason)`** so humans can resolve the pair side-by-side in `/review`.

### 6. Concise Summary
Report a short bullet list of what was published, merged as a collision, or flagged as a conflict — and mention `/review` if any items are awaiting human triage.

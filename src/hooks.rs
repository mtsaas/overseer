use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::domain::RankedPost;
use crate::service::{OverseerService, SearchInput};

const SESSION_TTL: Duration = Duration::from_secs(4 * 60 * 60);
const MAX_TRACKED_SESSIONS: usize = 1024;
const MAX_PREFETCH_RESULTS: usize = 3;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HookEventInput {
    /// Lifecycle event name (opt-in `UserPromptSubmit`).
    pub event: String,
    /// Optional client session identifier.
    #[serde(default)]
    pub session_id: Option<String>,
    /// User prompt text (`UserPromptSubmit`).
    #[serde(default)]
    pub prompt: Option<String>,
    /// Optional git repository identifier or remote URL to scope prefetch results.
    #[serde(default)]
    pub repo: Option<String>,
}

#[derive(Debug, Default)]
struct SessionState {
    last_seen: Option<Instant>,
}

/// Bounded in-memory per-session tracker.
#[derive(Debug, Default)]
pub struct HookSessionTracker {
    sessions: RwLock<HashMap<String, SessionState>>,
}

impl HookSessionTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn touch(&self, key: &str) {
        let mut guard = self.sessions.write().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if guard.len() >= MAX_TRACKED_SESSIONS {
            guard.retain(|_, s| {
                s.last_seen
                    .is_some_and(|t| now.saturating_duration_since(t) < SESSION_TTL)
            });
            if guard.len() >= MAX_TRACKED_SESSIONS {
                guard.clear();
            }
        }
        guard.entry(key.to_string()).or_default().last_seen = Some(now);
    }
}

/// Evaluates an opt-in `UserPromptSubmit` lifecycle hook and returns
/// structured hook stdout JSON (`{"hookSpecificOutput": ...}` or `{}` for no-op).
/// Ambient `PreToolUse` / `PostToolUse` / `Stop` self-diagnosis nudges are intentionally
/// omitted — feedback capture is handled via explicit skills.
pub async fn evaluate_hook(
    service: &OverseerService,
    tracker: &HookSessionTracker,
    principal: &Principal,
    input: HookEventInput,
) -> Value {
    let event = clean_opt(Some(input.event.as_str())).unwrap_or_default();
    if event != "UserPromptSubmit" {
        return json!({});
    }

    let session_key = format!(
        "{}:{}",
        principal.id,
        clean_opt(input.session_id.as_deref()).unwrap_or_else(|| "default".to_string())
    );
    tracker.touch(&session_key);

    let Some(prompt) = clean_opt(input.prompt.as_deref()) else {
        return json!({});
    };
    let trimmed = prompt.trim();
    if trimmed.len() < 8 {
        return json!({});
    }

    let repo = clean_opt(input.repo.as_deref());
    let lower = trimmed.to_ascii_lowercase();

    // 1. Capture / standing-rule signal -> direct agent to call `publish` (server auto-tags,
    //    detects collisions, and flags conflicts).
    if is_capture_intent(&lower) {
        let mut msg = "Overseer capture signal detected: the user is stating a standing team rule, convention, or correction. Do NOT merely acknowledge it in chat — call `publish` with a crisp <=250-char principle (pass `repo` if project-specific, omit for global; tags are optional).".to_string();

        let hits = prefetch_relevant_posts(service, trimmed, repo.clone(), false).await;
        if !hits.is_empty() {
            msg.push_str("\n\nPotentially related existing Overseer principles:\n");
            msg.push_str(&format_prefetched_posts(&hits));
        }
        return hook_context_json("UserPromptSubmit", msg);
    }

    // 2. Engineering task -> high-confidence semantic prefetch only (zero noise if nothing matches).
    if is_engineering_intent(&lower) || trimmed.len() >= 40 {
        let hits = prefetch_relevant_posts(service, trimmed, repo, true).await;
        if !hits.is_empty() {
            let msg = format!(
                "Overseer team guidance (ranked by human votes > agent applications; call `ack_applied(post_ids)` if you apply any of these):\n{}",
                format_prefetched_posts(&hits)
            );
            return hook_context_json("UserPromptSubmit", msg);
        }
    }

    json!({})
}

async fn prefetch_relevant_posts(
    service: &OverseerService,
    query: &str,
    repo: Option<String>,
    strict: bool,
) -> Vec<RankedPost> {
    let min_sim = if strict { 0.35 } else { 0.25 };
    let results = match service
        .search(
            SearchInput {
                query: query.to_string(),
                repo,
                tags: vec![],
                limit: MAX_PREFETCH_RESULTS,
                include_proposed: false,
                include_superseded: false,
                min_similarity: Some(min_sim),
            },
            false,
        )
        .await
    {
        Ok(r) => r,
        Err(_) => return vec![],
    };

    results
        .into_iter()
        .filter(|r| r.score.similarity >= min_sim && r.post.vote_score >= -1)
        .take(MAX_PREFETCH_RESULTS)
        .collect()
}

fn format_prefetched_posts(hits: &[RankedPost]) -> String {
    let mut out = String::new();
    for hit in hits {
        let tags = hit
            .post
            .tags
            .iter()
            .map(|t| format!("#{t}"))
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str(&format!(
            "- [id: {} | votes: {:+} | applied: {} | sim: {:.2}] {} ({})\n",
            hit.post.id,
            hit.post.vote_score,
            hit.post.applied_count,
            hit.score.similarity,
            hit.post.body,
            tags
        ));
    }
    out
}

fn hook_context_json(event: &str, additional_context: String) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": event,
            "additionalContext": additional_context
        }
    })
}

fn clean_opt(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || (s.starts_with("${") && s.ends_with('}')) {
        return None;
    }
    Some(s.to_string())
}

fn is_capture_intent(lower: &str) -> bool {
    const PHRASES: &[&str] = &[
        "remember that",
        "remember this",
        "for future reference",
        "from now on",
        "going forward",
        "make sure to always",
        "make sure you always",
        "make sure we always",
        "make sure to never",
        "make sure you never",
        "be sure to always",
        "always follow",
        "always use ",
        "never use ",
        "we always ",
        "we never ",
        "should always ",
        "should never ",
        "don't ever ",
        "do not ever ",
        "our convention",
        "our pattern",
        "team rule",
        "standing rule",
        "we switched from",
        "we stopped using",
        "save this to overseer",
        "save that to overseer",
        "add this to overseer",
        "capture this in overseer",
    ];
    PHRASES.iter().any(|p| lower.contains(p))
}

fn is_engineering_intent(lower: &str) -> bool {
    const WORDS: &[&str] = &[
        "implement",
        "build",
        "add ",
        "create ",
        "refactor",
        "fix ",
        "debug",
        "migrate",
        "migration",
        "schema",
        "endpoint",
        "api ",
        "auth",
        "database",
        "query",
        "test",
        "deploy",
        "docker",
        "kubernetes",
        "k8s",
        "error",
        "bug",
        "crash",
        "deadlock",
        "performance",
        "security",
        "architecture",
        "design ",
        "plan ",
    ];
    WORDS.iter().any(|w| lower.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_standing_rule_capture_intent() {
        assert!(is_capture_intent(
            "make sure to always follow the existing in-app assistant tool pattern when building new tools"
        ));
        assert!(is_capture_intent(
            "remember that all migrations must be expand-and-contract"
        ));
        assert!(!is_capture_intent("what is the weather today?"));
    }
}

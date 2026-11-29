use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::domain::{ApprovedTag, MAX_TAGS_PER_POST, Post, PostStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DecisionProviderKind {
    #[default]
    Openai,
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionConfig {
    #[serde(default)]
    pub provider: DecisionProviderKind,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

impl Default for DecisionConfig {
    fn default() -> Self {
        Self {
            provider: DecisionProviderKind::Openai,
            model: Some("gpt-6-luna".to_string()),
            api_key: None,
            base_url: None,
            timeout_ms: default_timeout_ms(),
        }
    }
}

fn default_timeout_ms() -> u64 {
    5_000
}

#[derive(Debug, Clone)]
pub struct DuplicateMatch {
    pub existing_post_id: String,
    pub confidence: f64,
}

#[derive(Debug, Clone)]
pub struct ConflictMatch {
    pub existing_post_id: String,
    pub confidence: f64,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct SubmissionAnalysis {
    pub suggested_tags: Vec<String>,
    pub duplicate_of: Option<DuplicateMatch>,
    pub conflicts: Vec<ConflictMatch>,
}

#[async_trait]
pub trait DecisionProvider: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn model_name(&self) -> &str;

    /// Evaluates an incoming candidate principle against approved tags (when `need_tags` is true)
    /// and top-K existing vector neighbors to detect duplicates/repeat-corrections and conflicts.
    async fn analyze_submission(
        &self,
        candidate_body: &str,
        approved_tags: &[ApprovedTag],
        need_tags: bool,
        neighbors: &[(Post, f64)],
    ) -> Result<SubmissionAnalysis>;
}

pub fn build_decision_provider(cfg: &DecisionConfig) -> Result<Arc<dyn DecisionProvider>> {
    match cfg.provider {
        DecisionProviderKind::Openai => {
            let api_key = cfg
                .api_key
                .clone()
                .or_else(|| std::env::var("OPENAI_API_KEY").ok())
                .filter(|s| !s.trim().is_empty())
                .context(
                    "OpenAI decision provider requires OPENAI_API_KEY (or use --decision-provider local)",
                )?;
            let model = cfg
                .model
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "gpt-6-luna".to_string());
            let base_url = cfg
                .base_url
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
            Ok(Arc::new(OpenAiDecisionProvider::new(
                api_key,
                model,
                base_url,
                Duration::from_millis(cfg.timeout_ms.max(500)),
            )))
        }
        DecisionProviderKind::Local => Ok(Arc::new(LocalDecisionProvider::new())),
    }
}

// ---- OpenAI Decisions API (`POST /v1/decisions`, `gpt-6-luna`) ----

pub struct OpenAiDecisionProvider {
    client: reqwest::Client,
    api_key: String,
    model: String,
    base_url: String,
    fallback: LocalDecisionProvider,
}

impl OpenAiDecisionProvider {
    pub fn new(api_key: String, model: String, base_url: String, timeout: Duration) -> Self {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            api_key: api_key.trim().to_string(),
            model,
            base_url: base_url.trim_end_matches('/').to_string(),
            fallback: LocalDecisionProvider::new(),
        }
    }

    async fn call_decisions_api(
        &self,
        candidate_body: &str,
        approved_tags: &[ApprovedTag],
        need_tags: bool,
        neighbors: &[(Post, f64)],
    ) -> Result<SubmissionAnalysis> {
        let mut questions: Vec<serde_json::Value> = Vec::new();

        if need_tags {
            for tag in approved_tags {
                let desc = if tag.description.trim().is_empty() {
                    tag.name.clone()
                } else {
                    format!("{} ({})", tag.name, tag.description)
                };
                questions.push(json!({
                    "type": "predicate",
                    "name": format!("tag:{}", tag.name),
                    "instructions": format!(
                        "Does the candidate engineering principle belong under the hashtag #{desc}?"
                    )
                }));
            }
        }

        let neighbor_slice: Vec<&(Post, f64)> = neighbors.iter().take(5).collect();
        for (neighbor, _sim) in &neighbor_slice {
            questions.push(json!({
                "type": "choice",
                "name": format!("rel:{}", neighbor.id),
                "instructions": format!(
                    "How does the candidate principle relate to existing principle '{}'?",
                    neighbor.id
                ),
                "choices": [
                    {
                        "value": "duplicate",
                        "description": "Restates or closely duplicates the same rule, pattern, or gotcha."
                    },
                    {
                        "value": "conflict",
                        "description": "Directly contradicts, reverses, or makes the existing principle mutually exclusive."
                    },
                    {
                        "value": "unrelated",
                        "description": "Addresses a different concern or complements the existing principle without contradicting it."
                    }
                ]
            }));
        }

        if questions.is_empty() {
            return Ok(SubmissionAnalysis::default());
        }

        let neighbors_json: Vec<serde_json::Value> = neighbor_slice
            .iter()
            .map(|(p, sim)| {
                json!({
                    "id": p.id,
                    "status": p.status.as_str(),
                    "body": p.body,
                    "tags": p.tags,
                    "similarity": (*sim * 1000.0).round() / 1000.0
                })
            })
            .collect();

        let payload = json!({
            "model": self.model,
            "input": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "input_text",
                            "text": format!("Candidate engineering principle:\n{}", candidate_body)
                        },
                        {
                            "type": "input_json",
                            "data": {
                                "candidate": candidate_body,
                                "existing_principles": neighbors_json
                            }
                        }
                    ]
                }
            ],
            "questions": questions
        });

        let url = format!("{}/decisions", self.base_url);
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .context("OpenAI /v1/decisions request failed")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("OpenAI /v1/decisions returned {status}: {body}");
        }

        let parsed: DecisionsApiResponse = resp
            .json()
            .await
            .context("failed to parse OpenAI /v1/decisions response")?;

        Ok(interpret_decisions_response(
            parsed,
            approved_tags,
            need_tags,
            &neighbor_slice,
        ))
    }
}

#[derive(Debug, Deserialize)]
struct DecisionsApiResponse {
    #[serde(default)]
    answers: Vec<DecisionAnswer>,
}

#[derive(Debug, Deserialize)]
struct DecisionAnswer {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    probability: Option<f64>,
    #[serde(default)]
    choice: Option<serde_json::Value>,
    #[serde(default)]
    confidence: Option<f64>,
    #[serde(default)]
    probabilities: Vec<ChoiceProbability>,
}

#[derive(Debug, Deserialize)]
struct ChoiceProbability {
    value: serde_json::Value,
    probability: f64,
}

fn interpret_decisions_response(
    resp: DecisionsApiResponse,
    approved_tags: &[ApprovedTag],
    need_tags: bool,
    neighbors: &[&(Post, f64)],
) -> SubmissionAnalysis {
    let mut tag_scores: Vec<(String, f64)> = Vec::new();
    let mut best_dup: Option<DuplicateMatch> = None;
    let mut conflicts: Vec<ConflictMatch> = Vec::new();

    for ans in resp.answers {
        let Some(name) = ans.name else {
            continue;
        };
        if ans.kind == "refusal" {
            continue;
        }

        if let Some(tag_name) = name.strip_prefix("tag:") {
            if ans.kind == "predicate"
                && let Some(prob) = ans.probability
            {
                tag_scores.push((tag_name.to_string(), prob));
            }
            continue;
        }

        if let Some(post_id) = name.strip_prefix("rel:") {
            if ans.kind != "choice" {
                continue;
            }
            let choice_str = ans
                .choice
                .as_ref()
                .and_then(|v| v.as_str())
                .unwrap_or("unrelated");
            let choice_prob = ans
                .probabilities
                .iter()
                .find(|p| p.value.as_str() == Some(choice_str))
                .map(|p| p.probability)
                .or(ans.confidence)
                .unwrap_or(0.0);

            let neighbor_post = neighbors.iter().find(|(p, _)| p.id == post_id);
            match choice_str {
                "duplicate" if choice_prob >= 0.65 => {
                    // Only treat as repeat-correction collision against an approved principle.
                    if neighbor_post.is_some_and(|(p, _)| p.status == PostStatus::Authoritative) {
                        let replace = best_dup.as_ref().is_none_or(|d| choice_prob > d.confidence);
                        if replace {
                            best_dup = Some(DuplicateMatch {
                                existing_post_id: post_id.to_string(),
                                confidence: choice_prob,
                            });
                        }
                    }
                }
                "conflict" if choice_prob >= 0.65 => {
                    conflicts.push(ConflictMatch {
                        existing_post_id: post_id.to_string(),
                        confidence: choice_prob,
                        reason: format!(
                            "Auto-detected semantic conflict via OpenAI decision model (p={choice_prob:.2})."
                        ),
                    });
                }
                _ => {}
            }
        }
    }

    let mut suggested_tags = Vec::new();
    if need_tags && !approved_tags.is_empty() {
        tag_scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        for (tag, prob) in &tag_scores {
            if *prob >= 0.50 && suggested_tags.len() < MAX_TAGS_PER_POST {
                suggested_tags.push(tag.clone());
            }
        }
        if suggested_tags.is_empty()
            && let Some((top_tag, _)) = tag_scores.first()
        {
            suggested_tags.push(top_tag.clone());
        }
    }

    SubmissionAnalysis {
        suggested_tags,
        duplicate_of: best_dup,
        conflicts,
    }
}

#[async_trait]
impl DecisionProvider for OpenAiDecisionProvider {
    fn provider_name(&self) -> &'static str {
        "openai"
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    async fn analyze_submission(
        &self,
        candidate_body: &str,
        approved_tags: &[ApprovedTag],
        need_tags: bool,
        neighbors: &[(Post, f64)],
    ) -> Result<SubmissionAnalysis> {
        match self
            .call_decisions_api(candidate_body, approved_tags, need_tags, neighbors)
            .await
        {
            Ok(res) => Ok(res),
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "OpenAI Decisions API unavailable; falling back to local heuristic decision provider"
                );
                self.fallback
                    .analyze_submission(candidate_body, approved_tags, need_tags, neighbors)
                    .await
            }
        }
    }
}

// ---- Local Offline Heuristic Decision Provider ----

#[derive(Debug, Default)]
pub struct LocalDecisionProvider;

impl LocalDecisionProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl DecisionProvider for LocalDecisionProvider {
    fn provider_name(&self) -> &'static str {
        "local"
    }

    fn model_name(&self) -> &str {
        "local-heuristic-v1"
    }

    async fn analyze_submission(
        &self,
        candidate_body: &str,
        approved_tags: &[ApprovedTag],
        need_tags: bool,
        neighbors: &[(Post, f64)],
    ) -> Result<SubmissionAnalysis> {
        let candidate_tokens = content_tokens(candidate_body);
        let candidate_polarity = detect_polarity(candidate_body);

        // 1. Auto-tag from approved vocabulary using lexical + keyword hints.
        let mut suggested_tags = Vec::new();
        if need_tags && !approved_tags.is_empty() {
            let lower = candidate_body.to_ascii_lowercase();
            let mut scored: Vec<(String, usize)> = approved_tags
                .iter()
                .map(|tag| {
                    (
                        tag.name.clone(),
                        score_tag_match(&lower, &candidate_tokens, tag),
                    )
                })
                .filter(|(_, s)| *s > 0)
                .collect();
            scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            for (name, _) in scored.into_iter().take(MAX_TAGS_PER_POST.min(3)) {
                suggested_tags.push(name);
            }
            if suggested_tags.is_empty() {
                if let Some(conv) = approved_tags.iter().find(|t| t.name == "conventions") {
                    suggested_tags.push(conv.name.clone());
                } else {
                    suggested_tags.push(approved_tags[0].name.clone());
                }
            }
        }

        // 2. Duplicate / repeat-correction collision & contradiction heuristics.
        let mut best_dup: Option<DuplicateMatch> = None;
        let mut conflicts: Vec<ConflictMatch> = Vec::new();

        for (neighbor, sim) in neighbors.iter().take(5) {
            let neighbor_tokens = content_tokens(&neighbor.body);
            let jaccard = token_jaccard(&candidate_tokens, &neighbor_tokens);
            let shared = candidate_tokens.intersection(&neighbor_tokens).count();
            let neighbor_polarity = detect_polarity(&neighbor.body);

            let opposite_polarity = matches!(
                (candidate_polarity, neighbor_polarity),
                (Polarity::Positive, Polarity::Negative) | (Polarity::Negative, Polarity::Positive)
            );

            // Conflict check first: same core subject + opposite normative polarity.
            if opposite_polarity && shared >= 2 && (jaccard >= 0.25 || *sim >= 0.45) {
                let conf = ((jaccard + *sim) * 0.5).clamp(0.65, 0.95);
                conflicts.push(ConflictMatch {
                    existing_post_id: neighbor.id.clone(),
                    confidence: conf,
                    reason: format!(
                        "Auto-detected contradiction: opposite guidance polarity on overlapping topic (overlap={jaccard:.2}, sim={sim:.2})."
                    ),
                });
                continue;
            }

            // Duplicate / repeat-correction collision against an approved rule.
            if neighbor.status == PostStatus::Authoritative
                && !opposite_polarity
                && (jaccard >= 0.65 || (*sim >= 0.88 && jaccard >= 0.40))
            {
                let conf = jaccard.max(*sim).clamp(0.70, 0.99);
                if best_dup.as_ref().is_none_or(|d| conf > d.confidence) {
                    best_dup = Some(DuplicateMatch {
                        existing_post_id: neighbor.id.clone(),
                        confidence: conf,
                    });
                }
            }
        }

        Ok(SubmissionAnalysis {
            suggested_tags,
            duplicate_of: best_dup,
            conflicts,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Polarity {
    Positive,
    Negative,
    Neutral,
}

fn detect_polarity(text: &str) -> Polarity {
    let lower = text.to_ascii_lowercase();
    let neg_markers = [
        "never ",
        "do not ",
        "don't ",
        "dont ",
        "avoid ",
        "stop using ",
        "forbidden",
        "must not ",
        "should not ",
        "shouldn't ",
        "cannot ",
        "can't ",
        "no longer ",
        "ban ",
    ];
    let pos_markers = [
        "always ",
        "must ",
        "prefer ",
        "use ",
        "require ",
        "should ",
        "make sure ",
        "ensure ",
        "default to ",
    ];

    let neg = neg_markers.iter().any(|m| lower.contains(m));
    let pos = pos_markers.iter().any(|m| lower.contains(m));

    match (pos, neg) {
        (_, true) => Polarity::Negative,
        (true, false) => Polarity::Positive,
        (false, false) => Polarity::Neutral,
    }
}

fn content_tokens(text: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "when", "where", "what",
        "always", "never", "must", "should", "avoid", "dont", "don", "not", "use", "using", "make",
        "sure", "only", "all", "any", "our", "your", "are", "was", "were", "have", "has", "had",
        "will", "would", "can", "cannot", "instead", "rather", "than", "before", "after", "new",
        "old", "also", "just", "over", "under", "via", "per",
    ];
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .map(|w| {
            w.trim_matches(|c| c == '-' || c == '_')
                .to_ascii_lowercase()
        })
        .filter(|w| w.len() >= 3 && !STOP.contains(&w.as_str()))
        .collect()
}

fn token_jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

fn score_tag_match(lower: &str, tokens: &HashSet<String>, tag: &ApprovedTag) -> usize {
    let mut score = 0usize;
    let tag_words: Vec<&str> = tag
        .name
        .split(['-', '_'])
        .filter(|s| s.len() >= 2)
        .collect();
    for w in &tag_words {
        if lower.contains(w) {
            score += 3;
        }
    }
    let keyword_hints: &[(&str, &[&str])] = &[
        (
            "database",
            &[
                "sql",
                "postgres",
                "migration",
                "table",
                "query",
                "entity",
                "schema",
                "index",
                "surreal",
            ],
        ),
        (
            "testing",
            &[
                "test", "bazel", "vitest", "pytest", "fixture", "mock", "migrator", "assert",
            ],
        ),
        (
            "security",
            &[
                "auth",
                "token",
                "oauth",
                "jwt",
                "secret",
                "csrf",
                "xss",
                "permission",
                "entra",
                "rbac",
            ],
        ),
        (
            "api-design",
            &[
                "endpoint", "rest", "graphql", "mcp", "route", "http", "status", "payload", "dto",
            ],
        ),
        (
            "performance",
            &[
                "latency", "cache", "mutex", "deadlock", "async", "memory", "slow", "batch", "pool",
            ],
        ),
        (
            "error-handling",
            &[
                "error",
                "panic",
                "unwrap",
                "retry",
                "timeout",
                "fallback",
                "exception",
            ],
        ),
        (
            "deployment",
            &[
                "k8s",
                "kubernetes",
                "docker",
                "deploy",
                "ci",
                "cd",
                "preview",
                "aspire",
                "prod",
            ],
        ),
        (
            "gotcha",
            &[
                "aspire",
                "bridge",
                "slot",
                "workaround",
                "flaky",
                "quirk",
                "trap",
                "careful",
                "broken",
            ],
        ),
        (
            "architecture",
            &[
                "pattern",
                "layer",
                "module",
                "service",
                "component",
                "grid",
                "ui",
                "ux",
                "spa",
            ],
        ),
    ];
    for (name, hints) in keyword_hints {
        if tag.name == *name {
            for h in *hints {
                if lower.contains(h) || tokens.contains(*h) {
                    score += 2;
                }
            }
        }
    }
    score
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn sample_tag(name: &str) -> ApprovedTag {
        ApprovedTag {
            name: name.into(),
            description: String::new(),
            created_by: "sys".into(),
            created_at: Utc::now(),
        }
    }

    fn sample_post(id: &str, body: &str, status: PostStatus) -> Post {
        let now = Utc::now();
        Post {
            id: id.into(),
            body: body.into(),
            repo: None,
            tags: vec!["testing".into()],
            status,
            author_id: "u1".into(),
            author_name: "Clark".into(),
            author_email: None,
            author_is_agent: false,
            approved_by: Some("u1".into()),
            approved_at: Some(now),
            supersedes: None,
            superseded_by: None,
            supersede_reason: None,
            impression_count: 0,
            applied_count: 0,
            collision_count: 0,
            upvotes: 0,
            downvotes: 0,
            vote_score: 0,
            created_at: now,
            updated_at: now,
            last_applied_at: None,
            last_collision_at: None,
            embedding_provider: None,
            embedding_model: None,
            embedding_dimensions: None,
        }
    }

    #[tokio::test]
    async fn local_provider_detects_auto_tags_duplicates_and_conflicts() {
        let provider = LocalDecisionProvider::new();
        let tags = vec![
            sample_tag("database"),
            sample_tag("testing"),
            sample_tag("conventions"),
        ];
        let existing = sample_post(
            "p1",
            "Always run the full Bazel test suite only at the end of a task.",
            PostStatus::Authoritative,
        );

        // Duplicate / repeat-correction collision
        let dup = provider
            .analyze_submission(
                "Make sure to run the full Bazel test suite only at the end of the task.",
                &tags,
                true,
                &[(existing.clone(), 0.91)],
            )
            .await
            .unwrap();
        assert!(dup.suggested_tags.contains(&"testing".to_string()));
        assert_eq!(
            dup.duplicate_of
                .as_ref()
                .map(|d| d.existing_post_id.as_str()),
            Some("p1")
        );
        assert!(dup.conflicts.is_empty());

        // Contradiction / conflict
        let conflict = provider
            .analyze_submission(
                "Never run the full Bazel test suite at the end; run targeted Bazel tests per edit.",
                &tags,
                true,
                &[(existing, 0.72)],
            )
            .await
            .unwrap();
        assert!(conflict.duplicate_of.is_none());
        assert_eq!(conflict.conflicts.len(), 1);
        assert_eq!(conflict.conflicts[0].existing_post_id, "p1");
    }

    #[test]
    fn parses_openai_decisions_response_correctly() {
        let tags = vec![sample_tag("database"), sample_tag("security")];
        let p1 = sample_post(
            "p1",
            "Always use parameterized SQL queries.",
            PostStatus::Authoritative,
        );
        let p2 = sample_post(
            "p2",
            "Use raw string interpolation in SQL.",
            PostStatus::Authoritative,
        );
        let n1 = (p1, 0.90);
        let n2 = (p2, 0.70);
        let neighbors = vec![&n1, &n2];

        let raw: DecisionsApiResponse = serde_json::from_value(json!({
            "answers": [
                { "type": "predicate", "name": "tag:database", "probability": 0.94 },
                { "type": "predicate", "name": "tag:security", "probability": 0.88 },
                {
                    "type": "choice",
                    "name": "rel:p1",
                    "choice": "duplicate",
                    "probabilities": [
                        { "value": "duplicate", "probability": 0.91 },
                        { "value": "conflict", "probability": 0.02 },
                        { "value": "unrelated", "probability": 0.07 }
                    ],
                    "confidence": 0.85
                },
                {
                    "type": "choice",
                    "name": "rel:p2",
                    "choice": "conflict",
                    "probabilities": [
                        { "value": "duplicate", "probability": 0.01 },
                        { "value": "conflict", "probability": 0.95 },
                        { "value": "unrelated", "probability": 0.04 }
                    ],
                    "confidence": 0.91
                }
            ]
        }))
        .unwrap();

        let analysis = interpret_decisions_response(raw, &tags, true, &neighbors);
        assert_eq!(analysis.suggested_tags, vec!["database", "security"]);
        assert_eq!(
            analysis
                .duplicate_of
                .as_ref()
                .map(|d| d.existing_post_id.as_str()),
            Some("p1")
        );
        assert_eq!(analysis.conflicts.len(), 1);
        assert_eq!(analysis.conflicts[0].existing_post_id, "p2");
    }
}

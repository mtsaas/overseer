use crate::domain::{Post, PostStatus, ScoreBreakdown};

/// Default minimum cosine similarity threshold for neural embedding providers
/// (OpenAI `text-embedding-3-*`, Anthropic / Voyage AI `voyage-*`).
pub const DEFAULT_NEURAL_MIN_SIMILARITY: f64 = 0.30;

/// Default minimum cosine similarity threshold for the offline `local` feature-hashing
/// embedder, whose sparse bag-of-n-grams vectors produce lower raw cosines than dense models.
pub const DEFAULT_LOCAL_MIN_SIMILARITY: f64 = 0.12;

/// Returns a sensible default minimum cosine similarity cutoff for the given embedding provider.
pub fn default_min_similarity_for_provider(provider_name: &str) -> f64 {
    match provider_name {
        "local" => DEFAULT_LOCAL_MIN_SIMILARITY,
        _ => DEFAULT_NEURAL_MIN_SIMILARITY,
    }
}

/// Ranking weights governing how semantic vector similarity, human votes,
/// and confirmed agent applications (`ack_applied`) combine into the final search rank.
///
/// Boosts are **multiplicatively scaled by semantic similarity** after candidates pass the
/// `min_similarity` relevance gate, ensuring irrelevant posts can never hijack top results
/// via votes alone while human votes remain the dominant re-ranking signal among relevant hits.
///
/// Passive search impressions (`impression_count`) are intentionally excluded from ranking
/// so noisy broadly-matching posts do not self-amplify.
#[derive(Debug, Clone, Copy)]
pub struct RankingWeights {
    /// Weight applied to cosine similarity in `[0.0, 1.0]`.
    pub similarity_weight: f64,
    /// Dominant multiplier weight applied to signed log human vote score (`upvotes - downvotes`),
    /// scaled by semantic similarity.
    pub vote_weight: f64,
    /// Multiplier weight applied to `ln(1 + applied_count)` for principles agents actually used,
    /// scaled by semantic similarity.
    pub applied_weight: f64,
}

impl Default for RankingWeights {
    fn default() -> Self {
        Self {
            similarity_weight: 1.0,
            // Dominant human feedback multiplier (scaled by similarity):
            // +1 vote => +38% of sim, +5 votes => +99% of sim, +20 votes => +167% of sim
            // -6 votes => -107% of sim (decisively suppresses downvoted guidance)
            vote_weight: 0.55,
            // Agent application multiplier (explicit `ack_applied`, NOT passive impressions):
            // 5 applied => +25% of sim, 20 applied => +43% of sim, 100 applied => +65% of sim
            applied_weight: 0.14,
        }
    }
}

/// Computes the cosine similarity `[0.0, 1.0]` from a SurrealDB cosine distance.
/// SurrealDB `vector::distance::cosine` returns `1.0 - cosine_similarity` in `[0.0, 2.0]`.
pub fn similarity_from_cosine_distance(distance: f64) -> f64 {
    if !distance.is_finite() {
        return 0.0;
    }
    (1.0 - distance).clamp(0.0, 1.0)
}

/// Computes cosine similarity directly between two f32 vectors (used as fallback / tests).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (x, y) in a.iter().zip(b.iter()) {
        let xf = *x as f64;
        let yf = *y as f64;
        dot += xf * yf;
        norm_a += xf * xf;
        norm_b += yf * yf;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 {
        0.0
    } else {
        (dot / denom).clamp(0.0, 1.0)
    }
}

pub fn status_multiplier(status: PostStatus) -> f64 {
    match status {
        PostStatus::Authoritative => 1.0,
        PostStatus::Proposed => 0.50,
        PostStatus::Superseded => 0.25,
        PostStatus::Rejected => 0.05,
    }
}

/// Computes a transparent, similarity-gated hybrid ranking score for a post.
///
/// Effective formula:
/// `base = sim * similarity_weight`
/// `vote_boost = base * sign(votes) * ln(1 + |votes|) * vote_weight`
/// `applied_boost = base * ln(1 + applied_count) * applied_weight`
/// `total = (base + vote_boost + applied_boost) * status_multiplier` (negative raw penalties preserved)
///
/// Because `vote_boost` and `applied_boost` scale proportionally with `sim`, low-similarity
/// posts cannot use votes to leapfrog strong semantic matches, while among relevant matches
/// human votes cleanly dominate `applied_count`.
pub fn score_post(post: &Post, similarity: f64, weights: RankingWeights) -> ScoreBreakdown {
    let sim = similarity.clamp(0.0, 1.0);
    let base = sim * weights.similarity_weight;

    let vote_signal = if post.vote_score == 0 {
        0.0
    } else {
        (post.vote_score as f64).signum() * (1.0 + (post.vote_score.unsigned_abs() as f64)).ln()
    };
    let vote_boost = base * vote_signal * weights.vote_weight;
    let applied_boost = base * (1.0 + post.applied_count as f64).ln() * weights.applied_weight;
    let mult = status_multiplier(post.status);

    // Apply status multiplier to positive scores while preserving negative human vote penalties.
    let raw = base + vote_boost + applied_boost;
    let total = if raw >= 0.0 { raw * mult } else { raw };

    ScoreBreakdown {
        total,
        similarity: sim,
        vote_boost,
        applied_boost,
        status_multiplier: mult,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn sample_post(vote_score: i64, impressions: u64, applied: u64) -> Post {
        let now = Utc::now();
        Post {
            id: "test".into(),
            body: "Always use parameterized queries.".into(),
            repo: None,
            tags: vec!["security".into()],
            status: PostStatus::Authoritative,
            author_id: "u1".into(),
            author_name: "Alice".into(),
            author_email: None,
            author_is_agent: false,
            approved_by: Some("u1".into()),
            approved_at: Some(now),
            supersedes: None,
            superseded_by: None,
            supersede_reason: None,
            impression_count: impressions,
            applied_count: applied,
            collision_count: 0,
            upvotes: vote_score.max(0) as u64,
            downvotes: (-vote_score).max(0) as u64,
            vote_score,
            created_at: now,
            updated_at: now,
            last_applied_at: None,
            last_collision_at: None,
            embedding_provider: None,
            embedding_model: None,
            embedding_dimensions: None,
        }
    }

    #[test]
    fn human_votes_dominate_applied_count() {
        let w = RankingWeights::default();
        let human_loved = sample_post(8, 2, 1);
        let heavily_applied_neutral = sample_post(0, 500, 100);

        let s_loved = score_post(&human_loved, 0.72, w);
        let s_applied = score_post(&heavily_applied_neutral, 0.72, w);

        assert!(
            s_loved.total > s_applied.total,
            "human votes ({}) should outweigh applied telemetry ({})",
            s_loved.total,
            s_applied.total
        );
    }

    #[test]
    fn passive_impressions_do_not_boost_rank() {
        let w = RankingWeights::default();
        let low_impressions = sample_post(0, 1, 0);
        let huge_impressions = sample_post(0, 10_000, 0);

        let s_low = score_post(&low_impressions, 0.80, w);
        let s_high = score_post(&huge_impressions, 0.80, w);

        assert!((s_low.total - s_high.total).abs() < 1e-12);
    }

    #[test]
    fn applied_telemetry_boosts_equal_similarity_posts() {
        let w = RankingWeights::default();
        let unused = sample_post(0, 20, 0);
        let applied = sample_post(0, 20, 12);

        let s_unused = score_post(&unused, 0.80, w);
        let s_applied = score_post(&applied, 0.80, w);

        assert!(s_applied.total > s_unused.total);
    }

    #[test]
    fn downvotes_strongly_suppress_post() {
        let w = RankingWeights::default();
        let downvoted = sample_post(-6, 50, 20);
        let neutral = sample_post(0, 1, 0);

        let s_down = score_post(&downvoted, 0.90, w);
        let s_neutral = score_post(&neutral, 0.65, w);

        assert!(s_down.total < s_neutral.total);
    }

    #[test]
    fn irrelevant_heavily_upvoted_post_cannot_beat_strong_semantic_match() {
        let w = RankingWeights::default();
        let irrelevant_popular = sample_post(20, 500, 50);
        let relevant_neutral = sample_post(0, 0, 0);

        let s_irrelevant = score_post(&irrelevant_popular, 0.05, w);
        let s_relevant = score_post(&relevant_neutral, 0.85, w);

        assert!(
            s_relevant.total > s_irrelevant.total,
            "strong match ({}) must beat irrelevant popular post ({})",
            s_relevant.total,
            s_irrelevant.total
        );
    }

    #[test]
    fn zero_similarity_post_scores_zero_regardless_of_votes() {
        let w = RankingWeights::default();
        let popular = sample_post(100, 1000, 500);
        let s = score_post(&popular, 0.0, w);
        assert_eq!(s.total, 0.0);
        assert_eq!(s.vote_boost, 0.0);
        assert_eq!(s.applied_boost, 0.0);
    }
}

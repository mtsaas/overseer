use async_trait::async_trait;

use crate::embeddings::{EmbedInputType, EmbeddingError, EmbeddingProvider};

/// Deterministic local feature-hashing embedder (word unigrams + character trigrams)
/// normalized to unit length. Produces meaningful lexical/subword cosine similarity
/// with zero network calls — ideal for tests and offline local development.
pub struct LocalHashEmbedder {
    dimensions: usize,
}

impl LocalHashEmbedder {
    pub fn new(dimensions: usize) -> Self {
        Self {
            dimensions: dimensions.max(32),
        }
    }
}

fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn add_feature(vec: &mut [f32], feature: &str, weight: f32) {
    let h = fnv1a_hash(feature.as_bytes());
    let idx = (h as usize) % vec.len();
    let sign = if (h >> 63) == 0 { 1.0_f32 } else { -1.0_f32 };
    vec[idx] += sign * weight;
}

#[async_trait]
impl EmbeddingProvider for LocalHashEmbedder {
    fn provider_name(&self) -> &'static str {
        "local"
    }

    fn model_name(&self) -> &str {
        "local-hash-ngram-v1"
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }

    async fn embed(
        &self,
        text: &str,
        _input_type: EmbedInputType,
    ) -> Result<Vec<f32>, EmbeddingError> {
        let mut vec = vec![0.0_f32; self.dimensions];
        let lower = text.to_ascii_lowercase();

        let tokens: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .filter(|t| t.len() >= 2)
            .collect();

        for (i, tok) in tokens.iter().enumerate() {
            // Word unigram (strong weight)
            add_feature(&mut vec, &format!("w:{tok}"), 2.0);
            // Word bigram
            if let Some(next) = tokens.get(i + 1) {
                add_feature(&mut vec, &format!("b:{tok}_{next}"), 1.2);
            }
            // Character trigrams for morphological similarity (e.g. migrate/migrations)
            let bytes = tok.as_bytes();
            if bytes.len() >= 3 {
                for win in bytes.windows(3) {
                    if let Ok(tri) = std::str::from_utf8(win) {
                        add_feature(&mut vec, &format!("c:{tri}"), 0.5);
                    }
                }
            }
        }

        let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 0.0 {
            for v in &mut vec {
                *v /= norm;
            }
        } else {
            vec[0] = 1.0;
        }

        Ok(vec)
    }
}

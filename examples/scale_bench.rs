//! Offline scale benchmark for Overseer (zero live API calls).
//!
//! Uses deterministic local embeddings at realistic dimensionalities (e.g. 1536d for
//! OpenAI `text-embedding-3-small` parity, or 256d for local dev) and the local
//! heuristic decision provider to measure:
//!   - Ingest throughput & per-post insert latency (with live HNSW updates)
//!   - Unfiltered vector search latency (p50 / p95 / p99)
//!   - Repo-scoped vector search latency (dense repo = HNSW fast path; sparse repo = fallback path)
//!   - End-to-end `publish()` latency (embed + neighbor search + decision + HNSW insert)
//!   - `/review` board load latency (`review_board_state`)
//!   - Cold restart / SurrealKV reopen + `count_mismatched_embeddings()` latency
//!   - Process RSS memory & SurrealKV on-disk footprint
//!
//! Usage:
//!   cargo run --release --example scale_bench -- \
//!     --backend surrealkv --dims 1536 --scales 250,1000,2500,5000,10000 --queries 40

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use overseer::auth::{AuthorityLevel, Principal};
use overseer::decision::LocalDecisionProvider;
use overseer::domain::PostStatus;
use overseer::embeddings::local::LocalHashEmbedder;
use overseer::embeddings::{EmbedInputType, EmbeddingProvider};
use overseer::service::{OverseerService, PublishInput, SearchInput};
use overseer::storage::{NewPostRecord, SurrealStore};
use serde::Serialize;

const TOPICS: &[&str] = &[
    "postgres",
    "migrations",
    "transactions",
    "connection-pooling",
    "indexes",
    "rust",
    "tokio",
    "async",
    "channels",
    "backpressure",
    "kubernetes",
    "helm",
    "ingress",
    "pod-disruption",
    "autoscaling",
    "typescript",
    "react",
    "vite",
    "ssr",
    "caching",
    "oauth",
    "entra-id",
    "jwt",
    "jwks",
    "rbac",
    "observability",
    "tracing",
    "opentelemetry",
    "metrics",
    "alerts",
    "grpc",
    "protobuf",
    "retries",
    "idempotency",
    "circuit-breakers",
    "ci-cd",
    "docker",
    "artifacts",
    "feature-flags",
    "rollbacks",
];

const ACTIONS: &[&str] = &[
    "Always enforce",
    "Prefer using",
    "Never bypass",
    "Require explicit",
    "Validate before",
    "Pin versions for",
    "Emit structured logs on",
    "Add timeout budgets to",
    "Isolate failures in",
    "Run expand-and-contract for",
];

const PATTERNS: &[&str] = &[
    "zero-downtime schema rollouts with backward-compatible columns",
    "bounded queues with explicit shed policies under load spikes",
    "idempotency keys persisted in the same transaction boundary",
    "parameterized SQL statements and strict read-only replicas",
    "short-lived bearer tokens validated against cached JWKS keys",
    "deterministic unit tests without live network dependencies",
    "exponential backoff with jitter on transient upstream 5xx responses",
    "explicit context deadlines propagated across RPC boundaries",
    "canary deployments gated on p99 latency and error budget burn",
    "structured error chains preserving underlying transport causes",
];

const TAGS: &[&str] = &[
    "architecture",
    "security",
    "database",
    "testing",
    "performance",
    "conventions",
    "devops",
];

const REPOS: &[&str] = &[
    "acme/core-api", // dense repo (~30% of posts)
    "acme/web-frontend",
    "acme/billing-svc",
    "acme/auth-gateway",
    "acme/data-pipeline",
    "acme/search-worker",
    "acme/mobile-ios",
    "acme/infra-terraform",
    "acme/ml-inference",
    "acme/cli-tooling",
];

const SPARSE_REPO: &str = "acme/tiny-service";

#[derive(Debug, Clone, Serialize)]
struct LatencyStats {
    samples: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    qps: f64,
}

#[derive(Debug, Clone, Serialize)]
struct ScalePointResult {
    backend: String,
    dimensions: usize,
    post_count: usize,
    ingest_batch_posts: usize,
    ingest_batch_secs: f64,
    ingest_posts_per_sec: f64,
    search_unfiltered: LatencyStats,
    search_dense_repo: LatencyStats,
    search_sparse_repo: LatencyStats,
    publish_e2e: LatencyStats,
    review_board: LatencyStats,
    rss_mb: f64,
    disk_mb: f64,
}

#[derive(Debug, Clone, Serialize)]
struct BenchSummary {
    backend: String,
    dimensions: usize,
    queries_per_point: usize,
    points: Vec<ScalePointResult>,
    reopen_ms: Option<f64>,
    mismatch_scan_ms: Option<f64>,
}

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((pct / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn summarize_latencies(mut samples_ms: Vec<f64>) -> LatencyStats {
    samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = samples_ms.len();
    let sum: f64 = samples_ms.iter().sum();
    let mean_ms = if n > 0 { sum / n as f64 } else { 0.0 };
    let qps = if mean_ms > 0.0 { 1000.0 / mean_ms } else { 0.0 };
    LatencyStats {
        samples: n,
        mean_ms,
        p50_ms: percentile(&samples_ms, 50.0),
        p95_ms: percentile(&samples_ms, 95.0),
        p99_ms: percentile(&samples_ms, 99.0),
        max_ms: samples_ms.last().copied().unwrap_or(0.0),
        qps,
    }
}

fn current_rss_mb() -> f64 {
    let pid = std::process::id().to_string();
    let out = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output();
    if let Ok(output) = out
        && let Ok(s) = String::from_utf8(output.stdout)
        && let Ok(kb) = s.trim().parse::<f64>()
    {
        return kb / 1024.0;
    }
    0.0
}

fn dir_size_mb(path: &Path) -> f64 {
    fn walk(p: &Path) -> u64 {
        let mut total = 0u64;
        if let Ok(rd) = std::fs::read_dir(p) {
            for entry in rd.flatten() {
                let ep = entry.path();
                if let Ok(meta) = entry.metadata() {
                    if meta.is_dir() {
                        total += walk(&ep);
                    } else {
                        total += meta.len();
                    }
                }
            }
        }
        total
    }
    walk(path) as f64 / (1024.0 * 1024.0)
}

fn synthetic_post(idx: usize) -> (String, Option<String>, Vec<String>) {
    let t1 = TOPICS[idx % TOPICS.len()];
    let t2 = TOPICS[(idx * 7 + 3) % TOPICS.len()];
    let action = ACTIONS[(idx * 3) % ACTIONS.len()];
    let pattern = PATTERNS[(idx * 5 + 1) % PATTERNS.len()];
    let tag1 = TAGS[idx % TAGS.len()].to_string();
    let tag2 = TAGS[(idx * 3 + 2) % TAGS.len()].to_string();
    let tags = if tag1 == tag2 {
        vec![tag1]
    } else {
        vec![tag1, tag2]
    };

    // Realistic distribution:
    // - 10% global (repo = None)
    // - 30% dense repo ("acme/core-api")
    // - 12 posts total in SPARSE_REPO ("acme/tiny-service") to exercise sparse-repo search
    // - remainder spread evenly across other repos
    let repo = if idx < 120 && idx % 10 == 9 {
        Some(SPARSE_REPO.to_string())
    } else {
        let bucket = idx % 20;
        if bucket < 2 {
            None
        } else if bucket < 8 {
            Some(REPOS[0].to_string())
        } else {
            let r = 1 + ((idx / 3) % (REPOS.len() - 1));
            Some(REPOS[r].to_string())
        }
    };

    let body = format!(
        "[rule-{idx:05}] {action} {t1}/{t2} {pattern} in service tier {}.",
        idx % 17
    );
    (body, repo, tags)
}

fn synthetic_query(idx: usize) -> String {
    let t1 = TOPICS[(idx * 5 + 1) % TOPICS.len()];
    let t2 = TOPICS[(idx * 11 + 2) % TOPICS.len()];
    let pattern = PATTERNS[idx % PATTERNS.len()];
    format!("{t1} {t2} {pattern}")
}

fn parse_arg(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let backend = parse_arg(&args, "--backend").unwrap_or_else(|| "surrealkv".into());
    let dims: usize = parse_arg(&args, "--dims")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1536);
    let queries: usize = parse_arg(&args, "--queries")
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let json_out = parse_arg(&args, "--json");
    let scales: Vec<usize> = parse_arg(&args, "--scales")
        .map(|s| {
            s.split(',')
                .filter_map(|p| p.trim().parse::<usize>().ok())
                .collect()
        })
        .unwrap_or_else(|| vec![250, 1_000, 2_500, 5_000, 10_000]);

    let temp_dir = std::env::temp_dir().join(format!(
        "overseer-bench-{}-{}-{}",
        backend,
        dims,
        ulid::Ulid::new().to_string().to_ascii_lowercase()
    ));
    let endpoint = match backend.as_str() {
        "mem" => "mem://".to_string(),
        "surrealkv" => {
            std::fs::create_dir_all(&temp_dir)?;
            format!("surrealkv://{}", temp_dir.display())
        }
        other => anyhow::bail!("unsupported --backend '{other}'; use 'surrealkv' or 'mem'"),
    };

    let admin = Principal {
        id: "bench-admin".into(),
        display_name: "Bench Admin".into(),
        email: Some("bench@example.com".into()),
        tenant_id: None,
        roles: vec!["Overseer.Admin".into()],
        groups: vec![],
        authority: AuthorityLevel::Admin,
        is_agent: false,
    };

    let embedder = Arc::new(LocalHashEmbedder::new(dims));
    let decision = Arc::new(LocalDecisionProvider::new());
    let store = SurrealStore::connect(&endpoint, "overseer_bench", "bench", dims).await?;
    let service = OverseerService::new(store.clone(), embedder.clone(), decision.clone());
    service
        .seed_defaults(
            &admin,
            &TAGS.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
        )
        .await?;

    eprintln!(
        "=== Overseer Scale Benchmark: backend={backend} dims={dims} scales={scales:?} queries={queries} ==="
    );
    eprintln!(
        "{:<8} {:>9} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10} {:>8} {:>8}",
        "POSTS",
        "INGEST/s",
        "UNF p50",
        "UNF p95",
        "DENSE p50",
        "SPARSE p50",
        "PUB p50",
        "REV p50",
        "RSS MB",
        "DISK MB"
    );

    let mut current_count = 0usize;
    let mut results = Vec::new();

    for &target in &scales {
        let to_insert = target.saturating_sub(current_count);
        let t_ingest = Instant::now();
        for i in current_count..target {
            let (body, repo, tags) = synthetic_post(i);
            let embed_text = format!("{body} {}", tags.join(" "));
            let vec = embedder
                .embed(&embed_text, EmbedInputType::Document)
                .await?;
            store
                .create_post(NewPostRecord {
                    body,
                    repo,
                    tags,
                    status: PostStatus::Authoritative,
                    author_id: admin.id.clone(),
                    author_name: admin.display_name.clone(),
                    author_email: admin.email.clone(),
                    author_is_agent: false,
                    approved_by: Some(admin.id.clone()),
                    approved_at: Some(chrono::Utc::now()),
                    supersedes: None,
                    supersede_reason: None,
                    embedding: vec,
                    embedding_provider: "local".into(),
                    embedding_model: "local-hash-ngram-v1".into(),
                    embedding_dimensions: dims,
                })
                .await?;
        }
        let ingest_secs = t_ingest.elapsed().as_secs_f64();
        let ingest_rate = if ingest_secs > 0.0 {
            to_insert as f64 / ingest_secs
        } else {
            0.0
        };
        current_count = target;

        // Warmup 3 queries
        for w in 0..3 {
            let _ = service
                .search(
                    SearchInput {
                        query: synthetic_query(w),
                        repo: None,
                        tags: vec![],
                        limit: 8,
                        include_proposed: false,
                        include_superseded: false,
                        min_similarity: Some(0.05),
                    },
                    false,
                )
                .await?;
        }

        // 1. Unfiltered vector search (HNSW fast path)
        let mut unf_ms = Vec::with_capacity(queries);
        for q in 0..queries {
            let t = Instant::now();
            let _ = service
                .search(
                    SearchInput {
                        query: synthetic_query(q),
                        repo: None,
                        tags: vec![],
                        limit: 8,
                        include_proposed: false,
                        include_superseded: false,
                        min_similarity: Some(0.05),
                    },
                    false,
                )
                .await?;
            unf_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // 2. Repo-scoped search (dense repo: 30% of corpus + 10% global -> HNSW fast path)
        let mut dense_ms = Vec::with_capacity(queries);
        for q in 0..queries {
            let t = Instant::now();
            let _ = service
                .search(
                    SearchInput {
                        query: synthetic_query(q + 100),
                        repo: Some(REPOS[0].to_string()),
                        tags: vec![],
                        limit: 8,
                        include_proposed: false,
                        include_superseded: false,
                        min_similarity: Some(0.05),
                    },
                    false,
                )
                .await?;
            dense_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // 3. Repo-scoped search (sparse repo: 12 posts + 10% global -> may trigger exact-cosine fallback)
        let sparse_queries = queries.min(12);
        let mut sparse_ms = Vec::with_capacity(sparse_queries);
        for q in 0..sparse_queries {
            let t = Instant::now();
            let _ = service
                .search(
                    SearchInput {
                        query: synthetic_query(q + 200),
                        repo: Some(SPARSE_REPO.to_string()),
                        tags: vec![],
                        limit: 8,
                        include_proposed: false,
                        include_superseded: false,
                        min_similarity: Some(0.05),
                    },
                    false,
                )
                .await?;
            sparse_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // 4. End-to-end publish() (embed + neighbor search + local decision + HNSW insert)
        let pub_samples = 8usize;
        let mut pub_ms = Vec::with_capacity(pub_samples);
        for p in 0..pub_samples {
            let unique_id = current_count + p + 100_000;
            let body = format!(
                "Bench publish {unique_id}: enforce strict schema versioning for {} service.",
                TOPICS[p % TOPICS.len()]
            );
            let t = Instant::now();
            let _ = service
                .publish(
                    &admin,
                    PublishInput {
                        body,
                        repo: Some(REPOS[0].to_string()),
                        tags: vec!["architecture".into()],
                    },
                )
                .await?;
            pub_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        current_count += pub_samples;

        // 5. /review board state load
        let rev_samples = 5usize;
        let mut rev_ms = Vec::with_capacity(rev_samples);
        for _ in 0..rev_samples {
            let t = Instant::now();
            let _ = service.review_board_state(&admin).await?;
            rev_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        let rss_mb = current_rss_mb();
        let disk_mb = if backend == "surrealkv" {
            dir_size_mb(&temp_dir)
        } else {
            0.0
        };

        let point = ScalePointResult {
            backend: backend.clone(),
            dimensions: dims,
            post_count: current_count,
            ingest_batch_posts: to_insert,
            ingest_batch_secs: ingest_secs,
            ingest_posts_per_sec: ingest_rate,
            search_unfiltered: summarize_latencies(unf_ms),
            search_dense_repo: summarize_latencies(dense_ms),
            search_sparse_repo: summarize_latencies(sparse_ms),
            publish_e2e: summarize_latencies(pub_ms),
            review_board: summarize_latencies(rev_ms),
            rss_mb,
            disk_mb,
        };

        eprintln!(
            "{:<8} {:>9.1} {:>8.2}ms {:>8.2}ms {:>8.2}ms {:>8.2}ms {:>8.2}ms {:>8.2}ms {:>8.1} {:>8.1}",
            point.post_count,
            point.ingest_posts_per_sec,
            point.search_unfiltered.p50_ms,
            point.search_unfiltered.p95_ms,
            point.search_dense_repo.p50_ms,
            point.search_sparse_repo.p50_ms,
            point.publish_e2e.p50_ms,
            point.review_board.p50_ms,
            point.rss_mb,
            point.disk_mb,
        );

        results.push(point);
    }

    // Measure cold reopen + startup mismatch scan for persistent SurrealKV
    drop(service);
    drop(store);

    let (reopen_ms, mismatch_scan_ms) = if backend == "surrealkv" {
        let mut store_opt = None;
        let mut open_ms = 0.0;
        for _ in 0..40 {
            let t = Instant::now();
            match SurrealStore::connect(&endpoint, "overseer_bench", "bench", dims).await {
                Ok(s) => {
                    open_ms = t.elapsed().as_secs_f64() * 1000.0;
                    store_opt = Some(s);
                    break;
                }
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
        if let Some(reopened) = store_opt {
            let svc = OverseerService::new(reopened, embedder.clone(), decision.clone());
            let t = Instant::now();
            let _ = svc.count_mismatched_embeddings().await?;
            let scan_ms = t.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "Cold reopen ({current_count} posts): {open_ms:.1} ms | startup provenance scan: {scan_ms:.1} ms"
            );
            (Some(open_ms), Some(scan_ms))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    let summary = BenchSummary {
        backend: backend.clone(),
        dimensions: dims,
        queries_per_point: queries,
        points: results,
        reopen_ms,
        mismatch_scan_ms,
    };

    if let Some(path) = json_out {
        std::fs::write(&path, serde_json::to_string_pretty(&summary)?)?;
        eprintln!("Wrote JSON benchmark results to {path}");
    }

    if backend == "surrealkv" {
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    Ok(())
}

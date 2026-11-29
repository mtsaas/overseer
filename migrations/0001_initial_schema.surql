-- 0001: Initial Overseer schema (tables, fields, and non-vector indexes).
--
-- Note: `post_embedding_hnsw` is intentionally managed outside static `.surql`
-- migrations because its `DIMENSION` is runtime-configured via embedding
-- settings and rebuilt automatically via `--reindex` / `--auto-reindex`.

DEFINE TABLE IF NOT EXISTS approved_tag SCHEMALESS;
DEFINE INDEX IF NOT EXISTS approved_tag_name_unique ON approved_tag FIELDS name UNIQUE;

DEFINE TABLE IF NOT EXISTS post SCHEMALESS;
DEFINE FIELD IF NOT EXISTS embedding ON post TYPE array<float>;
DEFINE INDEX IF NOT EXISTS post_id_unique ON post FIELDS post_id UNIQUE;
DEFINE INDEX IF NOT EXISTS post_status_idx ON post FIELDS status;
DEFINE INDEX IF NOT EXISTS post_repo_idx ON post FIELDS repo;

DEFINE TABLE IF NOT EXISTS vote SCHEMALESS;
DEFINE INDEX IF NOT EXISTS vote_unique ON vote FIELDS post_id, user_id UNIQUE;

DEFINE TABLE IF NOT EXISTS collision SCHEMALESS;
DEFINE INDEX IF NOT EXISTS collision_post_idx ON collision FIELDS post_id;

DEFINE TABLE IF NOT EXISTS conflict SCHEMALESS;
DEFINE INDEX IF NOT EXISTS conflict_id_unique ON conflict FIELDS conflict_id UNIQUE;
DEFINE INDEX IF NOT EXISTS conflict_status_idx ON conflict FIELDS status;

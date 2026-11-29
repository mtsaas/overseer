use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};
use surrealdb::Surreal;
use surrealdb::engine::any::Any;
use surrealdb::types::SurrealValue;

use crate::domain::DomainError;

pub const MIGRATION_TABLE: &str = "_schema_migration";

/// A single forward-only SurrealQL migration embedded into the Overseer binary.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Ordered list of all embedded schema migrations.
///
/// Rules:
/// - Never edit or reorder a migration that has already been released.
/// - Add new migrations as `migrations/NNNN_<name>.surql` with strictly ascending `version`.
/// - Keep `post_embedding_hnsw` out of static migrations (its dimension is runtime-configured).
pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "initial_schema",
    sql: include_str!("../../migrations/0001_initial_schema.surql"),
}];

/// Record persisted in `_schema_migration` for each applied migration.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AppliedMigration {
    pub version: u32,
    pub name: String,
    pub checksum: String,
    pub applied_at: DateTime<Utc>,
}

/// Summary returned after running pending migrations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub applied: Vec<u32>,
    pub current_version: u32,
}

#[derive(Debug, Clone, SurrealValue)]
struct MigrationRow {
    version: i64,
    name: String,
    checksum: String,
    applied_at: String,
}

fn map_err(e: impl std::fmt::Display) -> DomainError {
    DomainError::Storage(e.to_string())
}

fn parse_dt(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

/// Computes a deterministic SHA-256 hex digest of migration SQL (normalizing CRLF to LF).
pub fn migration_checksum(sql: &str) -> String {
    let normalized = sql.replace("\r\n", "\n");
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    hex::encode(hasher.finalize())
}

fn validate_migration_list(migrations: &[Migration]) -> Result<(), DomainError> {
    let mut prev_version = 0u32;
    for m in migrations {
        if m.version == 0 {
            return Err(DomainError::Storage(
                "migration version must be greater than 0".into(),
            ));
        }
        if m.version <= prev_version {
            return Err(DomainError::Storage(format!(
                "migrations must have strictly ascending version numbers (got {} after {})",
                m.version, prev_version
            )));
        }
        if m.name.trim().is_empty() {
            return Err(DomainError::Storage(format!(
                "migration {:04} must have a non-empty name",
                m.version
            )));
        }
        prev_version = m.version;
    }
    Ok(())
}

async fn ensure_migration_table(db: &Surreal<Any>) -> Result<(), DomainError> {
    let ddl = format!(
        "DEFINE TABLE IF NOT EXISTS {MIGRATION_TABLE} SCHEMALESS; \
         DEFINE INDEX IF NOT EXISTS {MIGRATION_TABLE}_version_unique ON {MIGRATION_TABLE} FIELDS version UNIQUE;"
    );
    db.query(ddl)
        .await
        .map_err(map_err)?
        .check()
        .map_err(map_err)?;
    Ok(())
}

/// Lists all migrations recorded in `_schema_migration` in ascending version order.
pub async fn list_applied_migrations(
    db: &Surreal<Any>,
) -> Result<Vec<AppliedMigration>, DomainError> {
    ensure_migration_table(db).await?;
    let mut resp = db
        .query(format!(
            "SELECT version, name, checksum, applied_at \
             FROM {MIGRATION_TABLE} ORDER BY version ASC;"
        ))
        .await
        .map_err(map_err)?
        .check()
        .map_err(map_err)?;
    let rows: Vec<MigrationRow> = resp.take(0).map_err(map_err)?;
    rows.into_iter()
        .map(|r| {
            let version = u32::try_from(r.version).map_err(|_| {
                DomainError::Storage(format!(
                    "invalid migration version '{}' in {MIGRATION_TABLE}",
                    r.version
                ))
            })?;
            Ok(AppliedMigration {
                version,
                name: r.name,
                checksum: r.checksum,
                applied_at: parse_dt(&r.applied_at),
            })
        })
        .collect()
}

/// Validates already-applied migrations and applies any pending migrations in ascending order.
pub async fn run_migrations(
    db: &Surreal<Any>,
    migrations: &[Migration],
) -> Result<MigrationReport, DomainError> {
    validate_migration_list(migrations)?;
    let existing = list_applied_migrations(db).await?;

    let latest_known = migrations.last().map(|m| m.version).unwrap_or(0);
    if let Some(max_applied) = existing.iter().map(|m| m.version).max()
        && max_applied > latest_known
    {
        return Err(DomainError::Storage(format!(
            "database schema version {max_applied} is newer than this Overseer binary (supports up to version {latest_known}); upgrade Overseer before starting"
        )));
    }

    let by_version: HashMap<u32, &AppliedMigration> =
        existing.iter().map(|m| (m.version, m)).collect();

    let mut newly_applied = Vec::new();
    for migration in migrations {
        let expected_checksum = migration_checksum(migration.sql);
        if let Some(applied) = by_version.get(&migration.version) {
            if applied.checksum != expected_checksum {
                return Err(DomainError::Storage(format!(
                    "checksum mismatch for applied migration {:04}_{}: database has {}, binary has {} (never edit an already-applied migration; create a new numbered migration instead)",
                    migration.version, migration.name, applied.checksum, expected_checksum
                )));
            }
            continue;
        }

        db.query(migration.sql)
            .await
            .map_err(|e| {
                DomainError::Storage(format!(
                    "migration {:04}_{} failed: {e}",
                    migration.version, migration.name
                ))
            })?
            .check()
            .map_err(|e| {
                DomainError::Storage(format!(
                    "migration {:04}_{} failed: {e}",
                    migration.version, migration.name
                ))
            })?;

        let record_key = format!("v{:04}", migration.version);
        let row = MigrationRow {
            version: i64::from(migration.version),
            name: migration.name.to_string(),
            checksum: expected_checksum,
            applied_at: Utc::now().to_rfc3339(),
        };
        db.query(format!(
            "UPSERT type::record('{MIGRATION_TABLE}', $key) CONTENT $row;"
        ))
        .bind(("key", record_key))
        .bind(("row", row))
        .await
        .map_err(map_err)?
        .check()
        .map_err(map_err)?;

        tracing::info!(
            version = migration.version,
            name = migration.name,
            "Applied database schema migration"
        );
        newly_applied.push(migration.version);
    }

    Ok(MigrationReport {
        applied: newly_applied,
        current_version: latest_known,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_migrations_are_strictly_ascending_and_valid() {
        validate_migration_list(MIGRATIONS).expect("MIGRATIONS must be valid");
        assert!(!MIGRATIONS.is_empty());
        assert_eq!(MIGRATIONS[0].version, 1);
    }

    #[test]
    fn checksum_normalizes_crlf_line_endings() {
        let lf = "DEFINE TABLE a;\nDEFINE TABLE b;\n";
        let crlf = "DEFINE TABLE a;\r\nDEFINE TABLE b;\r\n";
        assert_eq!(migration_checksum(lf), migration_checksum(crlf));
    }

    #[test]
    fn validate_rejects_duplicate_or_zero_versions() {
        let zero = [Migration {
            version: 0,
            name: "bad",
            sql: "",
        }];
        assert!(validate_migration_list(&zero).is_err());

        let dup = [
            Migration {
                version: 1,
                name: "one",
                sql: "",
            },
            Migration {
                version: 1,
                name: "dup",
                sql: "",
            },
        ];
        assert!(validate_migration_list(&dup).is_err());
    }
}

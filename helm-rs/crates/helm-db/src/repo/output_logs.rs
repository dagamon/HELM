use anyhow::Result;
use helm_core::models::OutputLogEntry;
use sqlx::{FromRow, QueryBuilder, SqlitePool};
use std::time::Duration;

#[derive(Debug, Clone, FromRow)]
pub struct OutputLogRow {
    pub stream: String,
    pub line: String,
    pub ts: String,
}

impl From<OutputLogRow> for OutputLogEntry {
    fn from(r: OutputLogRow) -> Self {
        OutputLogEntry {
            stream: r.stream,
            line: r.line,
            ts: r.ts,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct CleanupStats {
    pub deleted_by_age: i64,
    pub deleted_by_total_cap: i64,
    pub deleted_by_entity_cap: i64,
    pub deleted_total: i64,
    pub remaining_rows: i64,
}

// Do scans and sorts as WAL reads, not inside DELETE: SQLite reserves its
// only writer even when a DELETE's subquery ultimately finds no rows.
// Output is append-only with AUTOINCREMENT ids, so rows inserted after
// selection cannot be picked up by a later batch.
async fn delete_selected(pool: &SqlitePool, ids: &[i64]) -> Result<i64> {
    let mut deleted = 0;
    for batch in ids.chunks(500) {
        let mut query = QueryBuilder::new("DELETE FROM output_logs WHERE id IN (");
        let mut values = query.separated(", ");
        for id in batch {
            values.push_bind(*id);
        }
        query.push(")");
        deleted += query.build().execute(pool).await?.rows_affected() as i64;
    }
    Ok(deleted)
}

pub async fn cleanup(
    pool: &SqlitePool,
    retention_days: i64,
    max_rows_total: i64,
    max_rows_per_entity: i64,
) -> Result<CleanupStats> {
    let mut stats = CleanupStats::default();

    if retention_days > 0 {
        let cutoff = format!("-{retention_days} days");
        let ids = sqlx::query_scalar("SELECT id FROM output_logs WHERE ts < datetime('now', ?)")
            .bind(cutoff)
            .fetch_all(pool)
            .await?;
        stats.deleted_by_age = delete_selected(pool, &ids).await?;
    }

    if max_rows_total > 0 {
        let ids = sqlx::query_scalar(
            "SELECT id FROM output_logs ORDER BY ts DESC, id DESC LIMIT -1 OFFSET ?",
        )
        .bind(max_rows_total)
        .fetch_all(pool)
        .await?;
        stats.deleted_by_total_cap = delete_selected(pool, &ids).await?;
    }

    if max_rows_per_entity > 0 {
        #[derive(FromRow)]
        struct EntityKey {
            entity_type: String,
            entity_id: i64,
        }
        let entities: Vec<EntityKey> =
            sqlx::query_as("SELECT DISTINCT entity_type, entity_id FROM output_logs")
                .fetch_all(pool)
                .await?;
        for e in entities {
            let ids = sqlx::query_scalar(
                "SELECT id FROM output_logs WHERE entity_type = ? AND entity_id = ?
                 ORDER BY ts DESC, id DESC LIMIT -1 OFFSET ?",
            )
            .bind(e.entity_type)
            .bind(e.entity_id)
            .bind(max_rows_per_entity)
            .fetch_all(pool)
            .await?;
            stats.deleted_by_entity_cap += delete_selected(pool, &ids).await?;
        }
    }

    stats.deleted_total =
        stats.deleted_by_age + stats.deleted_by_total_cap + stats.deleted_by_entity_cap;
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM output_logs")
        .fetch_one(pool)
        .await?;
    stats.remaining_rows = count.0;
    Ok(stats)
}

pub async fn vacuum(pool: &SqlitePool) -> Result<()> {
    sqlx::query("VACUUM").execute(pool).await?;
    Ok(())
}

fn is_lock_contention(error: &sqlx::Error) -> bool {
    // SQLx exposes the extended SQLite code. Its low byte is the primary
    // result code (SQLITE_BUSY or SQLITE_LOCKED).
    let code = error
        .as_database_error()
        .and_then(|e| e.code())
        .and_then(|c| c.parse::<u32>().ok());
    matches!(code.map(|c| c & 0xff), Some(5 | 6))
}

pub async fn insert(
    pool: &SqlitePool,
    entity_type: &str,
    entity_id: i64,
    stream: &str,
    line: &str,
) -> Result<()> {
    // Retry only a rejected statement, never an ambiguous I/O failure.
    // Release the pool connection during backoff and bound pipe stalls.
    let mut delays = [50, 100].into_iter();
    loop {
        let result = sqlx::query(
            "INSERT INTO output_logs (entity_type, entity_id, stream, line) VALUES (?, ?, ?, ?)",
        )
        .bind(entity_type)
        .bind(entity_id)
        .bind(stream)
        .bind(line)
        .execute(pool)
        .await;
        match result {
            Ok(_) => return Ok(()),
            Err(e) if is_lock_contention(&e) => {
                let Some(ms) = delays.next() else {
                    return Err(e.into());
                };
                tracing::debug!(entity_type, entity_id, ms, "output_logs.retry_locked");
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Fetch the most recent `limit` lines for an entity, returned in chronological order.
pub async fn recent(
    pool: &SqlitePool,
    entity_type: &str,
    entity_id: i64,
    limit: i64,
) -> Result<Vec<OutputLogRow>> {
    let mut rows = sqlx::query_as::<_, OutputLogRow>(
        "SELECT stream, line, ts FROM output_logs
         WHERE entity_type = ? AND entity_id = ?
         ORDER BY ts DESC LIMIT ?",
    )
    .bind(entity_type)
    .bind(entity_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.reverse();
    Ok(rows)
}

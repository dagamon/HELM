use helm_db::{repo::output_logs, Db};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::SqlitePool;
use std::time::Duration;
use tokio::time::{sleep, timeout};

async fn test_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("logs.db"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_millis(10));
    let pool = SqlitePool::connect_with(options).await.unwrap();
    helm_db::migrations::run(&pool).await.unwrap();
    (dir, pool)
}

#[tokio::test]
async fn transient_writer_contention_preserves_each_line_once() {
    let (_dir, pool) = test_pool().await;
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO settings (key, value) VALUES ('busy', '1')")
        .execute(&mut *writer)
        .await
        .unwrap();

    let release = async {
        sleep(Duration::from_millis(40)).await;
        writer.commit().await.unwrap();
    };
    let (a, b, ()) = tokio::join!(
        output_logs::insert(&pool, "service", 1, "stdout", "first"),
        output_logs::insert(&pool, "service", 2, "stderr", "second"),
        release,
    );
    a.unwrap();
    b.unwrap();
    for (id, line) in [(1, "first"), (2, "second")] {
        let rows = output_logs::recent(&pool, "service", id, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].line, line);
    }
}

#[tokio::test]
async fn persistent_contention_returns_the_database_error() {
    let (_dir, pool) = test_pool().await;
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM output_logs")
        .execute(&mut *writer)
        .await
        .unwrap();
    let error = timeout(
        Duration::from_secs(2),
        output_logs::insert(&pool, "script", 1, "stdout", "blocked"),
    )
    .await
    .expect("retries must be bounded")
    .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<sqlx::Error>()
            .unwrap()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("5")
    );
    writer.rollback().await.unwrap();
}

#[tokio::test]
async fn cleanup_with_nothing_to_prune_does_not_need_the_writer() {
    let (_dir, pool) = test_pool().await;
    output_logs::insert(&pool, "service", 1, "stdout", "new")
        .await
        .unwrap();
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM output_logs")
        .execute(&mut *writer)
        .await
        .unwrap();
    // In WAL mode the reader sees the last committed row, not the
    // uncommitted delete. No retention rule should take a write lock.
    let stats = output_logs::cleanup(&pool, 14, 100, 10).await.unwrap();
    assert_eq!(stats.deleted_total, 0);
    assert_eq!(stats.remaining_rows, 1);
    writer.rollback().await.unwrap();
}

#[tokio::test]
async fn cleanup_preserves_caps_and_newest_ids_across_batches() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::connect(dir.path().join("logs.db").to_str().unwrap())
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n < 4000)
         INSERT INTO output_logs (entity_type, entity_id, stream, line, ts)
         SELECT 'service', n % 2, 'stdout', n,
                CASE WHEN n > 3000 THEN '2000-01-01' ELSE datetime('now') END FROM seq",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let stats = output_logs::cleanup(&db.pool, 1, 2000, 3).await.unwrap();
    assert_eq!(stats.deleted_by_age, 1000);
    assert_eq!(stats.deleted_by_total_cap, 1000);
    assert_eq!(stats.deleted_by_entity_cap, 1994);
    assert_eq!(stats.deleted_total, 3994);
    assert_eq!(stats.remaining_rows, 6);
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM output_logs ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(ids, [2995, 2996, 2997, 2998, 2999, 3000]);
}

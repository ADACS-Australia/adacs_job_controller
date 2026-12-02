mod common;

use adacs_job_controller::db::migration::migrator::Migrator;
use common::make_db;
use sea_orm::DatabaseConnection;
use sea_orm::DbBackend;
use sea_orm_migration::prelude::*;

async fn run_migrations(db: &DatabaseConnection) {
    Migrator::up(db, None)
        .await
        .expect("Migrations should succeed");
}

async fn count_jobserver_tables(db: &DatabaseConnection, predicate: &str) -> i64 {
    let stmt = sea_orm::Statement::from_string(
        DbBackend::Sqlite,
        format!("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND {predicate}"),
    );
    let result = db.query_one(stmt).await.expect("Query should succeed");
    result
        .and_then(|r| r.try_get::<i64>("", "COUNT(*)").ok())
        .unwrap_or(0)
}

async fn count_indexes(db: &DatabaseConnection, predicate: &str) -> i64 {
    let stmt = sea_orm::Statement::from_string(
        DbBackend::Sqlite,
        format!("SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND {predicate}"),
    );
    let result = db.query_one(stmt).await.expect("Query should succeed");
    result
        .and_then(|r| r.try_get::<i64>("", "COUNT(*)").ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn test_all_migrations_up() {
    let db = make_db().await;

    run_migrations(&db).await;

    let expected_tables = [
        "jobserver_job",
        "jobserver_jobhistory",
        "jobserver_filedownload",
        "jobserver_filelistcache",
        "jobserver_clusterjob",
        "jobserver_clusterjobstatus",
        "jobserver_bundlejob",
        "jobserver_clusteruuid",
    ];

    for table_name in &expected_tables {
        let count = count_jobserver_tables(&db, &format!("name='{table_name}'")).await;
        assert_eq!(
            count, 1,
            "Table '{table_name}' should exist exactly once after migration",
        );
    }
}

#[tokio::test]
async fn test_migrations_idempotent() {
    let db = make_db().await;

    run_migrations(&db).await;
    run_migrations(&db).await;
}

#[tokio::test]
async fn test_secondary_indexes_created_and_dropped() {
    let db = make_db().await;

    run_migrations(&db).await;

    let expected_indexes = [
        "idx_jobserver_jobhistory_job_id",
        "idx_jobserver_jobhistory_timestamp",
        "idx_jobserver_jobhistory_what",
        "idx_jobserver_jobhistory_state",
        "idx_jobserver_clusterjob_job_id",
        "idx_jobserver_clusterjob_cluster",
        "idx_jobserver_clusterjob_scheduler_id",
        "idx_jobserver_clusterjobstatus_job_id",
        "idx_jobserver_clusterjobstatus_state",
        "idx_jobserver_bundlejob_cluster",
        "idx_jobserver_bundlejob_bundle_hash",
        "idx_jobserver_filedownload_uuid",
        "idx_jobserver_filedownload_timestamp",
        "idx_jobserver_clusteruuid_uuid",
        "idx_jobserver_clusteruuid_timestamp",
        "idx_jobserver_filelistcache_job_id",
    ];

    for index_name in &expected_indexes {
        let count = count_indexes(&db, &format!("name='{index_name}'")).await;
        assert_eq!(
            count, 1,
            "Index '{index_name}' should exist exactly once after migration",
        );
    }

    Migrator::down(&db, None)
        .await
        .expect("Rollback should succeed");

    for index_name in &expected_indexes {
        let count = count_indexes(&db, &format!("name='{index_name}'")).await;
        assert_eq!(
            count, 0,
            "Index '{index_name}' should be removed after rollback",
        );
    }
}

#[tokio::test]
async fn test_migrations_down() {
    let db = make_db().await;

    run_migrations(&db).await;
    Migrator::down(&db, None)
        .await
        .expect("Rollback should succeed");

    let count = count_jobserver_tables(&db, "name LIKE 'jobserver_%'").await;
    assert_eq!(
        count, 0,
        "No jobserver tables should remain after full rollback"
    );
}

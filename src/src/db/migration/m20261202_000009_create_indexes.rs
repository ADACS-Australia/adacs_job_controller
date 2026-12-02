use sea_orm_migration::prelude::*;

/// Migration to restore the secondary indexes declared by the legacy Django
/// schema but dropped when the tables were recreated from `SeaORM` entities.
#[derive(DeriveMigrationName)]
pub struct Migration;

/// `(index name, table, column)` triples for every index this migration owns.
const INDEXES: &[(&str, &str, &str)] = &[
    (
        "idx_jobserver_jobhistory_job_id",
        "jobserver_jobhistory",
        "job_id",
    ),
    (
        "idx_jobserver_jobhistory_timestamp",
        "jobserver_jobhistory",
        "timestamp",
    ),
    (
        "idx_jobserver_jobhistory_what",
        "jobserver_jobhistory",
        "what",
    ),
    (
        "idx_jobserver_jobhistory_state",
        "jobserver_jobhistory",
        "state",
    ),
    (
        "idx_jobserver_clusterjob_job_id",
        "jobserver_clusterjob",
        "job_id",
    ),
    (
        "idx_jobserver_clusterjob_cluster",
        "jobserver_clusterjob",
        "cluster",
    ),
    (
        "idx_jobserver_clusterjob_scheduler_id",
        "jobserver_clusterjob",
        "scheduler_id",
    ),
    (
        "idx_jobserver_clusterjobstatus_job_id",
        "jobserver_clusterjobstatus",
        "job_id",
    ),
    (
        "idx_jobserver_clusterjobstatus_state",
        "jobserver_clusterjobstatus",
        "state",
    ),
    (
        "idx_jobserver_bundlejob_cluster",
        "jobserver_bundlejob",
        "cluster",
    ),
    (
        "idx_jobserver_bundlejob_bundle_hash",
        "jobserver_bundlejob",
        "bundle_hash",
    ),
    (
        "idx_jobserver_filedownload_uuid",
        "jobserver_filedownload",
        "uuid",
    ),
    (
        "idx_jobserver_filedownload_timestamp",
        "jobserver_filedownload",
        "timestamp",
    ),
    (
        "idx_jobserver_clusteruuid_uuid",
        "jobserver_clusteruuid",
        "uuid",
    ),
    (
        "idx_jobserver_clusteruuid_timestamp",
        "jobserver_clusteruuid",
        "timestamp",
    ),
    (
        "idx_jobserver_filelistcache_job_id",
        "jobserver_filelistcache",
        "job_id",
    ),
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (name, table, column) in INDEXES {
            manager
                .create_index(
                    Index::create()
                        .name(*name)
                        .table(Alias::new(*table))
                        .col(Alias::new(*column))
                        .if_not_exists()
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (name, table, _) in INDEXES {
            manager
                .drop_index(
                    Index::drop()
                        .name(*name)
                        .table(Alias::new(*table))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

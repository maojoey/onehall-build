//! Schema migrations. Names are kept from 0.40.x where a migration was moved,
//! so the list stays in name order (checked by a test).
use sea_orm_migration::prelude::*;

pub mod hall;
mod m20261020_000000_host_tables;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20261020_000000_host_tables::Migration),
            Box::new(hall::member::Migration),
            Box::new(hall::member_project::Migration),
            Box::new(hall::execution_snapshot::Migration),
            // 0.40.x `onehall_m20261025_000001_upstream040` was an empty marker
            // for Codeg backups; it is not carried over.
            Box::new(hall::team_ledger::Migration),
            Box::new(hall::team_queue::Migration),
            Box::new(hall::team_runtime::Migration),
            Box::new(hall::team_mailbox::Migration),
            Box::new(hall::team_exit_evidence::Migration),
            Box::new(hall::team_launch_review::Migration),
            Box::new(hall::team_task_issue::Migration),
            Box::new(hall::branches::Migration),
            Box::new(hall::branch_dispatch::Migration),
            Box::new(hall::branch_inbox::Migration),
            Box::new(hall::branch_trust::Migration),
            Box::new(hall::branch_task_binding::Migration),
            Box::new(hall::branch_dispatch_link::Migration),
            Box::new(hall::start_recovery::Migration),
            Box::new(hall::exchange_core::Migration),
            Box::new(hall::exchange_protocol::Migration),
            Box::new(hall::branch_grant::Migration),
            Box::new(hall::branch_pull::Migration),
            Box::new(hall::pull_turn::Migration),
            Box::new(hall::peer_dispatch::Migration),
            Box::new(hall::grant_read_owner::Migration),
            Box::new(hall::cross::Migration),
            Box::new(hall::cross_ids::Migration),
            Box::new(hall::transfer::Migration),
            Box::new(hall::dispatch_origin::Migration),
        ]
    }
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::MigratorTrait;

    use super::Migrator;

    /// A new migration must sort after every released one.
    #[test]
    fn migrations_are_listed_in_name_order() {
        let names: Vec<String> = Migrator::migrations()
            .iter()
            .map(|m| m.name().to_string())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
    }

    /// Grants made under P4 were keyed by hall name; the migration keys them
    /// by id where the hall is known and keeps the name where it is not.
    #[tokio::test]
    async fn name_keyed_grants_are_converted_to_hall_ids() {
        use sea_orm::{ConnectOptions, ConnectionTrait, Database, DbBackend, Statement};
        let mut opts = ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1).min_connections(1).sqlx_logging(false);
        let conn = Database::connect(opts).await.unwrap();
        let before_ids = Migrator::migrations().iter().position(|m| m.name() == "onehall_m20261202_000001_cross_ids").unwrap() as u32;
        Migrator::up(&conn, Some(before_ids)).await.unwrap();
        for s in [
            "INSERT INTO hall_cross_peer(hall_id,name,credential_hash,enabled,created_at) VALUES('id-br2','br2','x',1,'t')",
            "INSERT INTO hall_cross_grant(grant_id,origin_hall,origin_member,enabled,revision,created_at,updated_at) VALUES('g1','br2','*',1,3,'t','t')",
            "INSERT INTO hall_cross_grant(grant_id,origin_hall,origin_member,enabled,revision,created_at,updated_at) VALUES('g2','hq','alice',0,2,'t','t')",
        ] {
            conn.execute_unprepared(s).await.unwrap();
        }
        Migrator::up(&conn, None).await.unwrap();
        let rows = conn
            .query_all(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT grant_id,hall_key,origin_hall,tier,enabled,revision FROM hall_cross_grant ORDER BY grant_id".to_owned(),
            ))
            .await
            .unwrap();
        let get = |i: usize, c: &str| rows[i].try_get::<String>("", c).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((get(0, "hall_key"), get(0, "origin_hall"), get(0, "tier")), ("id-br2".into(), "br2".into(), "all".into()));
        assert_eq!(rows[0].try_get::<i64>("", "revision").unwrap(), 3);
        // The headquarters is not a registered peer here: its id is not known yet.
        assert_eq!(get(1, "hall_key"), "name:hq");
        assert_eq!(rows[1].try_get::<i64>("", "enabled").unwrap(), 0);
    }
}

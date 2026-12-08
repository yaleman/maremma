use sea_orm_migration::prelude::*;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(super::migrations::m20240802_create_host_table::Migration),
            Box::new(super::migrations::m20240802_create_host_group_table::Migration),
            Box::new(super::migrations::m20240802_create_host_group_members_table::Migration),
            Box::new(super::migrations::m20240802_create_service_table::Migration),
            Box::new(super::migrations::m20240802_create_service_check_table::Migration),
            Box::new(super::migrations::m20240807_create_service_check_hstory_table::Migration),
            Box::new(super::migrations::m20240810_create_user_table::Migration),
            Box::new(super::migrations::m20240822_create_session_table::Migration),
            Box::new(super::migrations::m20240825_create_service_group_link_table::Migration),
            Box::new(super::migrations::m20240825_drop_service_host_groups::Migration),
            Box::new(super::migrations::m20240827_add_host_config_column::Migration),
            Box::new(super::migrations::m20240827_add_fk_host_group_members::Migration),
            Box::new(super::migrations::m20241202_add_sch_index::Migration),
            Box::new(super::migrations::m20260804_create_api_token_table::Migration),
            Box::new(super::migrations::m20261209_add_monitoring_flags::Migration),
        ]
    }
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::MigratorTrait;

    #[tokio::test]
    async fn test_migrator() {
        let db = crate::db::test_connect()
            .await
            .expect("Failed to connect to test DB");

        super::Migrator::up(&db, None)
            .await
            .expect("Failed to run migrations");
    }

    #[tokio::test]
    async fn monitoring_flags_upgrade_existing_rows_without_changing_checks() {
        use crate::db::entities::{host, service, service_check};
        use sea_orm::EntityTrait;

        let (db, _) = crate::db::tests::test_setup().await.expect("setup");
        let db = db.as_ref();
        let check = service_check::Entity::find()
            .one(db)
            .await
            .expect("query")
            .expect("check");
        super::Migrator::down(db, Some(1))
            .await
            .expect("previous schema");
        super::Migrator::up(db, None).await.expect("upgrade");
        let host = host::Entity::find_by_id(check.host_id)
            .one(db)
            .await
            .expect("query")
            .expect("host");
        let service = service::Entity::find_by_id(check.service_id)
            .one(db)
            .await
            .expect("query")
            .expect("service");
        assert!(!host.disabled && !host.acknowledged && !service.disabled && !service.acknowledged);
        assert_eq!(
            service_check::Entity::find_by_id(check.id)
                .one(db)
                .await
                .expect("query"),
            Some(check)
        );
    }
}

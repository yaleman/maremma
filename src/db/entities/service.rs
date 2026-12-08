use sea_orm::entity::prelude::*;
use sea_orm::Set;
use sea_orm::TryIntoModel;

use crate::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "service")]
/// Service database model
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false, name = "id")]
    pub id: Uuid,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A list of host group names
    pub service_type: ServiceType,
    pub cron_schedule: String,
    pub extra_config: Json,
    pub disabled: bool,
    pub acknowledged: bool,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::host_group::Entity")]
    HostGroup,

    #[sea_orm(has_many = "super::service_check::Entity")]
    ServiceCheck,
}

impl Related<super::host::Entity> for Entity {
    fn to() -> RelationDef {
        super::service_check::Relation::Host.def().rev()
    }

    fn via() -> Option<RelationDef> {
        Some(super::service_check::Relation::Service.def())
    }
}

impl Related<super::host_group::Entity> for Entity {
    fn to() -> RelationDef {
        super::host_group::Relation::Service.def().rev()
    }

    fn via() -> Option<RelationDef> {
        Some(super::host_group::Relation::Service.def())
    }
}

impl Related<super::service_check::Entity> for Entity {
    fn to() -> RelationDef {
        super::service_check::Relation::Service.def().rev()
    }
}

impl ActiveModelBehavior for ActiveModel {}

impl Model {
    pub(crate) async fn update_monitoring_flags(
        db: &DatabaseConnection,
        id: Uuid,
        disabled: Option<bool>,
        acknowledged: Option<bool>,
    ) -> Result<Self, MaremmaError> {
        if disabled.is_none() && acknowledged.is_none() {
            return Err(MaremmaError::InvalidInput(
                "Set disabled or acknowledged".to_string(),
            ));
        }
        let mut model = Entity::find_by_id(id)
            .one(db)
            .await?
            .ok_or(MaremmaError::ServiceNotFound(id))?
            .into_active_model();
        if let Some(disabled) = disabled {
            model.disabled.set_if_not_equals(disabled);
        }
        if let Some(acknowledged) = acknowledged {
            model.acknowledged.set_if_not_equals(acknowledged);
        }
        if model.is_changed() {
            Ok(model.update(db).await?)
        } else {
            Ok(model.try_into_model()?)
        }
    }
}

#[async_trait]
impl MaremmaEntity for Model {
    #[instrument(level = "debug", skip(_db))]
    async fn find_by_name<C>(name: &str, _db: &C) -> Result<Option<Model>, MaremmaError>
    where
        C: ConnectionTrait + Sync,
    {
        Entity::find()
            .filter(Column::Name.eq(name))
            .one(_db)
            .await
            .map_err(Into::into)
    }

    #[instrument(level = "debug", skip_all)]
    async fn update_db_from_config<C>(db: &C, config: SendableConfig) -> Result<(), MaremmaError>
    where
        C: ConnectionTrait + Sync,
    {
        for (service_name, service) in &config.read().await.services {
            let extra_config: Json = serde_json::to_value(service.extra_config.clone())
                .inspect_err(|err| {
                    error!(
                        "Failed to convert extra_config into JSON for {} error={:?}",
                        service_name, err
                    )
                })?;
            let service_id = service.id;
            let description = service.description.clone();
            let service_type = service.service_type.clone();
            let cron_schedule = service.cron_schedule.to_string();

            debug!("Looking for {}", service_name);
            // check if we have one and add it if not
            match Entity::find()
                .filter(Column::Name.eq(service_name))
                .one(db)
                .await
            {
                Ok(Some(res)) => {
                    debug!("found it!");
                    let mut res = res.into_active_model();
                    res.name.set_if_not_equals(service_name.clone());
                    res.description.set_if_not_equals(description.clone());
                    res.service_type.set_if_not_equals(service_type.clone());
                    res.cron_schedule.set_if_not_equals(cron_schedule.clone());
                    res.extra_config.set_if_not_equals(extra_config.clone());
                    if let Some(disabled) = service.disabled {
                        res.disabled.set_if_not_equals(disabled);
                    }
                    if let Some(acknowledged) = service.acknowledged {
                        res.acknowledged.set_if_not_equals(acknowledged);
                    }

                    if res.is_changed() {
                        debug!("Updating service with {:?}", res);
                        res.update(db).await?
                    } else {
                        debug!("try into model");
                        res.try_into_model().inspect_err(|err| {
                            error!("Failed to convert {:?} to model: {:?}", service_name, err)
                        })?
                    }
                }
                Ok(None) => {
                    debug!("Didn't find service name='{}' will create it", service_name);
                    let am = ActiveModel {
                        id: Set(service_id),
                        name: Set(service_name.clone()),
                        description: Set(description.clone()),
                        service_type: Set(service_type.clone()),
                        cron_schedule: Set(cron_schedule.clone()),
                        extra_config: Set(extra_config.clone()),
                        disabled: Set(service.disabled.unwrap_or_default()),
                        acknowledged: Set(service.acknowledged.unwrap_or_default()),
                    };

                    #[cfg(any(test, debug_assertions))]
                    debug!("about to update this: {:?}", am);

                    debug!("Creating service: {:?}", am);
                    Entity::insert(am).exec_with_returning(db).await?
                }

                Err(err) => return Err(err.into()),
            };
        }

        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn test_service() -> Model {
    Model {
        id: Uuid::new_v4(),
        disabled: false,
        acknowledged: false,
        name: "Test Service".to_string(),
        description: Some("Test Service Description".to_string()),
        service_type: crate::prelude::ServiceType::Cli,
        cron_schedule: "* * * * *".to_string(),
        extra_config: serde_json::json!({ "url": "http://localhost:8080" }),
    }
}

#[cfg(test)]
mod tests {

    use std::collections::HashMap;
    use std::sync::Arc;

    use crate::config::Configuration;
    use crate::db::entities::service_check;
    use crate::db::tests::test_setup;
    use crate::db::{MaremmaEntity, Service, ServiceType};

    use super::*;
    use sea_orm::ModelTrait;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use serde_json::{json, Value};
    use tokio::sync::RwLock;
    use tracing::info;
    use uuid::Uuid;

    #[tokio::test]
    async fn test_service_entity() {
        let (db, _config) = test_setup().await.expect("Failed to start test harness");

        let service = test_service();
        info!("saving service... {:?}", &service);
        let am = service.clone().into_active_model();
        super::Entity::insert(am)
            .exec(db.as_ref())
            .await
            .expect("Failed to insert service");

        let service = super::Entity::find()
            .filter(super::Column::Id.eq(service.id))
            .one(db.as_ref())
            .await
            .expect("Failed to query db")
            .expect("Couldn't find service");
        info!("found it: {:?}", service);

        super::Entity::delete_by_id(service.id)
            .exec(db.as_ref())
            .await
            .expect("Failed to delete service");

        assert!(super::Entity::find()
            .filter(super::Column::Id.eq("test_service".to_string()))
            .one(db.as_ref())
            .await
            .expect("Failed to query db")
            .is_none());
    }

    #[tokio::test]
    async fn kubernetes_service_type_round_trips_through_database() {
        let (db, _config) = test_setup().await.expect("Failed to start test harness");
        let service = Model {
            id: Uuid::new_v4(),
            disabled: false,
            acknowledged: false,
            name: "Kubernetes API".to_string(),
            description: Some("Kubernetes API".to_string()),
            service_type: ServiceType::Kubernetes,
            cron_schedule: "*/10 * * * *".to_string(),
            extra_config: json!({"check": "api_available", "jitter": 30}),
        };

        Entity::insert(service.clone().into_active_model())
            .exec(db.as_ref())
            .await
            .expect("Failed to insert Kubernetes service");
        let stored = Entity::find_by_id(service.id)
            .one(db.as_ref())
            .await
            .expect("Failed to query Kubernetes service")
            .expect("Kubernetes service was not stored");

        assert_eq!(stored.service_type, ServiceType::Kubernetes);
        assert_eq!(stored.extra_config["check"], "api_available");
    }

    #[tokio::test]
    async fn test_service_update_db_from_config() {
        let (db, _config) = test_setup().await.expect("Failed to start test harness");

        let service = super::Entity::find()
            .filter(super::Column::Name.eq("local_lslah".to_string()))
            .one(db.as_ref())
            .await
            .expect("Failed to query db")
            .expect("Couldn't find local_lslah");
        info!("found it: {:?}", service);
    }

    #[tokio::test]
    /// Test running config update twice with a service that changes, to ensure it changes.
    async fn test_config_updates() {
        let (db, _config) = test_setup().await.expect("Failed to start test harness");

        let service = super::Entity::find()
            .filter(super::Column::Name.eq("local_lslah".to_string()))
            .one(db.as_ref())
            .await
            .expect("Failed to query db")
            .expect("Couldn't find local_lslah");
        info!("found it: {:?}", service);

        let mut config = Configuration::load_test_config_bare().await;
        let extra_config: HashMap<String, Value> = HashMap::from_iter([
            ("command_line".to_string(), json!("echo updated")),
            ("run_in_shell".to_string(), json!(true)),
        ]);

        config.services.insert(
            "local_lslah".to_string(),
            Service::new(
                service.id,
                Some(service.name.clone()),
                Some("New Description".to_string()),
                vec!["local_lslah".to_string()],
                ServiceType::Cli,
                std::str::FromStr::from_str("*/15 * * * *").expect("couldn't parse cron schedule"),
                extra_config.clone(),
            ),
        );

        super::Model::update_db_from_config(db.as_ref(), Arc::new(RwLock::new(config)))
            .await
            .expect("Failed to update db from config");

        let service = super::Entity::find()
            .filter(super::Column::Name.eq("local_lslah".to_string()))
            .one(db.as_ref())
            .await
            .expect("Failed to query db")
            .expect("Couldn't find local_lslah");
        info!("found it: {:?}", service);
        assert_eq!(service.description, Some("New Description".to_string()));
        assert_eq!(service.service_type, ServiceType::Cli);
        assert_eq!(service.cron_schedule, "*/15 * * * *");
        assert_eq!(service.extra_config, json!(extra_config));
    }

    #[tokio::test]
    async fn test_find_with_linked() {
        let (db, _config) = test_setup().await.expect("Failed to start test harness");

        let (service, groups) = super::Entity::find()
            .find_with_linked(crate::db::entities::service_group_link::ServiceToGroups)
            .all(db.as_ref())
            .await
            .expect("Failed to run query looking for a service with host groups")
            .into_iter()
            .next()
            .expect("Uh...");

        dbg!(service);
        dbg!(groups);
    }
    #[tokio::test]
    async fn test_find_related_service_to_service_check() {
        let (db, _config) = test_setup().await.expect("Failed to start test harness");

        let service = super::Entity::find()
            .one(db.as_ref())
            .await
            .expect("Failed to select service")
            .expect("Failed to find service");

        let service_checks = service
            .find_related(service_check::Entity)
            .all(db.as_ref())
            .await
            .expect("Failed to search for service_checks");

        dbg!(service);
        dbg!(service_checks);
    }

    #[tokio::test]
    async fn test_failing_update_db_from_config_service() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        let db = MockDatabase::new(DatabaseBackend::Sqlite)
            .append_query_results([[super::Model {
                id: Uuid::new_v4(),
                disabled: false,
                acknowledged: false,
                name: "test service".to_string(),
                description: None,
                service_type: ServiceType::Cli,
                cron_schedule: "@hourly".to_string(),
                extra_config: json!({}),
            }]])
            .into_connection();

        let res =
            super::Model::update_db_from_config(&db, Configuration::load_test_config().await).await;

        dbg!(&res);
        assert!(res.is_err());
    }
}

//! Service-related views

use super::index::SortQueries;
use super::prelude::*;
use crate::constants::{SESSION_CSRF_SCOPE, SESSION_CSRF_TOKEN};
use crate::errors::MaremmaError;
use crate::web::views::csrf::{
    check_csrf_token, consume_csrf_token, issue_csrf_token, service_scope, CsrfTokenForm,
    MonitoringFlagsForm,
};
use askama_web::WebTemplate;
use axum::Form;
use entities::service_check::FullServiceCheck;
use sea_orm::{
    ColumnTrait, EntityTrait, FromQueryResult, ModelTrait, QueryFilter, QueryOrder, QuerySelect,
    TransactionTrait,
};
use uuid::Uuid;

#[derive(Template, Debug, WebTemplate)]
#[template(path = "service.html")]
pub(crate) struct ServiceTemplate {
    title: String,
    username: Option<String>,
    service: entities::service::Model,
    service_checks: Vec<FullServiceCheck>,
    base_config: String,
    csrf_token: String,
    csrf_scope: String,
}

/// Host view
pub(crate) async fn service(
    Path(service_id): Path<Uuid>,
    State(state): State<WebState>,
    Query(_queries): Query<SortQueries>,
    session: Session,
    claims: Option<OidcClaims<EmptyAdditionalClaims>>,
) -> Result<ServiceTemplate, MaremmaError> {
    let user = check_login(claims)?;

    let db_lock = state.db();

    let service = match entities::service::Entity::find_by_id(service_id)
        .one(db_lock)
        .await
        .map_err(MaremmaError::from)?
    {
        Some(host) => host,
        None => return Err(MaremmaError::ServiceNotFound(service_id)),
    };

    let base_config = serde_json::to_string_pretty(
        &crate::services::Service::try_from_service_model(&service, db_lock).await?,
    )?;
    let mut service_checks = FullServiceCheck::get_by_service_id(service_id, db_lock).await?;
    sort_disabled_checks_last(&mut service_checks);
    let csrf_scope = service_scope(service.id);
    let csrf_token = issue_csrf_token(&session, &csrf_scope).await?;

    Ok(ServiceTemplate {
        title: service.name.clone(),
        service,
        service_checks,
        base_config,
        csrf_token,
        csrf_scope,
        username: Some(user.username()),
    })
}

pub(crate) async fn service_delete(
    Path(service_id): Path<Uuid>,
    State(state): State<WebState>,
    session: Session,
    claims: Option<OidcClaims<EmptyAdditionalClaims>>,
    Form(form): Form<CsrfTokenForm>,
) -> Result<Redirect, MaremmaError> {
    check_login(claims)?;
    let scope = service_scope(service_id);
    let allowed_scopes = [scope.as_str()];
    check_csrf_token(
        &form.csrf_token,
        &form.csrf_scope,
        &allowed_scopes,
        &session,
    )
    .await?;

    let db_tx = state.db().begin().await.map_err(MaremmaError::from)?;
    let service = entities::service::Entity::find_by_id(service_id)
        .one(&db_tx)
        .await
        .map_err(MaremmaError::from)?
        .ok_or(MaremmaError::ServiceNotFound(service_id))?;

    service.delete(&db_tx).await.map_err(MaremmaError::from)?;
    db_tx.commit().await.map_err(MaremmaError::from)?;
    consume_csrf_token(
        &form.csrf_token,
        &form.csrf_scope,
        &allowed_scopes,
        &session,
    )
    .await?;

    Ok(Redirect::to(Urls::Services.as_ref()))
}

pub(crate) async fn update_service_flags(
    Path(id): Path<Uuid>,
    State(state): State<WebState>,
    session: Session,
    claims: Option<OidcClaims<EmptyAdditionalClaims>>,
    Form(form): Form<MonitoringFlagsForm>,
) -> Result<Redirect, MaremmaError> {
    check_login(claims)?;
    let scope = service_scope(id);
    let allowed_scopes = [scope.as_str()];
    check_csrf_token(
        &form.csrf_token,
        &form.csrf_scope,
        &allowed_scopes,
        &session,
    )
    .await?;
    entities::service::Model::update_monitoring_flags(
        state.db(),
        id,
        form.disabled,
        form.acknowledged,
    )
    .await?;
    consume_csrf_token(
        &form.csrf_token,
        &form.csrf_scope,
        &allowed_scopes,
        &session,
    )
    .await?;
    Ok(Redirect::to(&format!("{}/{id}", Urls::Service)))
}

#[derive(Template, WebTemplate, Debug)]
#[template(path = "services.html")]
pub(crate) struct ServicesTemplate {
    title: String,
    username: Option<String>,
    services: Vec<ServiceListRow>,
    search_string: String,
    ord: Order,
}

#[derive(Debug, FromQueryResult)]
pub(crate) struct ServiceListRow {
    id: Uuid,
    name: String,
    check_count: i64,
    disabled: bool,
    acknowledged: bool,
}

#[derive(Deserialize, Debug)]
pub(crate) struct ServicesQuery {
    pub(crate) search: Option<String>,
    pub(crate) ord: Option<Order>,
}

pub(crate) async fn services(
    State(state): State<WebState>,
    Query(queries): Query<ServicesQuery>,
    claims: Option<OidcClaims<EmptyAdditionalClaims>>,
) -> Result<ServicesTemplate, MaremmaError> {
    let user = check_login(claims)?;

    let order = queries.ord.unwrap_or(Order::Asc);
    let search_string = queries.search.unwrap_or_default().trim().to_string();

    let mut services = entities::service::Entity::find()
        .select_only()
        .column(entities::service::Column::Id)
        .column(entities::service::Column::Name)
        .column(entities::service::Column::Disabled)
        .column(entities::service::Column::Acknowledged)
        .column_as(entities::service_check::Column::Id.count(), "check_count")
        .left_join(entities::service_check::Entity)
        .group_by(entities::service::Column::Id)
        .group_by(entities::service::Column::Name);
    if !search_string.is_empty() {
        services = services.filter(entities::service::Column::Name.contains(search_string.clone()));
    }

    let services = services
        .order_by_asc(entities::service::Column::Disabled)
        .order_by(entities::service::Column::Name, order.into())
        .into_model::<ServiceListRow>()
        .all(state.db())
        .await
        .map_err(MaremmaError::from)?;

    Ok(ServicesTemplate {
        title: "Services".to_string(),
        services,
        search_string,
        ord: order,
        username: Some(user.username()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::entities;
    use crate::errors::MaremmaError;
    use crate::prelude::ServiceType;
    use crate::web::views::csrf::{issue_csrf_token, service_scope, CsrfTokenForm};
    use crate::web::views::tools::test_user_claims;
    use crate::web::WebState;
    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use axum::Form;
    use sea_orm::{ActiveModelTrait, Set};

    async fn insert_service(state: &WebState, name: &str) -> entities::service::Model {
        entities::service::ActiveModel {
            disabled: Set(false),
            acknowledged: Set(false),
            id: Set(Uuid::new_v4()),
            name: Set(name.to_string()),
            description: Set(None),
            service_type: Set(ServiceType::Cli),
            cron_schedule: Set("* * * * *".to_string()),
            extra_config: Set(serde_json::json!({})),
        }
        .insert(state.db())
        .await
        .expect("Failed to insert test service")
    }

    #[tokio::test]
    async fn test_view_service_with_auth() {
        let state = WebState::test().await;

        let service = entities::service::Entity::find()
            .one(state.db())
            .await
            .expect("Failed to get service check")
            .expect("No service checks found");

        let res = super::service(
            Path(service.id),
            State(state.clone()),
            Query(SortQueries::default()),
            state.get_session(),
            Some(crate::web::views::tools::test_user_claims()),
        )
        .await
        .expect("Failed to auth!");

        let res = res.to_string();

        dbg!(&res);

        assert!(res.contains("Maremma"));
        assert!(res.contains("Service config"));
    }
    #[tokio::test]
    async fn test_view_service_without_auth() {
        let state = WebState::test().await;
        let service = entities::service::Entity::find()
            .one(state.db())
            .await
            .expect("Failed to get service check")
            .expect("No service checks found");

        let res = super::service(
            Path(service.id),
            State(state.clone()),
            Query(SortQueries::default()),
            state.get_session(),
            None,
        )
        .await;

        dbg!(&res);
        assert!(res.is_err());
        assert_eq!(res.into_response().status(), StatusCode::UNAUTHORIZED)
    }
    #[tokio::test]
    async fn test_view_missing_service_with_auth() {
        let state = WebState::test().await;

        let mut service_id = Uuid::new_v4();
        while entities::service::Entity::find_by_id(service_id)
            .one(state.db())
            .await
            .expect("Failed to search for service")
            .is_some()
        {
            service_id = Uuid::new_v4();
        }
        let res = super::service(
            Path(service_id),
            State(state.clone()),
            Query(SortQueries::default()),
            state.get_session(),
            Some(crate::web::views::tools::test_user_claims()),
        )
        .await;

        dbg!(&res);
        assert!(res.is_err());
        assert_eq!(res.into_response().status(), StatusCode::NOT_FOUND)
    }

    #[tokio::test]
    async fn test_view_services_with_auth() {
        use crate::web::test_setup;
        let _ = test_setup().await.expect("failed to setup test");
        let state = WebState::test().await;

        for ord in [
            None,
            Some(crate::web::views::prelude::Order::Asc),
            Some(crate::web::views::prelude::Order::Desc),
        ] {
            let res = super::services(
                State(state.clone()),
                Query(ServicesQuery {
                    search: Some("example".to_string()),
                    ord,
                }),
                Some(test_user_claims()),
            )
            .await;

            dbg!(&res);
            assert!(res.is_ok());

            let page = res.expect("Expected services template").to_string();
            assert!(page.contains("Services"));
            assert!(page.contains("Checks"));
        }
    }

    #[tokio::test]
    async fn test_view_services_search_filters_by_name() {
        let _ = crate::web::test_setup()
            .await
            .expect("failed to setup test");
        let state = WebState::test().await;
        let alpha_service = insert_service(&state, "service-filter-alpha").await;
        let _ = insert_service(&state, "service-filter-zulu").await;

        let res = super::services(
            State(state),
            Query(ServicesQuery {
                search: Some(" alpha ".to_string()),
                ord: None,
            }),
            Some(test_user_claims()),
        )
        .await
        .expect("Expected services response");

        assert_eq!(res.search_string, "alpha");
        assert_eq!(res.services.len(), 1);
        assert_eq!(res.services[0].id, alpha_service.id);
        assert_eq!(res.services[0].name, alpha_service.name);
        assert!(res.to_string().contains("value=\"alpha\""));
    }

    #[tokio::test]
    async fn test_view_services_shows_zero_check_count() {
        let _ = crate::web::test_setup()
            .await
            .expect("failed to setup test");
        let state = WebState::test().await;
        let service = insert_service(&state, "service-zero-checks").await;

        let res = super::services(
            State(state),
            Query(ServicesQuery {
                search: Some(service.name.clone()),
                ord: None,
            }),
            Some(test_user_claims()),
        )
        .await
        .expect("Expected services response");

        assert_eq!(res.services.len(), 1);
        assert_eq!(res.services[0].id, service.id);
        assert_eq!(res.services[0].check_count, 0);
        assert!(res.to_string().contains(">0</td>"));
    }

    #[tokio::test]
    async fn test_view_services_shows_existing_check_count() {
        let _ = crate::web::test_setup()
            .await
            .expect("failed to setup test");
        let state = WebState::test().await;

        let (service, checks) = entities::service::Entity::find()
            .find_with_related(entities::service_check::Entity)
            .all(state.db())
            .await
            .expect("Failed to load services with checks")
            .into_iter()
            .find(|(_, checks)| !checks.is_empty())
            .expect("Expected seeded service with checks");

        let res = super::services(
            State(state),
            Query(ServicesQuery {
                search: Some(service.name.clone()),
                ord: None,
            }),
            Some(test_user_claims()),
        )
        .await
        .expect("Expected services response");

        assert_eq!(res.services.len(), 1);
        assert_eq!(res.services[0].id, service.id);
        assert_eq!(res.services[0].check_count, checks.len() as i64);
        assert!(res.to_string().contains(&service.name));
    }

    #[tokio::test]
    async fn test_view_services_default_order_is_alphabetical() {
        let _ = crate::web::test_setup()
            .await
            .expect("failed to setup test");
        let state = WebState::test().await;
        let _ = insert_service(&state, "service-sort-zulu").await;
        let _ = insert_service(&state, "service-sort-alpha").await;

        let res = super::services(
            State(state),
            Query(ServicesQuery {
                search: Some("service-sort-".to_string()),
                ord: None,
            }),
            Some(test_user_claims()),
        )
        .await
        .expect("Expected services response");

        let names = res
            .services
            .into_iter()
            .map(|service| service.name)
            .collect::<Vec<String>>();
        assert_eq!(
            names,
            vec![
                "service-sort-alpha".to_string(),
                "service-sort-zulu".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn disabled_services_follow_enabled_services_in_both_directions() {
        let state = WebState::test().await;
        for (name, disabled) in [
            ("sort-disabled-alpha", false),
            ("sort-disabled-bravo", true),
            ("sort-disabled-charlie", false),
            ("sort-disabled-delta", true),
        ] {
            let service = insert_service(&state, name).await;
            if disabled {
                entities::service::Model::update_monitoring_flags(
                    state.db(),
                    service.id,
                    Some(true),
                    None,
                )
                .await
                .expect("Failed to disable service");
            }
        }

        for (order, expected) in [
            (Order::Asc, ["alpha", "charlie", "bravo", "delta"]),
            (Order::Desc, ["charlie", "alpha", "delta", "bravo"]),
        ] {
            let page = super::services(
                State(state.clone()),
                Query(ServicesQuery {
                    search: Some("sort-disabled-".to_string()),
                    ord: Some(order),
                }),
                Some(test_user_claims()),
            )
            .await
            .expect("Failed to load services");
            let names: Vec<_> = page
                .services
                .iter()
                .map(|service| service.name.trim_start_matches("sort-disabled-"))
                .collect();
            assert_eq!(names, expected);
        }
    }

    #[tokio::test]
    async fn test_view_services_blank_search_is_ignored() {
        let _ = crate::web::test_setup()
            .await
            .expect("failed to setup test");
        let state = WebState::test().await;
        let service = insert_service(&state, "service-blank-search").await;

        let res = super::services(
            State(state),
            Query(ServicesQuery {
                search: Some("   ".to_string()),
                ord: None,
            }),
            Some(test_user_claims()),
        )
        .await
        .expect("Expected services response");

        assert!(res
            .services
            .iter()
            .any(|row| row.id == service.id && row.name == service.name));
        assert!(res.search_string.is_empty());
        assert!(res.to_string().contains("name=\"search\""));
    }

    #[tokio::test]
    async fn test_service_delete_requires_valid_csrf() {
        let state = WebState::test().await;
        let session = state.get_session();
        let service = entities::service::Entity::find()
            .one(state.db())
            .await
            .expect("Failed to query service")
            .expect("No services found");

        let res = service_delete(
            Path(service.id),
            State(state.clone()),
            session.clone(),
            Some(test_user_claims()),
            Form(CsrfTokenForm {
                csrf_token: "wrong".to_string(),
                csrf_scope: service_scope(service.id),
            }),
        )
        .await;
        assert!(res.is_err());
        assert_eq!(
            res.expect_err("Expected csrf error"),
            MaremmaError::CsrfTokenMissing
        );

        let csrf_scope = service_scope(service.id);
        let csrf_token = issue_csrf_token(&session, &csrf_scope)
            .await
            .expect("Failed to issue CSRF token");
        let res = service_delete(
            Path(service.id),
            State(state.clone()),
            session.clone(),
            Some(test_user_claims()),
            Form(CsrfTokenForm {
                csrf_token: format!("{csrf_token}-wrong"),
                csrf_scope,
            }),
        )
        .await;
        assert!(res.is_err());
        assert_eq!(
            res.expect_err("Expected csrf mismatch"),
            MaremmaError::CsrfValidationFailed
        );
    }

    #[tokio::test]
    async fn test_service_delete_success() {
        let state = WebState::test().await;
        let session = state.get_session();
        let service = entities::service::Entity::find()
            .one(state.db())
            .await
            .expect("Failed to query service")
            .expect("No services found");

        let csrf_scope = service_scope(service.id);
        let csrf_token = issue_csrf_token(&session, &csrf_scope)
            .await
            .expect("Failed to issue CSRF token");
        let res = service_delete(
            Path(service.id),
            State(state.clone()),
            session.clone(),
            Some(test_user_claims()),
            Form(CsrfTokenForm {
                csrf_token,
                csrf_scope,
            }),
        )
        .await
        .expect("Failed to delete service");

        assert_eq!(res.into_response().status(), StatusCode::SEE_OTHER);
        assert!(entities::service::Entity::find_by_id(service.id)
            .one(state.db())
            .await
            .expect("Failed to reload service")
            .is_none());
    }
}

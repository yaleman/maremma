pub(crate) use crate::db::entities;
use crate::errors::MaremmaError;
pub(crate) use crate::services::ServiceStatus;
pub(crate) use crate::web::oidc::User;
pub(crate) use crate::web::urls::Urls;
pub(crate) use crate::web::WebState;

pub(crate) use askama::Template;
pub(crate) use askama_web::WebTemplate;
pub(crate) use axum::extract::{Path, Query, State};
pub(crate) use axum::http::StatusCode;
pub(crate) use axum::response::IntoResponse;
pub(crate) use axum::response::Redirect;
pub(crate) use axum_oidc::{EmptyAdditionalClaims, OidcClaims};
#[cfg(test)]
pub(crate) use chrono::{DateTime, Local};
use sea_orm::EnumIter;
pub(crate) use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel};
pub(crate) use serde::Deserialize;
use serde::Serialize;
use std::fmt::Display;
pub(crate) use std::sync::Arc;
pub(crate) use tower_sessions::Session;
pub(crate) use tracing::{debug, error, info, instrument, warn};
pub(crate) use uuid::Uuid;

#[derive(Default, Serialize, Deserialize, Debug, Copy, Clone, EnumIter)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Order {
    Asc,
    #[default]
    Desc,
}

impl Order {
    #[cfg(test)]
    pub(crate) fn iter_all_and_none() -> Vec<Option<Self>> {
        use sea_orm::Iterable;

        let mut v = Self::iter().map(Some).collect::<Vec<Option<Self>>>();
        v.push(None);
        v
    }
}

impl std::fmt::Display for Order {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Order::Asc => write!(f, "asc"),
            Order::Desc => write!(f, "desc"),
        }
    }
}

impl From<Order> for sea_orm::Order {
    fn from(value: Order) -> Self {
        match value {
            Order::Asc => sea_orm::Order::Asc,
            Order::Desc => sea_orm::Order::Desc,
        }
    }
}

#[derive(Default, Deserialize, Serialize, Debug, Copy, Clone, EnumIter, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OrderFields {
    #[default]
    LastUpdated,
    Host,
    Service,
    Status,
    Check,
    NextCheck,
}

impl Display for OrderFields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // this is so janky
        write!(
            f,
            "{}",
            serde_json::to_string(self)
                .map_err(|_| std::fmt::Error)?
                .replace("\"", "")
        )
    }
}

impl OrderFields {
    #[cfg(test)]
    pub(crate) fn iter_all_and_none() -> Vec<Option<Self>> {
        use sea_orm::Iterable;
        let mut v = Self::iter().map(Some).collect::<Vec<Option<Self>>>();
        v.push(None);
        v
    }
}

#[cfg(test)]
#[derive(Eq, PartialEq)]
/// used in Askama templates for displaying checks
pub struct Check {
    /// Used internally for sorting the checks
    pub ordervalue: String,
    pub host_id: Arc<String>,
    pub hostname: Arc<String>,
    pub name: String,
    pub status: String,
    pub last_updated: DateTime<Local>,
}

#[cfg(test)]
impl Ord for Check {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.ordervalue.cmp(&other.ordervalue)
    }
}

#[cfg(test)]
impl PartialOrd for Check {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

pub(crate) fn check_login(
    claims: Option<OidcClaims<EmptyAdditionalClaims>>,
) -> Result<User, MaremmaError> {
    match claims {
        Some(user) => Ok(User::from(user)),
        None => Err(MaremmaError::Unauthorized),
    }
}

pub(crate) fn sort_disabled_checks_last(checks: &mut [entities::service_check::FullServiceCheck]) {
    checks.sort_by_key(entities::service_check::FullServiceCheck::is_disabled);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_order_from() {
        assert_eq!(sea_orm::Order::Asc, Order::Asc.into());
        assert_eq!(sea_orm::Order::Desc, Order::Desc.into());
    }

    #[test]
    fn test_check_ord() {
        let check1 = Check {
            ordervalue: "1".to_string(),
            host_id: Arc::new("1".to_string()),
            hostname: Arc::new("host1".to_string()),
            name: "check1".to_string(),
            status: "OK".to_string(),
            last_updated: Local::now(),
        };
        let check2 = Check {
            ordervalue: "2".to_string(),
            host_id: Arc::new("2".to_string()),
            hostname: Arc::new("host2".to_string()),
            name: "check2".to_string(),
            status: "OK".to_string(),
            last_updated: Local::now(),
        };
        assert_eq!(check1.cmp(&check2), std::cmp::Ordering::Less);
        assert_eq!(check1.partial_cmp(&check2), Some(std::cmp::Ordering::Less));
    }

    #[test]
    fn disabled_checks_follow_enabled_checks_in_both_directions() {
        use crate::db::entities::service_check::FullServiceCheck;

        let make_check =
            |name: &str, host_disabled: bool, service_disabled: bool, status| FullServiceCheck {
                id: Uuid::new_v4(),
                service_name: name.to_string(),
                service_type: crate::services::ServiceType::Cli,
                service_id: Uuid::new_v4(),
                host_id: Uuid::new_v4(),
                host_name: name.to_string(),
                host_disabled,
                service_disabled,
                host_acknowledged: false,
                service_acknowledged: false,
                last_check: chrono::Utc::now(),
                next_check: chrono::Utc::now(),
                status,
            };
        let checks = [
            make_check("alpha", false, false, ServiceStatus::Ok),
            make_check("bravo", true, false, ServiceStatus::Ok),
            make_check("charlie", false, false, ServiceStatus::Ok),
            make_check("delta", false, true, ServiceStatus::Ok),
            make_check("echo", false, false, ServiceStatus::Disabled),
        ];

        for descending in [false, true] {
            let mut sorted = checks.to_vec();
            sorted.sort_by(|a, b| a.service_name.cmp(&b.service_name));
            if descending {
                sorted.reverse();
            }
            sort_disabled_checks_last(&mut sorted);
            let names: Vec<_> = sorted
                .iter()
                .map(|check| check.service_name.as_str())
                .collect();
            assert_eq!(
                names,
                if descending {
                    ["charlie", "alpha", "echo", "delta", "bravo"]
                } else {
                    ["alpha", "charlie", "bravo", "delta", "echo"]
                }
            );
        }
    }
}

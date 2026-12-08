//! Service check implementations
//!
//! If you're looking to configure them:
//!
//! - [cli::CliService]
//! - [http::HttpService]
//! - [tls::TlsService]
//! - [ping::PingService]
//! - [kubernetes::KubernetesService]
//! - [otel_collector::OtelCollectorService]

pub mod cli;
pub mod http;
pub mod kubernetes;
pub mod oneshot;
pub mod otel_collector;
pub mod ping;
mod prelude;
pub mod ssh;
pub mod tls;

use crate::check_loop::CheckResult;
use crate::db::entities::{self, host};
use crate::prelude::*;
use std::ffi::OsString;
use std::fmt::{self, Debug, Display, Formatter};
use std::path::PathBuf;
use std::str::FromStr;

use clap::ValueEnum;
use sea_orm::{sea_query, DeriveActiveEnum, EnumIter, Iden};
use serde::de::DeserializeOwned;
use serde_json::Map;
use utoipa::ToSchema;

use crate::errors::MaremmaError;

#[derive(Clone, Debug, Default)]
/// Global settings supplied when a service check is executed.
pub struct CheckExecutionContext {
    mib_include_paths: Vec<PathBuf>,
}

impl CheckExecutionContext {
    /// Build an execution context from configured MIB include paths.
    pub fn new(mib_include_paths: Vec<PathBuf>) -> Self {
        Self { mib_include_paths }
    }

    /// Validate configured paths and their `MIBDIRS` representation.
    pub fn validate(&self) -> Result<(), MaremmaError> {
        for path in &self.mib_include_paths {
            if !path.exists() {
                return Err(MaremmaError::Configuration(format!(
                    "MIB include path does not exist: {}",
                    path.display()
                )));
            }
            if !path.is_dir() {
                return Err(MaremmaError::Configuration(format!(
                    "MIB include path is not a directory: {}",
                    path.display()
                )));
            }
        }

        self.mibdirs().map(|_| ())
    }

    /// Return the Net-SNMP `MIBDIRS` value, if include paths are configured.
    pub fn mibdirs(&self) -> Result<Option<OsString>, MaremmaError> {
        if self.mib_include_paths.is_empty() {
            return Ok(None);
        }

        let joined = std::env::join_paths(&self.mib_include_paths).map_err(|error| {
            MaremmaError::Configuration(format!("Failed to join MIB include paths: {error}"))
        })?;
        let mut value = OsString::from("+");
        value.push(joined);
        Ok(Some(value))
    }
}

impl From<&Configuration> for CheckExecutionContext {
    fn from(configuration: &Configuration) -> Self {
        Self::new(configuration.mib_include_paths.clone())
    }
}

#[derive(
    Default,
    Deserialize,
    Debug,
    Serialize,
    PartialEq,
    Eq,
    Copy,
    Clone,
    DeriveActiveEnum,
    EnumIter,
    Iden,
    ToSchema,
)]
#[serde(rename_all = "lowercase")]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
/// The result of a service check
#[allow(missing_docs)]
pub enum ServiceStatus {
    #[sea_orm(string_value = "ok")]
    Ok,
    #[sea_orm(string_value = "pending")]
    #[default]
    Pending,
    #[sea_orm(string_value = "critical")]
    Critical,
    #[sea_orm(string_value = "checking")]
    Checking,
    #[sea_orm(string_value = "warning")]
    Warning,
    #[sea_orm(string_value = "error")]
    Error,
    #[sea_orm(string_value = "unknown")]
    Unknown,
    /// Run this as soon as possible
    #[sea_orm(string_value = "urgent")]
    Urgent,
    #[sea_orm(string_value = "disabled")]
    Disabled,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
/// The standard exit states returned by monitoring plugins.
pub enum MonitoringPluginExit {
    /// Exit code 0.
    Ok,
    /// Exit code 1.
    Warning,
    /// Exit code 2.
    Critical,
    /// Exit code 3.
    Unknown,
    /// The process exited with a non-standard code or was terminated by a signal.
    Error(Option<i32>),
}

impl From<Option<i32>> for MonitoringPluginExit {
    fn from(value: Option<i32>) -> Self {
        match value {
            Some(0) => Self::Ok,
            Some(1) => Self::Warning,
            Some(2) => Self::Critical,
            Some(3) => Self::Unknown,
            value => Self::Error(value),
        }
    }
}

impl From<MonitoringPluginExit> for ServiceStatus {
    fn from(value: MonitoringPluginExit) -> Self {
        match value {
            MonitoringPluginExit::Ok => Self::Ok,
            MonitoringPluginExit::Warning => Self::Warning,
            MonitoringPluginExit::Critical => Self::Critical,
            MonitoringPluginExit::Unknown => Self::Unknown,
            MonitoringPluginExit::Error(_) => Self::Error,
        }
    }
}

impl From<ServiceStatus> for i8 {
    fn from(value: ServiceStatus) -> i8 {
        match value {
            ServiceStatus::Critical => 127,
            ServiceStatus::Error => 96,
            ServiceStatus::Urgent => 64,
            ServiceStatus::Checking => 48,
            ServiceStatus::Warning => 32,
            ServiceStatus::Ok => 16,
            ServiceStatus::Pending => -8,
            ServiceStatus::Disabled => -16,
            ServiceStatus::Unknown => -128,
        }
    }
}

impl Ord for ServiceStatus {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        i8::from(*self).cmp(&i8::from(*other))
    }
}

impl PartialOrd for ServiceStatus {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Display for ServiceStatus {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(
            f,
            "{}",
            format!("{self:?}")
                .split(':')
                .next_back()
                .unwrap_or(format!("{self:?}").as_str()) // should never trigger this
        )
    }
}

impl ServiceStatus {
    /// Tailwind-safe badge classes for status indicators.
    pub fn tailwind_badge_classes(self) -> &'static str {
        match self {
            ServiceStatus::Ok => "app-badge app-badge-success",
            ServiceStatus::Critical | ServiceStatus::Error => "app-badge app-badge-danger",
            ServiceStatus::Checking | ServiceStatus::Warning => "app-badge app-badge-warning",
            ServiceStatus::Pending | ServiceStatus::Disabled | ServiceStatus::Unknown => {
                "app-badge app-badge-muted"
            }
            ServiceStatus::Urgent => "app-badge app-badge-info",
        }
    }
}

#[async_trait]
/// The base trait for a service
pub trait ServiceTrait: Debug + Sync + Send {
    /// Run the service check
    async fn run(
        &self,
        host: &entities::host::Model,
        context: &CheckExecutionContext,
    ) -> Result<CheckResult, MaremmaError>;

    /// Validate the configuration against some extra rules
    fn validate(&self) -> Result<(), MaremmaError> {
        debug!("You're using the default always-ok validation for this service");
        Ok(())
    }

    /// Parse it from the configuration file
    fn from_config(config: &Value) -> Result<Self, MaremmaError>
    where
        Self: Sized + DeserializeOwned,
    {
        serde_json::from_value(config.clone()).map_err(MaremmaError::from)
    }

    /// Render this as JSON
    fn as_json_pretty(&self, _host: &entities::host::Model) -> Result<String, MaremmaError>;

    /// Get the jitter value (in seconds) of a service
    fn jitter_value(&self) -> u32;
}

/// Allows you to overlay host-specific content for services
pub trait ConfigOverlay: Serialize {
    /// Serialize to a string for viewing
    fn as_json(&self) -> Result<Box<str>, MaremmaError> {
        serde_json::to_string(self)
            .map_err(MaremmaError::from)
            .map(|v| v.into_boxed_str())
    }

    /// Extract a string-value from a map, or return a default
    fn extract_string(&self, value: &Map<String, Json>, field: &str, default: &str) -> String {
        value
            .get(field)
            .and_then(|v| v.as_str())
            .map(|v| v.to_string())
            .unwrap_or(default.to_string())
    }

    /// Extract a bool-value from a map, or return a default
    fn extract_bool(&self, value: &Map<String, Json>, field: &str, default: bool) -> bool {
        value
            .get(field)
            .and_then(|v| v.as_bool())
            .unwrap_or(default)
    }
    /// Extract a bool-value from a map, or return a default
    fn extract_cron(
        &self,
        value: &Map<String, Json>,
        field: &str,
        default: &Cron,
    ) -> Result<Cron, MaremmaError> {
        if value.contains_key(field) {
            value
                .get(field)
                .ok_or_else(|| MaremmaError::Generic("Failed to get cron_schedule".to_string()))?
                .as_str()
                .ok_or_else(|| MaremmaError::Generic("Failed to get cron_schedule".to_string()))?
                .parse()
                .map_err(|_| MaremmaError::Generic("Failed to parse cron_schedule".to_string()))
        } else {
            Ok(default.clone())
        }
    }

    /// Extract a value from a map, or return a default
    fn extract_value<T>(
        &self,
        value: &Map<String, Value>,
        key: &str,
        default: &T,
    ) -> Result<T, MaremmaError>
    where
        T: serde::de::DeserializeOwned + Clone,
    {
        match value.get(key) {
            Some(val) => serde_json::from_value(val.clone()).map_err(|err| {
                error!(
                    "Failed to extract field {} from host configuration: {:?}",
                    key, err
                );
                MaremmaError::from(err)
            }),
            None => Ok(default.to_owned()),
        }
    }

    /// Pulls the host config out of the host model
    fn get_host_config(
        &self,
        name: &str,
        host: &host::Model,
    ) -> Result<Map<String, Value>, MaremmaError> {
        let config = match host.config.as_object() {
            Some(val) => Ok(val.clone()),
            None => Err(MaremmaError::Configuration(format!(
                "Failed to parse config as map for host={}",
                host.name
            ))),
        }?;

        match config.get(name) {
            Some(val) => val
                .as_object()
                .cloned()
                .ok_or(MaremmaError::Configuration(format!(
                    "Failed to parse {name} config"
                ))),
            None => Ok(Map::new()),
        }
    }

    /// Overlays host-specific content for services
    fn overlay_host_config(
        &self,
        host_config: &Map<String, Value>,
    ) -> Result<Box<Self>, MaremmaError>;
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
/// Base service type
pub struct Service {
    #[serde(default = "uuid::Uuid::new_v4")]
    #[schemars(
        default,
        description = "The internal ID of the service, regenerated internally if not provided"
    )]
    /// The internal ID of the service
    pub id: Uuid,
    /// Skip checks for this target. An omitted value leaves the database unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    /// Mark this target as acknowledged without stopping checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged: Option<bool>,
    /// This is pulled from the config file's key
    pub name: Option<String>,
    /// Description of the service
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Host groups to apply it to
    pub host_groups: Vec<String>,

    /// What kind of service it is
    pub service_type: ServiceType,
    #[serde(with = "crate::serde::cron")]
    #[schemars(with = "String")]
    /// Cron schedule for the service, eg `@hourly`, `* * * * * *` or `0 0 * * *`
    pub cron_schedule: Cron,

    /// Catch-all for the other fields in the config
    #[serde(flatten)]
    pub extra_config: HashMap<String, Value>,

    #[serde(skip)]
    /// Internal configuration storage, don't specify this in your config!
    config: Option<Box<dyn ServiceTrait>>,
}

pub(crate) fn service_config_parse(
    service_identifier: &str,
    service_type: &ServiceType,
    value: &Value,
) -> Result<Box<dyn ServiceTrait>, MaremmaError> {
    let res = match service_type {
        ServiceType::Cli => Box::new(
            cli::CliService::from_config(value)
                .inspect_err(|_| error!("Failed to parse config for {}", service_identifier))?,
        ) as Box<dyn ServiceTrait>,
        ServiceType::Ssh => Box::new(
            ssh::SshService::from_config(value)
                .inspect_err(|_| error!("Failed to parse config for {}", service_identifier))?,
        ) as Box<dyn ServiceTrait>,
        ServiceType::Ping => Box::new(
            ping::PingService::from_config(value)
                .inspect_err(|_| error!("Failed to parse config for {}", service_identifier))?,
        ) as Box<dyn ServiceTrait>,
        ServiceType::Http => Box::new(
            http::HttpService::from_config(value)
                .inspect_err(|_| error!("Failed to parse config for {}", service_identifier))?,
        ) as Box<dyn ServiceTrait>,
        ServiceType::Tls => Box::new(
            tls::TlsService::from_config(value)
                .inspect_err(|_| error!("Failed to parse config for {}", service_identifier))?,
        ) as Box<dyn ServiceTrait>,
        ServiceType::Kubernetes => Box::new(
            kubernetes::KubernetesService::from_config(value)
                .inspect_err(|_| error!("Failed to parse config for {}", service_identifier))?,
        ) as Box<dyn ServiceTrait>,
        ServiceType::OtelCollector => Box::new(
            otel_collector::OtelCollectorService::from_config(value)
                .inspect_err(|_| error!("Failed to parse config for {}", service_identifier))?,
        ) as Box<dyn ServiceTrait>,
    };

    res.validate()?;
    Ok(res)
}

impl Service {
    /// Create a new Service object
    pub fn new(
        id: Uuid,
        name: Option<String>,
        description: Option<String>,
        host_groups: Vec<String>,
        service_type: ServiceType,
        cron_schedule: Cron,
        extra_config: HashMap<String, Value>,
    ) -> Self {
        Self {
            id,
            name,
            description,
            host_groups,
            service_type,
            cron_schedule,
            extra_config,
            disabled: None,
            acknowledged: None,
            config: None,
        }
    }

    /// Config getter
    pub fn config(&self) -> Option<&dyn ServiceTrait> {
        self.config.as_deref()
    }

    /// Because services are stored in the database as a JSON field, we need to parse the config and store the type internally
    pub fn parse_config(&mut self) -> Result<Self, MaremmaError> {
        let value = serde_json::to_value(&*self)?;

        let service_identifier = match &self.name {
            Some(name) => name.clone(),
            None => self.id.hyphenated().to_string(),
        };

        let config = service_config_parse(&service_identifier, &self.service_type, &value)?;

        Ok(Self {
            id: self.id,
            name: self.name.to_owned(),
            description: self.description.to_owned(),
            host_groups: self.host_groups.to_owned(),
            service_type: self.service_type.to_owned(),
            cron_schedule: self.cron_schedule.to_owned(),
            extra_config: self.extra_config.to_owned(),
            disabled: self.disabled,
            acknowledged: self.acknowledged,
            config: Some(config),
        })
    }
}

impl TryFrom<&Value> for Service {
    type Error = MaremmaError;

    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        let mut res: Service = serde_json::from_value(value.clone())?;
        res.parse_config()
    }
}

impl Service {
    /// Try to turn a service model into a service
    pub async fn try_from_service_model(
        value: &entities::service::Model,
        db: &DatabaseConnection,
    ) -> Result<Self, MaremmaError> {
        let host_groups: Vec<String> = value
            .find_linked(entities::service_group_link::ServiceToGroups)
            .all(db)
            .await?
            .into_iter()
            .map(|group| group.name)
            .collect();

        let extra_config = serde_json::from_value(value.extra_config.clone())?;

        let service = Service {
            id: value.id,
            disabled: Some(value.disabled),
            acknowledged: Some(value.acknowledged),
            name: Some(value.name.clone()),
            description: value.description.clone(),
            host_groups,
            service_type: value.service_type.clone(),
            cron_schedule: Cron::from_str(&value.cron_schedule)?,
            extra_config,
            config: None,
        }
        .parse_config()?;

        Ok(service)
    }
}

#[derive(
    Deserialize,
    Debug,
    Serialize,
    PartialEq,
    Eq,
    Clone,
    DeriveActiveEnum,
    EnumIter,
    Iden,
    JsonSchema,
    ToSchema,
    ValueEnum,
)]
#[serde(rename_all = "lowercase")]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
/// The type of service
pub enum ServiceType {
    /// CLI service
    #[sea_orm(string_value = "cli")]
    Cli,
    /// SSH service
    #[sea_orm(string_value = "ssh")]
    Ssh,
    /// Ping service
    #[sea_orm(string_value = "ping")]
    Ping,
    /// HTTP service
    #[sea_orm(string_value = "http")]
    Http,
    /// TLS service
    #[sea_orm(string_value = "tls")]
    Tls,
    /// Kubernetes service
    #[sea_orm(string_value = "kubernetes")]
    Kubernetes,
    /// OpenTelemetry collector service
    #[serde(rename = "otel_collector")]
    #[sea_orm(string_value = "otel_collector")]
    OtelCollector,
}

impl Display for ServiceType {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        match self {
            Self::Cli => write!(f, "CLI"),
            Self::Ssh => write!(f, "SSH"),
            Self::Ping => write!(f, "Ping"),
            Self::Http => write!(f, "HTTP"),
            Self::Tls => write!(f, "TLS"),
            Self::Kubernetes => write!(f, "Kubernetes"),
            Self::OtelCollector => write!(f, "OpenTelemetry Collector"),
        }
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::Iterable;

    use crate::db::tests::test_setup;
    use crate::prelude::*;

    use super::*;

    #[test]
    fn test_servicestatus_display() {
        for status in ServiceStatus::iter() {
            println!("{status}");
            assert_eq!(
                format!("{status}"),
                format!("{status:?}")
                    .split(':')
                    .next_back()
                    .expect("This should be impossible to fail")
            );
        }
    }

    #[test]
    fn test_servicestatus_tailwind_badge_classes() {
        assert_eq!(
            ServiceStatus::Ok.tailwind_badge_classes(),
            "app-badge app-badge-success"
        );
        assert_eq!(
            ServiceStatus::Critical.tailwind_badge_classes(),
            "app-badge app-badge-danger"
        );
        assert_eq!(
            ServiceStatus::Checking.tailwind_badge_classes(),
            "app-badge app-badge-warning"
        );
        assert_eq!(
            ServiceStatus::Pending.tailwind_badge_classes(),
            "app-badge app-badge-muted"
        );
        assert_eq!(
            ServiceStatus::Disabled.tailwind_badge_classes(),
            "app-badge app-badge-muted"
        );
        assert_eq!(
            ServiceStatus::Unknown.tailwind_badge_classes(),
            "app-badge app-badge-muted"
        );
        assert_eq!(
            ServiceStatus::Urgent.tailwind_badge_classes(),
            "app-badge app-badge-info"
        );
    }

    #[tokio::test]
    /// iterate through a bunch of different conversions
    async fn test_service_from_model() {
        let (db, _config) = test_setup()
            .await
            .expect("Failed to set up test environment");
        let db_lock = db.as_ref();
        let service_model = entities::service::Entity::find()
            .filter(entities::service::Column::ServiceType.eq(ServiceType::Ping))
            .one(db_lock)
            .await
            .expect("Failed to do query")
            .expect("Failed to find service_model");

        let service_from_model = Service::try_from_service_model(&service_model, db_lock)
            .await
            .expect("Failed to convert model to service");

        assert_eq!(service_from_model.id, service_model.id);

        let model_without_host_groups = entities::service::Model {
            service_type: ServiceType::Ping,
            extra_config: json!({}),
            ..service_model.clone()
        };

        let service_without_host_groups_model =
            Service::try_from_service_model(&model_without_host_groups, db_lock)
                .await
                .expect("Failed to take service without groups from model");
        dbg!(&service_without_host_groups_model.host_groups);
        assert_eq!(
            service_without_host_groups_model.host_groups,
            vec!["check_ntp_time".to_string()]
        );
    }

    #[test]
    fn test_display_service_type() {
        assert_eq!(format!("{}", ServiceType::Cli), "CLI");
        assert_eq!(format!("{}", ServiceType::Ssh), "SSH");
        assert_eq!(format!("{}", ServiceType::Ping), "Ping");
        assert_eq!(format!("{}", ServiceType::Http), "HTTP");
        assert_eq!(format!("{}", ServiceType::Tls), "TLS");
        assert_eq!(format!("{}", ServiceType::Kubernetes), "Kubernetes");
        assert_eq!(
            format!("{}", ServiceType::OtelCollector),
            "OpenTelemetry Collector"
        );
    }

    #[test]
    fn monitoring_plugin_exit_codes_preserve_status() {
        for (code, expected) in [
            (Some(0), ServiceStatus::Ok),
            (Some(1), ServiceStatus::Warning),
            (Some(2), ServiceStatus::Critical),
            (Some(3), ServiceStatus::Unknown),
            (Some(4), ServiceStatus::Error),
            (None, ServiceStatus::Error),
        ] {
            assert_eq!(
                ServiceStatus::from(MonitoringPluginExit::from(code)),
                expected
            );
        }
    }

    #[test]
    fn test_parse_http_service_configs() {
        let config = r#"{
            "name": "test",
            "service_type": "http",
            "host_groups": ["test_group"],
            "http_uri" : "/foo",
            "http_method" : "POST",
            "cron_schedule": "@hourly"
        }"#;
        let value: Value = serde_json::from_str(config).expect("Failed to parse config");
        let service = Service::try_from(&value).expect("Failed to parse service");
        assert_eq!(service.name, Some("test".to_string()));
        assert_eq!(service.service_type, ServiceType::Http);
        assert_eq!(service.host_groups, vec!["test_group".to_string()]);
        assert_eq!(
            service.cron_schedule.pattern.to_string(),
            Cron::from_str("@hourly")
                .expect("Failed to parse cron expression")
                .pattern
                .to_string()
        );
    }

    #[test]
    fn test_parse_cli_service_config() {
        let config = r#"{
            "name": "test",
            "service_type": "cli",
            "host_groups": ["test"],
            "command_line": "ls -lah .",
            "cron_schedule": "@hourly"
        }"#;
        let value: Value = serde_json::from_str(config).expect("Failed to parse config");
        let service = Service::try_from(&value).expect("Failed to parse service");
        assert_eq!(service.name, Some("test".to_string()));
        assert_eq!(service.service_type, ServiceType::Cli);
        assert_eq!(service.host_groups, vec!["test".to_string()]);
        assert_eq!(
            service.cron_schedule.pattern.to_string(),
            Cron::from_str("@hourly")
                .expect("Failed to parse cron expression")
                .pattern
                .to_string()
        );
    }

    #[test]
    fn test_parse_ssh_service_config() {
        let config = r#"{
            "name": "test",
            "service_type": "ssh",
            "host_groups": ["test_group"],
            "command_line": "ls -lah .",
            "cron_schedule": "@hourly",
            "username" : "test",
            "password" : "oh no this isn't a password!"
        }"#;
        let value: Value = serde_json::from_str(config).expect("Failed to parse config");
        let service = Service::try_from(&value).expect("Failed to parse service");
        assert_eq!(service.name, Some("test".to_string()));
        assert_eq!(service.service_type, ServiceType::Ssh);
        assert_eq!(service.host_groups, vec!["test_group".to_string()]);
        assert_eq!(
            service.cron_schedule.pattern.to_string(),
            Cron::from_str("@hourly")
                .expect("Failed to parse cron expression")
                .pattern
                .to_string()
        );
    }

    #[test]
    fn test_parse_ping_service_config() {
        let config = r#"{
            "name": "test",
            "service_type": "ping",
            "host_groups": ["test_group"],
            "cron_schedule": "@hourly"
        }"#;
        let value: Value = serde_json::from_str(config).expect("Failed to parse config");
        let service = Service::try_from(&value).expect("Failed to parse service");
        assert_eq!(service.name, Some("test".to_string()));
        assert_eq!(service.service_type, ServiceType::Ping);
        assert_eq!(service.host_groups, vec!["test_group".to_string()]);
        assert_eq!(
            service.cron_schedule.pattern.to_string(),
            Cron::from_str("@hourly")
                .expect("Failed to parse cron expression")
                .pattern
                .to_string()
        );
    }

    #[test]
    fn test_parse_service_from_value() {
        let config = r#"{
            "name": "test",
            "service_type": "ping",
            "host_groups": ["test"],
            "cron_schedule": "@hourly"
        }"#;
        let value: Value = serde_json::from_str(config).expect("Failed to parse config");
        let service = Service::try_from(&value).expect("Failed to parse service");
        assert_eq!(service.name, Some("test".to_string()));
        assert_eq!(service.service_type, ServiceType::Ping);
        // assert_eq!(service.host_groups, vec!["test".to_string()]);
        assert_eq!(
            service.cron_schedule.pattern.to_string(),
            Cron::from_str("@hourly")
                .expect("Failed to parse cron expression")
                .pattern
                .to_string()
        );
    }

    #[test]
    fn test_servicestatus_order() {
        use sea_orm::Iterable;
        let foo: i8 = ServiceStatus::Ok.into();
        assert_eq!(foo, 16);

        let mut servicestatus_list = ServiceStatus::iter().collect::<Vec<ServiceStatus>>();
        servicestatus_list.sort();
        servicestatus_list.reverse();

        assert_eq!(
            servicestatus_list,
            vec![
                ServiceStatus::Critical,
                ServiceStatus::Error,
                ServiceStatus::Urgent,
                ServiceStatus::Checking,
                ServiceStatus::Warning,
                ServiceStatus::Ok,
                ServiceStatus::Pending,
                ServiceStatus::Disabled,
                ServiceStatus::Unknown,
            ]
        );
    }
}

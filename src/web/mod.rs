//! Web server related functionality
//!

pub(crate) mod api;
pub(crate) mod auth;
pub mod controller;
pub(crate) mod middleware;
pub(crate) mod oidc;
pub(crate) mod urls;
pub(crate) mod views;

use crate::constants::{CONTAINER_DEFAULT_STATIC_PATH, WEB_SERVER_DEFAULT_STATIC_PATH};
use crate::prelude::*;
use axum::error_handling::HandleErrorLayer;
#[cfg(test)]
use axum::extract::Request;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
#[cfg(test)]
use axum::middleware::Next;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::Router;
use axum_oidc::error::MiddlewareError;
#[cfg(test)]
use axum_oidc::OidcAccessToken;
use axum_oidc::{EmptyAdditionalClaims, OidcAuthLayer, OidcLoginLayer};
use axum_server::bind_rustls;
use axum_server::tls_rustls::RustlsConfig;
use controller::WebServerControl;
use prometheus::Registry;
use std::path::PathBuf;
use std::str::FromStr;
#[cfg(test)]
use tempfile::NamedTempFile;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::RwLockReadGuard;
use tower::ServiceBuilder;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;
use tower_sessions::{
    cookie::{time::Duration, SameSite},
    Expiry, SessionManagerLayer,
};
use urls::Urls;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;
use views::handler_404;
use views::host_group::{host_group, host_group_delete, host_group_member_delete, host_groups};
use views::service::{service, service_delete};
use views::service_check::{service_check_delete, service_check_get};

#[derive(Clone)]
pub(crate) struct WebState {
    db: Arc<DatabaseConnection>,
    pub configuration: SendableConfig,
    registry: Option<Arc<Registry>>,
    pub web_tx: Option<Sender<WebServerControl>>,
    pub config_filepath: PathBuf,
    auth: Option<Arc<auth::JwtAuth>>,
}

impl WebState {
    pub fn new(
        db: Arc<DatabaseConnection>,
        configuration: SendableConfig,
        registry: Option<Arc<Registry>>,
        web_tx: Option<Sender<WebServerControl>>,
        config_filepath: PathBuf,
    ) -> Self {
        Self {
            db,
            configuration,
            registry,
            web_tx,
            config_filepath,
            auth: None,
        }
    }

    pub fn db(&self) -> &DatabaseConnection {
        self.db.as_ref()
    }

    fn with_auth(mut self, auth: Arc<auth::JwtAuth>) -> Self {
        self.auth = Some(auth);
        self
    }

    pub(crate) fn auth(&self) -> Result<&auth::JwtAuth, MaremmaError> {
        self.auth.as_deref().ok_or_else(|| {
            MaremmaError::Configuration("JWT authentication is not configured".to_string())
        })
    }

    #[cfg(test)]
    pub async fn test() -> Self {
        let (db, config) = crate::db::tests::test_setup()
            .await
            .expect("Failed to set up test");
        let auth = auth::test_auth().expect("Failed to set up test JWT authentication");
        Self::new(db, config, None, None, PathBuf::new()).with_auth(Arc::new(auth))
    }

    #[cfg(test)]
    /// for when you need a real database for a bit, used in the export DB test for example
    pub async fn test_with_real_db() -> (NamedTempFile, Self) {
        let (tempfile, db, config) = crate::db::tests::test_setup_with_real_db()
            .await
            .expect("Failed to set up test");
        (tempfile, Self::new(db, config, None, None, PathBuf::new()))
    }

    #[cfg(test)]
    pub fn with_registry(self) -> Self {
        let (_provider, registry) =
            crate::metrics::new().expect("Failed to set up metrics provider");
        Self {
            registry: Some(Arc::new(registry)),
            ..self
        }
    }

    #[cfg(test)]
    pub fn get_session(&self) -> tower_sessions::Session {
        let session_store = get_session_store(&self.db);
        tower_sessions::Session::new(None, std::sync::Arc::new(session_store), None)
    }
}

async fn up(State(_state): State<WebState>) -> impl IntoResponse {
    (StatusCode::OK, "OK")
}

/// Create the database-backed session store
pub fn get_session_store(db: &Arc<DatabaseConnection>) -> entities::session::ModelStore {
    crate::db::entities::session::ModelStore::new(db.clone())
}

#[derive(Clone)]
struct OidcErrorHandler {
    web_tx: Option<Sender<WebServerControl>>,
}

const RELOAD_TIME: u64 = 1000;
#[cfg(test)]
const TEST_OIDC_SESSION_KEY: &str = "maremma-test-oidc-authenticated";

fn default_static_path() -> PathBuf {
    let container_static_path = PathBuf::from(CONTAINER_DEFAULT_STATIC_PATH);
    if container_static_path.exists() {
        container_static_path
    } else {
        PathBuf::from(WEB_SERVER_DEFAULT_STATIC_PATH)
    }
}

impl OidcErrorHandler {
    pub fn new(web_tx: Option<Sender<WebServerControl>>) -> Self {
        Self { web_tx }
    }

    async fn handle_oidc_error(&self, error: &MiddlewareError) {
        if let Some(tx) = &self.web_tx {
            error!(
                "Reloading web server in {}ms due to OIDC error: {:?}",
                RELOAD_TIME, error
            );
            let _ = tx.send(WebServerControl::ReloadAfter(RELOAD_TIME)).await;
        }
    }
}

#[cfg(not(tarpaulin_include))]
pub(crate) async fn build_app(state: WebState) -> Result<Router, MaremmaError> {
    let auth = auth::JwtAuth::from_environment().map_err(|error| match error {
        auth::JwtAuthError::MissingSigningSecret => MaremmaError::Configuration(format!(
            "{} is required for JWT bearer authentication",
            auth::JWT_SIGNING_SECRET_ENV
        )),
        auth::JwtAuthError::InvalidSigningSecret => MaremmaError::Configuration(format!(
            "{} must be between 32 and 64 bytes",
            auth::JWT_SIGNING_SECRET_ENV
        )),
        auth::JwtAuthError::InvalidToken | auth::JwtAuthError::ExpiredToken => {
            MaremmaError::Configuration("Failed to initialize JWT authentication".to_string())
        }
    })?;
    build_app_inner(state.with_auth(Arc::new(auth)), true).await
}

async fn build_app_inner(state: WebState, enable_oidc: bool) -> Result<Router, MaremmaError> {
    let static_path = state
        .configuration
        .read()
        .await
        .static_path
        .clone()
        .unwrap_or_else(default_static_path);

    let session_store = get_session_store(&state.db);

    let session_layer = SessionManagerLayer::new(session_store)
        .with_secure(true)
        .with_same_site(SameSite::Lax)
        .with_http_only(true)
        .with_expiry(Expiry::OnInactivity(Duration::seconds(1800)));

    let protected_routes = Router::new()
        .route(Urls::Profile.as_ref(), get(views::profile::profile))
        .route(
            Urls::ProfileTokens.as_ref(),
            post(views::profile::create_api_token),
        )
        .route(
            &format!("{}/{{token_id}}/revoke", Urls::ProfileTokens),
            post(views::profile::revoke_api_token),
        )
        .route(Urls::Services.as_ref(), get(views::service::services))
        .route(
            &format!("{}/{{service_check_id}}/urgent", Urls::ServiceCheck),
            post(views::service_check::set_service_check_urgent),
        )
        .route(
            &format!("{}/{{service_check_id}}/disable", Urls::ServiceCheck),
            post(views::service_check::set_service_check_disabled),
        )
        .route(
            &format!("{}/{{service_check_id}}/enable", Urls::ServiceCheck),
            post(views::service_check::set_service_check_enabled),
        )
        .route(
            &format!("{}/{{service_check_id}}/delete", Urls::ServiceCheck),
            post(service_check_delete),
        )
        .route(
            &format!("{}/{{service_check_id}}", Urls::ServiceCheck),
            get(service_check_get),
        )
        .route(Urls::Hosts.as_ref(), get(views::host::hosts))
        .route(
            &format!("{}/{{host_id}}", Urls::Host),
            get(views::host::host).post(views::host::update_host_flags),
        )
        .route(
            &format!("{}/{{host_id}}/delete", Urls::Host),
            post(views::host::delete_host),
        )
        .route(
            &format!("{}/{{service_id}}", Urls::Service),
            get(service).post(views::service::update_service_flags),
        )
        .route(
            &format!("{}/{{service_id}}/delete", Urls::Service),
            post(service_delete),
        )
        .route(
            &format!("{}/{{group_id}}", Urls::HostGroup),
            get(host_group),
        )
        .route(
            &format!("{}/{{group_id}}/delete", Urls::HostGroup),
            post(host_group_delete),
        )
        .route(
            &format!("{}/{{group_id}}/member/{{host_id}}/delete", Urls::HostGroup),
            post(host_group_member_delete),
        )
        .route(Urls::HostGroups.as_ref(), get(host_groups))
        .route(
            Urls::Tools.as_ref(),
            get(views::tools::tools).post(views::tools::tools),
        )
        .route(Urls::ToolsExportDb.as_ref(), post(views::tools::export_db))
        .route(Urls::RpLogout.as_ref(), get(oidc::rp_logout))
        .route_layer(from_fn(middleware::require_login));
    let auth_optional_routes = Router::new().route(Urls::Index.as_ref(), get(views::index::index));
    let login_routes = Router::new().route(Urls::Login.as_ref(), get(oidc::login));
    let public_routes = Router::new()
        .route(Urls::Metrics.as_ref(), get(views::metrics::metrics))
        .route(Urls::HealthCheck.as_ref(), get(up))
        .route(Urls::Logout.as_ref(), get(oidc::logout))
        .nest_service(
            Urls::Static.as_ref(),
            ServeDir::new(static_path).precompressed_br(),
        )
        .fallback(handler_404);
    let api_routes =
        api::routes().route_layer(from_fn_with_state(state.clone(), api::require_bearer));
    let swagger_ui =
        SwaggerUi::new("/swagger-ui").url("/api-docs/openapi.json", api::ApiDoc::openapi());

    let app = if enable_oidc {
        let config_reader = state.configuration.read().await;
        let oidc_issuer = config_reader.oidc_issuer.clone();
        let oidc_client_id = config_reader.oidc_client_id.clone();
        let oidc_client_secret = config_reader.oidc_client_secret.clone();
        let frontend_url = config_reader.frontend_url.clone();
        drop(config_reader);

        let oidc_application_base_url = oidc_application_base_uri(&frontend_url)?;
        debug!("Frontend URL: {:?}", frontend_url);
        debug!("OIDC application base URL: {:?}", oidc_application_base_url);
        let oidc_error_handler = OidcErrorHandler::new(state.web_tx.clone());
        let oidc_login_service = ServiceBuilder::new()
            .layer(HandleErrorLayer::new(|e: MiddlewareError| async {
                error!("Failed to start OIDC login flow: {:?}", e);
                e.into_response()
            }))
            .layer(OidcLoginLayer::<EmptyAdditionalClaims>::new());

        let oidc_auth_layer: OidcAuthLayer<EmptyAdditionalClaims> =
            OidcAuthLayer::<EmptyAdditionalClaims>::discover_client(
                oidc_application_base_url,
                oidc_issuer,
                oidc_client_id,
                oidc_client_secret,
                vec!["openid".to_string(), "groups".to_string()],
            )
            .await?;

        let oidc_auth_service = ServiceBuilder::new()
            .layer(HandleErrorLayer::new(|e: MiddlewareError| async move {
                if let MiddlewareError::SessionNotFound = e {
                    error!(
                        "No OIDC session found during auth flow, redirecting to logout to clear client-side state"
                    );
                } else {
                    error!("OIDC auth middleware error: {:?}", e);
                    oidc_error_handler.handle_oidc_error(&e).await;
                }
                Redirect::to(Urls::Logout.as_ref()).into_response()
            }))
            .layer(oidc_auth_layer);

        protected_routes
            .merge(login_routes.layer(oidc_login_service))
            .merge(auth_optional_routes)
            .layer(oidc_auth_service)
    } else {
        #[cfg(test)]
        {
            protected_routes
                .merge(auth_optional_routes)
                .merge(login_routes)
                .layer(from_fn(test_auth_middleware))
        }
        #[cfg(not(test))]
        {
            protected_routes
                .merge(auth_optional_routes)
                .merge(login_routes)
        }
    };

    Ok(app
        .merge(public_routes)
        .merge(api_routes)
        .merge(swagger_ui)
        .layer(TraceLayer::new_for_http())
        .layer(session_layer)
        .with_state(state))
}

fn oidc_application_base_uri(frontend_url: &str) -> Result<Uri, MaremmaError> {
    Uri::from_str(frontend_url.trim_end_matches('/')).map_err(|err| {
        MaremmaError::Configuration(format!(
            "Failed to parse OIDC application base URL: {err:?}"
        ))
    })
}

#[cfg(test)]
/// Builds the web app without performing OIDC discovery.
pub(crate) async fn build_test_app(state: WebState) -> Result<Router, MaremmaError> {
    let auth = auth::test_auth().map_err(|_| {
        MaremmaError::Configuration("Failed to initialize test JWT authentication".to_string())
    })?;
    build_app_inner(state.with_auth(Arc::new(auth)), false).await
}

#[cfg(test)]
async fn test_auth_middleware(mut request: Request, next: Next) -> axum::response::Response {
    if let Some(session) = request
        .extensions()
        .get::<tower_sessions::Session>()
        .cloned()
    {
        match session.get::<String>(TEST_OIDC_SESSION_KEY).await {
            Ok(Some(_)) => {
                request
                    .extensions_mut()
                    .insert(crate::web::views::tools::test_user_claims());
                request
                    .extensions_mut()
                    .insert(OidcAccessToken("test-access-token".to_string()));
            }
            Ok(None) => {}
            Err(err) => error!("Failed to load test auth session: {:?}", err),
        }
    }

    next.run(request).await
}

#[cfg(test)]
/// Creates a cookie header value for a backend-persisted authenticated test session.
pub(crate) async fn test_auth_cookie(state: &WebState) -> String {
    let session_store = get_session_store(&state.db);
    let session = tower_sessions::Session::new(
        None,
        std::sync::Arc::new(session_store),
        Some(Expiry::OnInactivity(Duration::seconds(1800))),
    );
    session
        .insert(TEST_OIDC_SESSION_KEY, "testuser@example.com")
        .await
        .expect("Failed to seed test auth session");
    session
        .save()
        .await
        .expect("Failed to save test auth session");

    format!(
        "id={}",
        session.id().expect("Failed to get test session ID")
    )
}

fn check_certs_exist(
    config_reader: &RwLockReadGuard<'_, Configuration>,
) -> Result<(PathBuf, PathBuf), MaremmaError> {
    let cert_file = config_reader.cert_file.clone();
    let cert_key = config_reader.cert_key.clone();
    if !cert_file.exists() {
        return Err(MaremmaError::Generic(format!(
            "TLS is enabled but cert_file {cert_file:?} does not exist"
        )));
    }

    if !cert_key.exists() {
        return Err(MaremmaError::Generic(format!(
            "TLS is enabled but cert_key {cert_key:?} does not exist"
        )));
    };
    Ok((cert_file, cert_key))
}

/// Start and run the web server
#[cfg(not(tarpaulin_include))]
pub async fn start_web_server(
    configuration: SendableConfig,
    app: Router,
) -> Result<(), MaremmaError> {
    use std::net::SocketAddr;

    let configuration_reader = configuration.read().await;

    let listen_address = configuration_reader.listen_addr();
    let (cert_file, cert_key) = check_certs_exist(&configuration_reader)?;
    drop(configuration_reader);

    let tls_config = RustlsConfig::from_pem_file(&cert_file.as_path(), &cert_key.as_path())
        .await
        .map_err(|err| MaremmaError::Generic(format!("Failed to load TLS config: {err:?}")))?;
    bind_rustls(
        listen_address.parse::<SocketAddr>().map_err(|err| {
            MaremmaError::Generic(format!(
                "Failed to parse listen address {listen_address}: {err:?}"
            ))
        })?,
        tls_config,
    )
    .serve(app.into_make_service())
    .await
    .map_err(|err| MaremmaError::Generic(format!("Web server failed: {err:?}")))
}

#[cfg(not(tarpaulin_include))]
/// Starts up the web server
pub async fn run_web_server(
    config_filepath: PathBuf,
    configuration: SendableConfig,
    db: Arc<DatabaseConnection>,
    registry: Arc<Registry>,
    web_tx: Sender<WebServerControl>,
    mut web_server_controller: Receiver<WebServerControl>,
) -> Result<(), MaremmaError> {
    let app = build_app(
        // TODO web_tx impl
        WebState::new(
            db,
            configuration.clone(),
            Some(registry),
            Some(web_tx.clone()),
            config_filepath,
        ),
    )
    .await?;

    let frontend_url = configuration.read().await.frontend_url.clone();

    info!(
        "🐕 Starting web server on {} (listen address is {}) 🐕",
        &frontend_url,
        configuration.read().await.listen_addr()
    );

    loop {
        tokio::select! {
              biased;

            _ = tokio::signal::ctrl_c() => {
                info!("Received Ctrl-C, shutting down");
                return Ok(())
            }
            Some(()) = async move {
                let sigterm = tokio::signal::unix::SignalKind::alarm();
                #[allow(clippy::unwrap_used)]
                tokio::signal::unix::signal(sigterm).unwrap().recv().await
            } => {
                info!("Server shut down gracefully");
                return Ok(())

            }
            server_result = start_web_server(configuration.clone(), app.clone()) => {
                match server_result {Ok(_) => {
                    error!("Web server exited cleanly");
                },
                Err(err) => {
                    error!("Web server failed: {:?}", err);
                    return Err(err)
                }}
            },
            server_message = web_server_controller.recv() => {
                match server_message {
                    Some(WebServerControl::Stop) => {
                        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                        info!("Web server stopping");
                        return Ok(());
                    },
                    Some(WebServerControl::StopAfter(millis)) => {
                        tokio::time::sleep(tokio::time::Duration::from_millis(millis)).await;
                        info!("Web server stopping");
                        return Ok(());
                    },
                    Some(WebServerControl::Reload) => {
                        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                        info!("Web server reloading");
                    },
                    Some(WebServerControl::ReloadAfter(millis)) => {
                        tokio::time::sleep(tokio::time::Duration::from_secs(millis)).await;
                        info!("Web server reloading");
                    },
                    None => {
                        error!("Web server controller channel closed");
                        return Ok(())
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::db::tests::test_setup;
    use crate::tests::tls_utils::TestCertificateBuilder;
    use axum::body::Body;
    use axum::http::header;
    use axum::Json;
    use entities::host;
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tower::util::ServiceExt;
    use urls::Urls;

    struct TestOidcDiscoveryServer {
        issuer: String,
        task: JoinHandle<()>,
    }

    impl Drop for TestOidcDiscoveryServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn spawn_oidc_discovery_server() -> TestOidcDiscoveryServer {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind OIDC discovery listener");
        let issuer = format!(
            "http://{}",
            listener
                .local_addr()
                .expect("Failed to read OIDC discovery address")
        );
        let discovery_document = json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "jwks_uri": format!("{issuer}/jwks"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256"]
        });
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || {
                    let discovery_document = discovery_document.clone();
                    async move { Json(discovery_document) }
                }),
            )
            .route("/jwks", get(|| async { Json(json!({ "keys": [] })) }));
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("OIDC discovery server stopped unexpectedly");
        });

        TestOidcDiscoveryServer { issuer, task }
    }

    fn session_cookie(response: &axum::response::Response) -> String {
        response
            .headers()
            .get(header::SET_COOKIE)
            .expect("Missing session cookie")
            .to_str()
            .expect("Session cookie was not valid UTF-8")
            .split(';')
            .next()
            .expect("Session cookie was empty")
            .to_string()
    }

    #[tokio::test]
    async fn test_app_requests() {
        let (db, config) = test_setup().await.expect("Failed to set up test");
        let state = WebState::new(db.clone(), config.clone(), None, None, PathBuf::new());
        let auth_cookie = test_auth_cookie(&state).await;
        let app = build_test_app(state).await.expect("Failed to build app");

        let res = app
            .clone()
            .oneshot(
                axum::http::Request::get(Urls::Index.as_ref())
                    .header(header::COOKIE, &auth_cookie)
                    .body(Body::empty())
                    .expect("failed to build empty body for request"),
            )
            .await
            .expect("Failed to run app");
        assert_eq!(res.status(), StatusCode::OK);

        let host = host::Entity::find()
            .one(db.as_ref())
            .await
            .expect("Failed to query db for host")
            .expect("Failed to find host");

        let url = format!("{}/{}", Urls::Host, host.id);
        let res = app
            .clone()
            .oneshot(
                axum::http::Request::get(&url)
                    .header(header::COOKIE, &auth_cookie)
                    .body(Body::empty())
                    .expect("Failed to get the host ID"),
            )
            .await
            .unwrap_or_else(|err| panic!("Failed to GET {url} {err:?}"));
        assert_eq!(res.status(), StatusCode::OK);

        let service_check = entities::service_check::Entity::find()
            .one(db.as_ref())
            .await
            .expect("Failed to query db for service_check")
            .expect("Failed to find service_check");

        let url = format!("{}/{}", Urls::ServiceCheck, service_check.id);
        let res = app
            .oneshot(
                axum::http::Request::get(&url)
                    .header(header::COOKIE, &auth_cookie)
                    .body(Body::empty())
                    .expect("failed to build empty body for request"),
            )
            .await
            .unwrap_or_else(|err| panic!("Failed to get {url} {err:?}"));
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_unauthenticated_protected_route_returns_via_login() {
        let (db, config) = test_setup().await.expect("Failed to set up test");
        let state = WebState::new(db, config, None, None, PathBuf::new());
        let app = build_test_app(state).await.expect("Failed to build app");

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::get("/hosts?search=maremma")
                    .body(Body::empty())
                    .expect("Failed to build protected request"),
            )
            .await
            .expect("Failed to call protected route");

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .expect("Missing login redirect"),
            Urls::Login.as_ref()
        );
        let cookie = session_cookie(&response);

        let response = app
            .oneshot(
                axum::http::Request::get(Urls::Login.as_ref())
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .expect("Failed to build login request"),
            )
            .await
            .expect("Failed to call login route");

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .expect("Missing post-login redirect"),
            "/hosts?search=maremma"
        );
    }

    #[tokio::test]
    async fn test_oidc_authorization_uses_fixed_login_callback() {
        let oidc_server = spawn_oidc_discovery_server().await;
        let (db, config) = test_setup().await.expect("Failed to set up test");
        let mut config_writer = config.write().await;
        config_writer.oidc_issuer = oidc_server.issuer.clone();
        config_writer.frontend_url = "https://maremma.example.test".to_string();
        drop(config_writer);
        let state = WebState::new(db, config, None, None, PathBuf::new());
        let app = build_app_inner(state, true)
            .await
            .expect("Failed to build OIDC app");

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::get("/hosts?search=maremma")
                    .body(Body::empty())
                    .expect("Failed to build protected request"),
            )
            .await
            .expect("Failed to call protected route");

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .expect("Missing login redirect"),
            Urls::Login.as_ref()
        );
        let cookie = session_cookie(&response);

        let response = app
            .oneshot(
                axum::http::Request::get(Urls::Login.as_ref())
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .expect("Failed to build login request"),
            )
            .await
            .expect("Failed to call login route");

        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        let authorization_url = response
            .headers()
            .get(header::LOCATION)
            .expect("Missing authorization redirect")
            .to_str()
            .expect("Authorization URL was not valid UTF-8");
        assert!(authorization_url.starts_with(&format!("{}/authorize?", oidc_server.issuer)));
        assert!(
            authorization_url
                .contains("redirect_uri=https%3A%2F%2Fmaremma.example.test%2Fauth%2Flogin"),
            "unexpected authorization URL: {authorization_url}"
        );
        assert!(!authorization_url.contains("%2Fhosts"));
    }

    // #[tokio::test]
    // async fn test_not_implemented() {
    //     let (db, config,_dbactor,_tx) = test_setup().await.expect("Failed to set up test");

    //     let res = notimplemented(axum::extract::State(WebState::new(
    //         db,
    //         config.clone(),
    //         None,
    //         None,
    //         PathBuf::new(),
    //     )))
    //     .await;
    //     assert!(res.is_err());
    // }

    #[tokio::test]
    async fn test_up_endpoint() {
        let (db, config) = test_setup().await.expect("Failed to set up test");

        let res = up(axum::extract::State(WebState::new(
            db,
            config.clone(),
            None,
            None,
            PathBuf::new(),
        )))
        .await
        .into_response();
        assert!(res.status() == StatusCode::OK);
    }

    #[tokio::test]
    async fn test_oidcerrorhandler() {
        let _ = test_setup().await.expect("Failed to set up test");

        let _res = OidcErrorHandler::new(None)
            .handle_oidc_error(&MiddlewareError::SessionNotFound)
            .await;

        let (tx, _rx) = tokio::sync::mpsc::channel(1);

        let _res = OidcErrorHandler::new(Some(tx))
            .handle_oidc_error(&MiddlewareError::SessionNotFound)
            .await;
    }

    #[test]
    fn test_oidc_application_base_uri() {
        let application_base_uri = oidc_application_base_uri("https://example.com")
            .expect("Failed to build OIDC application base URL");

        assert_eq!(
            application_base_uri,
            Uri::from_static("https://example.com")
        );
    }

    #[tokio::test]
    async fn test_check_certs_exist() {
        let (_db, config) = test_setup().await.expect("Failed to set up test");

        let certs = TestCertificateBuilder::new()
            .with_name("localhost")
            .with_expiry((chrono::Utc::now() + chrono::TimeDelta::days(30)).timestamp())
            .with_issue_time((chrono::Utc::now() - chrono::TimeDelta::days(30)).timestamp())
            .build();

        let mut config_writer = config.write().await;
        config_writer.cert_file = certs.cert_file.path().to_path_buf();
        config_writer.cert_key = certs.cert_file.path().to_path_buf();
        drop(config_writer);

        let (_cert_file, _cert_key) =
            check_certs_exist(&config.read().await).expect("Failed to check certs");

        let mut config_writer = config.write().await;
        config_writer.cert_file = PathBuf::from("/asdfasdf");
        drop(config_writer);

        assert!(check_certs_exist(&config.read().await).is_err());
        let mut config_writer = config.write().await;
        config_writer.cert_file = certs.cert_file.path().to_path_buf();
        config_writer.cert_key = PathBuf::from("/asdfasdf");
        drop(config_writer);

        assert!(check_certs_exist(&config.read().await).is_err());
    }
}

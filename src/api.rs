use axum::{
    async_trait,
    body::Bytes,
    extract::OriginalUri,
    extract::{
        rejection::{JsonRejection, PathRejection},
        FromRequest, FromRequestParts, Request,
    },
    extract::{Json, State},
    http::{header::AUTHORIZATION, request::Parts, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use evmhot::{
    clients::{self, ClientDepositsPage, SignedHeaders},
    config::Config,
    db::WriteQueueError,
    releases::{self, ReleaseAnswer, ReleaseRefusal},
    HotWalletService, RegisterRequest, RegisterResponse, RetrySweepRequest, RetrySweepResponse,
    RetryWebhookRequest, RetryWebhookResponse, VerifyTransferRequest, VerifyTransferResponse,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::net::TcpListener;

/// Body of `POST /evm/block_number` (default network).
#[derive(Deserialize)]
pub struct SetBlockNumberRequest {
    pub block_number: u64,
}

/// Response of the default-network `block_number` routes.
#[derive(Serialize)]
pub struct BlockNumberResponse {
    pub block_number: u64,
}

/// Response of the per-network `block_number` routes.
#[derive(Serialize)]
pub struct ChainBlockNumberResponse {
    pub chain: String,
    pub block_number: u64,
}

/// Response of `GET /evm/health`.
#[derive(Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub enabled: bool,
}

#[derive(Clone)]
struct AppState {
    service: Arc<HotWalletService>,
    /// Network the default-network `/evm/block_number` routes act on.
    default_chain: String,
}

/// Picks the default network: `requested` (env `DEFAULT_CHAIN`) when it names a
/// configured network, otherwise the first `[[chains]]` entry.
pub fn resolve_default_chain(config: &Config, requested: Option<&str>) -> String {
    if let Some(name) = requested.map(str::trim).filter(|n| !n.is_empty()) {
        if config.chain(name).is_some() {
            return name.to_string();
        }
        tracing::warn!(
            "DEFAULT_CHAIN={name} is not a configured network; falling back to the first [[chains]] entry"
        );
    }
    config
        .chains
        .first()
        .map(|c| c.name.clone())
        .expect("config always has at least one chain")
}

/// The service's HTTP surface (SPEC section 9). Lives in the binary, not the
/// library (DEC-10).
fn router(service: Arc<HotWalletService>, default_chain: String) -> Router {
    let state = AppState {
        service,
        default_chain,
    };

    Router::new()
        .route("/evm/health", get(health))
        .route("/evm/register", post(register))
        .route("/evm/verify_transfer", post(verify_transfer))
        .route(
            "/evm/block_number",
            get(get_block_number).post(set_block_number),
        )
        .route(
            "/evm/chains/:chain/block_number",
            get(get_chain_block_number).post(set_chain_block_number),
        )
        .route("/evm/clients/:client/deposits", get(client_deposits))
        .route("/evm/sweep", post(client_sweep))
        .route("/admin/retry_sweeps", post(retry_sweeps))
        .route("/admin/retry_webhooks", post(retry_webhooks))
        // Unknown paths and wrong methods answer like every other error (SPEC section 9.1).
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(state)
}

pub async fn start_server(service: HotWalletService, port: u16) {
    let default_chain = resolve_default_chain(
        service.config(),
        std::env::var("DEFAULT_CHAIN").ok().as_deref(),
    );
    tracing::info!("Default network for /evm/block_number: {default_chain}");
    let app = router(Arc::new(service), default_chain);

    let addr = format!("0.0.0.0:{}", port);
    let listener = TcpListener::bind(&addr).await.unwrap();
    tracing::info!("Listening on {}", addr);
    axum::serve(listener, app).await.unwrap();
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    match state.service.health().await {
        Ok(msg) => Json(HealthResponse {
            status: msg,
            enabled: true,
        }),
        Err(_) => Json(HealthResponse {
            status: "error".to_string(),
            enabled: true,
        }),
    }
}

async fn register(
    State(state): State<AppState>,
    ApiJson(payload): ApiJson<RegisterRequest>,
) -> Result<Json<RegisterResponse>, ApiError> {
    match state.service.register(payload).await {
        Ok(response) => Ok(Json(response)),
        Err(e) => Err(map_write_error(e, "Failed to register EVM account")),
    }
}

/// Maps write-queue saturation/timeout errors to 503 (retryable, the write
/// path is overloaded or down) instead of a generic 500.
fn map_write_error(e: anyhow::Error, context: &str) -> ApiError {
    if e.downcast_ref::<WriteQueueError>().is_some() {
        ApiError::ServiceUnavailable(format!("{}: {}", context, e))
    } else {
        ApiError::Internal(format!("{}: {}", context, e))
    }
}

async fn verify_transfer(
    State(state): State<AppState>,
    ApiJson(payload): ApiJson<VerifyTransferRequest>,
) -> Result<Json<VerifyTransferResponse>, ApiError> {
    match state.service.verify_transfer(payload).await {
        Ok(response) => Ok(Json(response)),
        Err(e) => Err(ApiError::Internal(format!(
            "Failed to verify transfer: {}",
            e
        ))),
    }
}

async fn read_block_number(state: &AppState, chain: &str) -> Result<u64, ApiError> {
    state
        .service
        .get_block_number_async(chain)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to get block number: {}", e)))
}

async fn write_block_number(
    state: &AppState,
    chain: &str,
    block_number: u64,
) -> Result<(), ApiError> {
    state
        .service
        .set_block_number(chain, block_number)
        .await
        .map_err(|e| map_write_error(e, "Failed to set block number"))
}

async fn get_block_number(
    State(state): State<AppState>,
) -> Result<Json<BlockNumberResponse>, ApiError> {
    let block_number = read_block_number(&state, &state.default_chain).await?;
    Ok(Json(BlockNumberResponse { block_number }))
}

async fn set_block_number(
    State(state): State<AppState>,
    ApiJson(payload): ApiJson<SetBlockNumberRequest>,
) -> Result<Json<BlockNumberResponse>, ApiError> {
    write_block_number(&state, &state.default_chain, payload.block_number).await?;
    Ok(Json(BlockNumberResponse {
        block_number: payload.block_number,
    }))
}

async fn get_chain_block_number(
    State(state): State<AppState>,
    ApiPath(chain): ApiPath<String>,
) -> Result<Json<ChainBlockNumberResponse>, ApiError> {
    let block_number = read_block_number(&state, &chain).await?;
    Ok(Json(ChainBlockNumberResponse {
        chain,
        block_number,
    }))
}

async fn set_chain_block_number(
    State(state): State<AppState>,
    ApiPath(chain): ApiPath<String>,
    ApiJson(payload): ApiJson<SetBlockNumberRequest>,
) -> Result<Json<ChainBlockNumberResponse>, ApiError> {
    write_block_number(&state, &chain, payload.block_number).await?;
    Ok(Json(ChainBlockNumberResponse {
        chain,
        block_number: payload.block_number,
    }))
}

fn authorize_admin(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let Some(expected) = state.service.config().webhook_jwt_token.as_ref() else {
        return Err(ApiError::Unauthorized(
            "Admin auth is not configured (set WEBHOOK_JWT_TOKEN)".to_string(),
        ));
    };
    let authorized = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {expected}"));
    if !authorized {
        return Err(ApiError::Unauthorized("Unauthorized".to_string()));
    }
    Ok(())
}

/// `REQ-CL-6`: the signing client, or `401` without saying which check failed.
fn authorize_client(
    state: &AppState,
    headers: &HeaderMap,
    path_client: Option<&str>,
    method: &Method,
    uri: &axum::http::Uri,
    body: &[u8],
) -> Result<String, ApiError> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    // The request target exactly as sent (amendment 0010 A4).
    let path_with_query = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or_else(|| uri.path());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default();
    clients::verify(
        state.service.config(),
        &SignedHeaders {
            client: header("x-evmhot-client"),
            timestamp: header("x-evmhot-timestamp"),
            signature: header("x-evmhot-signature"),
        },
        path_client,
        method.as_str(),
        path_with_query,
        body,
        now,
    )
    .map(str::to_string)
    .ok_or_else(|| ApiError::Unauthorized("Unauthorized".to_string()))
}

/// `POST /evm/sweep` (`REQ-CL-8`): `202` for a new release, `200` for the
/// same request again.
async fn client_sweep(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<ReleaseAnswer>), ApiError> {
    let client = authorize_client(&state, &headers, None, &method, &uri, &body)?;
    let refused = |r: ReleaseRefusal| match r {
        ReleaseRefusal::Malformed(m) => ApiError::Client(StatusCode::BAD_REQUEST, m),
        ReleaseRefusal::NotFound => ApiError::NotFound("Not found".to_string()),
        ReleaseRefusal::Conflict(m) => ApiError::Client(StatusCode::CONFLICT, m),
        ReleaseRefusal::Unprocessable(m) => ApiError::Client(StatusCode::UNPROCESSABLE_ENTITY, m),
    };
    let request = releases::parse_release(&body).map_err(refused)?;
    let answer = state
        .service
        .client_release(&client, request)
        .await
        .map_err(|e| map_write_error(e, "Failed to record the release"))?
        .map_err(refused)?;
    let status = if answer.created {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(answer)))
}

/// `GET /evm/clients/{client}/deposits` (`REQ-CL-7`).
async fn client_deposits(
    State(state): State<AppState>,
    ApiPath(client): ApiPath<String>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<ClientDepositsPage>, ApiError> {
    let client = authorize_client(&state, &headers, Some(&client), &method, &uri, &body)?;
    let query = clients::parse_list_query(uri.query())
        .map_err(|m| ApiError::Client(StatusCode::BAD_REQUEST, m))?;
    state
        .service
        .client_deposits(&client, query)
        .await
        .map(Json)
        .map_err(|e| map_write_error(e, "Failed to list client deposits"))
}

async fn retry_sweeps(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(payload): ApiJson<RetrySweepRequest>,
) -> Result<Json<RetrySweepResponse>, ApiError> {
    authorize_admin(&state, &headers)?;
    state
        .service
        .retry_sweep(payload)
        .await
        .map(Json)
        .map_err(|e| map_write_error(e, "Failed to retry sweep"))
}

async fn retry_webhooks(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(payload): ApiJson<RetryWebhookRequest>,
) -> Result<Json<RetryWebhookResponse>, ApiError> {
    authorize_admin(&state, &headers)?;
    state
        .service
        .retry_webhook(payload)
        .await
        .map(Json)
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("No failed webhook delivery found") {
                ApiError::NotFound(msg)
            } else {
                map_write_error(e, "Failed to retry webhook")
            }
        })
}

async fn not_found() -> ApiError {
    ApiError::Client(StatusCode::NOT_FOUND, "Not found".to_string())
}

async fn method_not_allowed() -> ApiError {
    ApiError::Client(
        StatusCode::METHOD_NOT_ALLOWED,
        "Method not allowed".to_string(),
    )
}

/// `Json`, with its rejections (malformed JSON, a missing field, a wrong
/// content type) answered as `{error, status}` instead of axum's plain text
/// (SPEC section 9.1).
struct ApiJson<T>(T);

#[async_trait]
impl<S, T> FromRequest<S> for ApiJson<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(ApiJson(value)),
            Err(rejection) => Err(ApiError::Client(rejection.status(), rejection.body_text())),
        }
    }
}

/// `Path`, with its rejections answered as `{error, status}` (SPEC section 9.1).
struct ApiPath<T>(T);

#[async_trait]
impl<S, T> FromRequestParts<S> for ApiPath<T>
where
    axum::extract::Path<T>: FromRequestParts<S, Rejection = PathRejection>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match axum::extract::Path::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(value)) => Ok(ApiPath(value)),
            Err(rejection) => Err(ApiError::Client(rejection.status(), rejection.body_text())),
        }
    }
}

#[derive(Debug)]
enum ApiError {
    /// A 4xx the request itself caused: a rejected body or path, an unknown
    /// route, a wrong method.
    Client(StatusCode, String),
    Internal(String),
    Unauthorized(String),
    NotFound(String),
    ServiceUnavailable(String),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::Client(status, msg) => (status, msg),
            ApiError::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
            ApiError::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, msg),
            ApiError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            ApiError::ServiceUnavailable(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg),
        };

        // The host service's error body (SPEC section 9.1): JSON with the
        // message and the numeric status.
        let body = axum::Json(serde_json::json!({
            "error": message,
            "status": status.as_u16(),
        }));
        (status, body).into_response()
    }
}

#[cfg(test)]
mod tests {
    //! Shape tests for the `/evm` surface (SPEC section 9.1, REQ-API-1): each
    //! route's request in, status and JSON keys out. The chain is a mocked
    //! JSON-RPC endpoint and the store is a throwaway SQLite file.
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use evmhot::config::parse_chains_toml;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use tempfile::NamedTempFile;
    use tower::ServiceExt;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The well-known anvil/hardhat development mnemonic. Never a real key.
    const DEV_MNEMONIC: &str = "test test test test test test test test test test test junk";
    const TX_HASH: &str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
    const TO: &str = "0x742d35Cc6634C0532925a3b844Bc454e4438f44e";

    fn chains_toml(rpc: &str) -> String {
        let chain = |name: &str, id: u64| {
            format!(
                r#"[[chains]]
name = "{name}"
chain_id = {id}
rpc_url = "{rpc}"
treasury_address = "0x9999999999999999999999999999999999999999"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["0x1111111111111111111111111111111111111111"]
"#
            )
        };
        format!("{}\n{}", chain("base", 8453), chain("polygon", 137))
    }

    struct Harness {
        app: Router,
        _db: NamedTempFile,
        _rpc: MockServer,
    }

    async fn harness(default_chain: Option<&str>) -> Harness {
        let rpc = MockServer::start().await;
        let db = NamedTempFile::new().unwrap();
        let config = Config {
            database_url: db.path().to_str().unwrap().to_string(),
            mnemonic: DEV_MNEMONIC.to_string(),
            faucet_mnemonic: DEV_MNEMONIC.to_string(),
            port: 0,
            webhook_jwt_token: Some("dev-admin-token".to_string()),
            webhook_max_retries: 5,
            webhook_retry_delay_ms: 1000,
            webhook_retry_poll_interval_secs: 30,
            webhook_retry_batch_size: 50,
            webhook_lease_seconds: 60,
            legacy_chain: "polygon".to_string(),
            db_read_pool_size: 4,
            chains: parse_chains_toml(&chains_toml(&rpc.uri())).unwrap(),
            client_secrets: Default::default(),
        };
        let default = resolve_default_chain(&config, default_chain);
        let service = HotWalletService::new(config).await.unwrap();
        Harness {
            app: router(Arc::new(service), default),
            _db: db,
            _rpc: rpc,
        }
    }

    async fn call(
        app: &Router,
        method: Method,
        path: &str,
        body: Option<Value>,
        bearer: Option<&str>,
    ) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(path);
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        if let Some(t) = bearer {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let req = req
            .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn json_body(text: &str) -> Value {
        serde_json::from_str(text).unwrap_or_else(|_| panic!("not JSON: {text}"))
    }

    fn keys(v: &Value) -> Vec<&str> {
        let mut k: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        k.sort_unstable();
        k
    }

    #[tokio::test]
    async fn health_reports_status_text_and_enabled() {
        let h = harness(None).await;
        let (status, body) = call(&h.app, Method::GET, "/evm/health", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let v = json_body(&body);
        assert_eq!(keys(&v), ["enabled", "status"]);
        assert_eq!(v["enabled"], json!(true));
        assert_eq!(v["status"], json!("OK (chains: base, polygon)"));
    }

    #[tokio::test]
    async fn register_returns_address_and_is_stable() {
        let h = harness(None).await;
        let req = json!({"id": "party-1", "webhook_url": "https://hook.example/cb"});
        let (status, body) = call(
            &h.app,
            Method::POST,
            "/evm/register",
            Some(req.clone()),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let v = json_body(&body);
        // funding_tx is None and omitted, as in the host's response (REQ-RG-4).
        assert_eq!(keys(&v), ["address"]);
        let address = v["address"].as_str().unwrap().to_string();
        assert!(address.starts_with("0x") && address.len() == 42);

        // REQ-RG-1: the same id gets the same address.
        let (_, body2) = call(&h.app, Method::POST, "/evm/register", Some(req), None).await;
        assert_eq!(json_body(&body2)["address"], json!(address));
    }

    /// SPEC section 9.1: an error is its status with a JSON body `{error, status}`.
    fn assert_error_body(status: StatusCode, body: &str, expected: StatusCode) {
        assert_eq!(status, expected);
        let v = json_body(body);
        assert_eq!(keys(&v), ["error", "status"]);
        assert_eq!(v["status"], json!(expected.as_u16()));
        assert!(!v["error"].as_str().unwrap().is_empty());
    }

    #[tokio::test]
    async fn req_api_1_register_with_a_missing_field_answers_json_422() {
        let h = harness(None).await;
        let (status, body) = call(
            &h.app,
            Method::POST,
            "/evm/register",
            Some(json!({"id": "x"})),
            None,
        )
        .await;
        assert_error_body(status, &body, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(json_body(&body)["error"]
            .as_str()
            .unwrap()
            .contains("webhook_url"));
    }

    async fn raw(
        app: &Router,
        method: Method,
        path: &str,
        ct: Option<&str>,
        body: &str,
    ) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(ct) = ct {
            req = req.header("content-type", ct);
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn req_api_1_unparseable_json_answers_json_400() {
        let h = harness(None).await;
        let (status, body) = raw(
            &h.app,
            Method::POST,
            "/evm/verify_transfer",
            Some("application/json"),
            "{not json",
        )
        .await;
        assert_error_body(status, &body, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn req_api_1_missing_content_type_answers_json_415() {
        let h = harness(None).await;
        let (status, body) = raw(
            &h.app,
            Method::POST,
            "/evm/register",
            None,
            r#"{"id":"x","webhook_url":"https://hook.example/cb"}"#,
        )
        .await;
        assert_error_body(status, &body, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn req_api_1_unknown_path_answers_json_404() {
        let h = harness(None).await;
        let (status, body) = call(&h.app, Method::GET, "/evm/nope", None, None).await;
        assert_error_body(status, &body, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn req_api_1_wrong_method_answers_json_405() {
        let h = harness(None).await;
        let (status, body) = call(&h.app, Method::GET, "/evm/register", None, None).await;
        assert_error_body(status, &body, StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn req_api_1_bad_block_number_body_answers_json() {
        let h = harness(None).await;
        let (status, body) = raw(
            &h.app,
            Method::POST,
            "/evm/chains/polygon/block_number",
            Some("application/json"),
            r#"{"block_number":"ten"}"#,
        )
        .await;
        assert_error_body(status, &body, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn req_api_1_undecodable_path_answers_json_400() {
        let h = harness(None).await;
        let (status, body) = call(
            &h.app,
            Method::GET,
            "/evm/chains/%FF/block_number",
            None,
            None,
        )
        .await;
        assert_error_body(status, &body, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn write_queue_errors_map_to_503_and_others_to_500() {
        use axum::response::IntoResponse;
        let busy: anyhow::Error = WriteQueueError::QueueFull.into();
        let res = map_write_error(busy, "Failed to register EVM account").into_response();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let other = map_write_error(anyhow::anyhow!("boom"), "Failed to register EVM account")
            .into_response();
        assert_eq!(other.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    async fn mock_native_tx(h: &Harness) {
        Mock::given(method("POST"))
            .and(body_string_contains("eth_getTransactionByHash"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": {
                    "hash": TX_HASH, "nonce": "0x0",
                    "blockHash": "0x000000000000000000000000000000000000000000000000000000000000000a",
                    "blockNumber": "0xA", "transactionIndex": "0x0",
                    "from": "0x0000000000000000000000000000000000000001",
                    "to": TO, "value": "0xDE0B6B3A7640000",
                    "gas": "0x5208", "gasPrice": "0x3B9ACA00", "input": "0x",
                    "v": "0x1b", "r": "0x1", "s": "0x1", "type": "0x0", "chainId": "0x1"
                }
            })))
            .mount(&h._rpc)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("eth_getTransactionReceipt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": {
                    "transactionHash": TX_HASH, "transactionIndex": "0x0",
                    "blockHash": "0x000000000000000000000000000000000000000000000000000000000000000a",
                    "blockNumber": "0xA",
                    "from": "0x0000000000000000000000000000000000000001", "to": TO,
                    "cumulativeGasUsed": "0x5208", "gasUsed": "0x5208",
                    "contractAddress": null, "logs": [], "status": "0x1",
                    "logsBloom": format!("0x{}", "0".repeat(512)),
                    "type": "0x0", "effectiveGasPrice": "0x3B9ACA00"
                }
            })))
            .mount(&h._rpc)
            .await;
    }

    #[tokio::test]
    async fn verify_transfer_success_shape() {
        let h = harness(None).await;
        mock_native_tx(&h).await;
        let req = json!({
            "chain": "polygon", "tx_hash": TX_HASH, "to_address": TO,
            "amount": "1000000000000000000", "token_type": "native"
        });
        let (status, body) = call(
            &h.app,
            Method::POST,
            "/evm/verify_transfer",
            Some(req),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let v = json_body(&body);
        assert_eq!(
            keys(&v),
            [
                "actual_amount",
                "actual_to",
                "block_number",
                "status",
                "token_type"
            ]
        );
        assert_eq!(v["status"], json!("success"));
        assert_eq!(v["actual_amount"], json!("1000000000000000000"));
        assert_eq!(v["token_type"], json!("native"));
        assert_eq!(v["block_number"], json!(10));
    }

    #[tokio::test]
    async fn verify_transfer_mismatch_is_a_200_with_status_error() {
        let h = harness(None).await;
        mock_native_tx(&h).await;
        let req = json!({
            "chain": "polygon", "tx_hash": TX_HASH, "to_address": TO,
            "amount": "2000000000000000000", "token_type": "native"
        });
        let (status, body) = call(
            &h.app,
            Method::POST,
            "/evm/verify_transfer",
            Some(req),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let v = json_body(&body);
        assert_eq!(v["status"], json!("error"));
        assert!(v["message"].is_string());
        assert_eq!(v["token_type"], json!("native"));
    }

    #[tokio::test]
    async fn verify_transfer_unknown_chain_is_500_with_json_error() {
        let h = harness(None).await;
        let req = json!({
            "chain": "nowhere", "tx_hash": TX_HASH, "to_address": TO,
            "amount": "1", "token_type": "native"
        });
        let (status, body) = call(
            &h.app,
            Method::POST,
            "/evm/verify_transfer",
            Some(req),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let v = json_body(&body);
        assert_eq!(keys(&v), ["error", "status"]);
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .starts_with("Failed to verify transfer: "),
            "{body}"
        );
        assert_eq!(v["status"], json!(500));
    }

    #[tokio::test]
    async fn block_number_acts_on_the_default_network() {
        // Default is the first [[chains]] entry ("base") when none is named.
        let h = harness(None).await;
        let (status, body) = call(
            &h.app,
            Method::POST,
            "/evm/block_number",
            Some(json!({"block_number": 1234})),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let v = json_body(&body);
        assert_eq!(keys(&v), ["block_number"]);
        assert_eq!(v["block_number"], json!(1234));

        let (status, body) = call(&h.app, Method::GET, "/evm/block_number", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let v = json_body(&body);
        assert_eq!(keys(&v), ["block_number"]);
        assert_eq!(v["block_number"], json!(1234));

        // It landed on "base", not "polygon".
        let (_, body) = call(
            &h.app,
            Method::GET,
            "/evm/chains/base/block_number",
            None,
            None,
        )
        .await;
        assert_eq!(
            json_body(&body),
            json!({"chain": "base", "block_number": 1234})
        );
        let (_, body) = call(
            &h.app,
            Method::GET,
            "/evm/chains/polygon/block_number",
            None,
            None,
        )
        .await;
        assert_ne!(json_body(&body)["block_number"], json!(1234));
    }

    #[tokio::test]
    async fn default_chain_can_be_named_and_a_bad_name_falls_back() {
        let h = harness(Some("polygon")).await;
        call(
            &h.app,
            Method::POST,
            "/evm/block_number",
            Some(json!({"block_number": 77})),
            None,
        )
        .await;
        let (_, body) = call(
            &h.app,
            Method::GET,
            "/evm/chains/polygon/block_number",
            None,
            None,
        )
        .await;
        assert_eq!(json_body(&body)["block_number"], json!(77));

        let h = harness(Some("not-a-network")).await;
        call(
            &h.app,
            Method::POST,
            "/evm/block_number",
            Some(json!({"block_number": 5})),
            None,
        )
        .await;
        let (_, body) = call(
            &h.app,
            Method::GET,
            "/evm/chains/base/block_number",
            None,
            None,
        )
        .await;
        assert_eq!(json_body(&body)["block_number"], json!(5));
    }

    #[tokio::test]
    async fn per_network_block_number_routes() {
        let h = harness(None).await;
        let (status, body) = call(
            &h.app,
            Method::POST,
            "/evm/chains/polygon/block_number",
            Some(json!({"block_number": 99})),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json_body(&body),
            json!({"chain": "polygon", "block_number": 99})
        );

        let (status, body) = call(
            &h.app,
            Method::GET,
            "/evm/chains/polygon/block_number",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json_body(&body),
            json!({"chain": "polygon", "block_number": 99})
        );

        let (status, _) = call(
            &h.app,
            Method::GET,
            "/evm/chains/nowhere/block_number",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn unprefixed_routes_are_gone() {
        let h = harness(None).await;
        for (m, p) in [
            (Method::GET, "/health"),
            (Method::POST, "/register"),
            (Method::POST, "/verify_transfer"),
            (Method::GET, "/block_number"),
            (Method::POST, "/block_number"),
        ] {
            let (status, _) = call(&h.app, m, p, Some(json!({})), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{p}");
        }
    }

    #[tokio::test]
    async fn admin_routes_need_the_bearer_token() {
        let h = harness(None).await;
        let req = json!({"chain": "polygon", "tx_hash": TX_HASH});
        let (status, _) = call(
            &h.app,
            Method::POST,
            "/admin/retry_sweeps",
            Some(req.clone()),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call(
            &h.app,
            Method::POST,
            "/admin/retry_sweeps",
            Some(req.clone()),
            Some("wrong"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = call(
            &h.app,
            Method::POST,
            "/admin/retry_sweeps",
            Some(req),
            Some("dev-admin-token"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json_body(&body),
            json!({"retried": false, "token_type": "native", "settled": false})
        );

        let (status, _) = call(
            &h.app,
            Method::POST,
            "/admin/retry_webhooks",
            Some(json!({"id": "x", "event": "deposit_swept"})),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // ------------------------------------------------ REQ-CL-6, REQ-CL-7 (0010)

    const CLIENT_URL: &str = "https://client.example.invalid/evmhot/deposits";
    const CLIENT_SECRET: &[u8] = b"api-test-secret-not-for-use";
    const CLIENT_TOKEN: &str = "0x1111111111111111111111111111111111111111";
    const CLIENT_DEST: &str = "0x2222222222222222222222222222222222222222";

    async fn client_harness() -> (Router, Arc<HotWalletService>, NamedTempFile, MockServer) {
        let rpc = MockServer::start().await;
        let db = NamedTempFile::new().unwrap();
        let toml = format!(
            "{}\n[clients.example]\nurl = \"{CLIENT_URL}\"\nsecret_env = \"UNUSED_IN_TESTS\"\n\
             [clients.example.destinations.polygon]\n\"{CLIENT_TOKEN}\" = [\"{CLIENT_DEST}\"]\n",
            chains_toml(&rpc.uri())
        );
        let mut client_secrets = std::collections::HashMap::new();
        client_secrets.insert(
            "example".to_string(),
            evmhot::config::ClientSecret(CLIENT_SECRET.to_vec()),
        );
        let config = Config {
            database_url: db.path().to_str().unwrap().to_string(),
            mnemonic: DEV_MNEMONIC.to_string(),
            faucet_mnemonic: DEV_MNEMONIC.to_string(),
            port: 0,
            webhook_jwt_token: Some("dev-admin-token".to_string()),
            webhook_max_retries: 5,
            webhook_retry_delay_ms: 1000,
            webhook_retry_poll_interval_secs: 30,
            webhook_retry_batch_size: 50,
            webhook_lease_seconds: 60,
            legacy_chain: "polygon".to_string(),
            db_read_pool_size: 4,
            chains: parse_chains_toml(&toml).unwrap(),
            client_secrets,
        };
        let service = Arc::new(HotWalletService::new(config).await.unwrap());
        (router(service.clone(), "polygon".into()), service, db, rpc)
    }

    async fn signed_get(
        app: &Router,
        client: &str,
        path: &str,
        secret: &[u8],
    ) -> (StatusCode, String) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let sig = clients::sign(secret, "GET", path, &ts, b"");
        let req = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header("x-evmhot-client", client)
            .header("x-evmhot-timestamp", ts)
            .header("x-evmhot-signature", sig)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn deposit(
        tx: &str,
        log_index: u64,
        account: &str,
        block: Option<u64>,
    ) -> evmhot::db::NewErc20Deposit {
        evmhot::db::NewErc20Deposit {
            chain: "polygon".into(),
            tx_hash: tx.into(),
            log_index,
            account_id: account.into(),
            amount: "5000000".into(),
            token_address: CLIENT_TOKEN.into(),
            token_symbol: "USDC".into(),
            from_address: Some("0x00000000000000000000000000000000000a11ce".into()),
            block_number: block,
            block_hash: block.map(|_| format!("0x{:064x}", 7)),
        }
    }

    #[tokio::test]
    async fn req_cl_7_signed_list_of_a_clients_deposits_only() {
        let (app, service, _db, _rpc) = client_harness().await;
        for (id, url) in [
            ("r1", CLIENT_URL),
            ("r2", "https://someone.example.invalid/hook"),
        ] {
            let (status, _) = call(
                &app,
                Method::POST,
                "/evm/register",
                Some(json!({"id": id, "webhook_url": url})),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        let db = service.db();
        db.store_token_metadata("polygon", CLIENT_TOKEN, "USDC", 6, "USD Coin")
            .unwrap();
        for d in [
            deposit("0xa1", 3, "r1", Some(900)),
            deposit("0xb2", 1, "r2", Some(901)),
            deposit("0xc3", 0, "r1", None),
        ] {
            assert!(db.record_erc20_deposit_atomic(&d, None).unwrap());
        }

        let path = "/evm/clients/example/deposits";
        let (status, body) = signed_get(&app, "example", path, CLIENT_SECRET).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = json_body(&body);
        let list = v["deposits"].as_array().unwrap();
        assert_eq!(list.len(), 2, "only the client's registrations: {body}");
        assert_eq!(list[0]["id"], "polygon:0xa1:3");
        assert_eq!(list[1]["id"], "polygon:0xc3:0");
        assert!(v["next_cursor"].is_null());
        let first = &list[0];
        assert_eq!(
            keys(first),
            vec![
                "address",
                "amount",
                "block_hash",
                "block_number",
                "chain",
                "chain_id",
                "from_address",
                "id",
                "log_index",
                "registration_id",
                "release",
                "review_kind",
                "status",
                "token_address",
                "token_decimals",
                "token_symbol",
                "tx_hash",
            ]
        );
        assert_eq!(first["registration_id"], "r1");
        assert_eq!(first["chain_id"], 137);
        assert_eq!(first["block_number"], 900);
        assert_eq!(first["token_decimals"], 6);
        assert_eq!(first["status"], "held");
        assert!(first["release"].is_null());
        assert!(list[1]["block_number"].is_null());

        // Paging, oldest first.
        let (_, body) =
            signed_get(&app, "example", &format!("{path}?limit=1"), CLIENT_SECRET).await;
        let page = json_body(&body);
        assert_eq!(page["deposits"].as_array().unwrap().len(), 1);
        let cursor = page["next_cursor"]
            .as_str()
            .expect("a next page")
            .to_string();
        let (_, body) = signed_get(
            &app,
            "example",
            &format!("{path}?limit=1&cursor={cursor}"),
            CLIENT_SECRET,
        )
        .await;
        let page = json_body(&body);
        assert_eq!(page["deposits"][0]["id"], "polygon:0xc3:0");
        assert!(page["next_cursor"].is_null());

        // A deposit in review is listed under review, with its kind.
        db.mark_erc20_deposits_needs_review_for_keys(
            "polygon",
            &["0xa1:3".to_string()],
            "held_sender",
        )
        .unwrap();
        let (_, body) = signed_get(
            &app,
            "example",
            &format!("{path}?status=review"),
            CLIENT_SECRET,
        )
        .await;
        let v = json_body(&body);
        assert_eq!(v["deposits"].as_array().unwrap().len(), 1);
        assert_eq!(v["deposits"][0]["status"], "review");
        assert_eq!(v["deposits"][0]["review_kind"], "held_sender");
        let (_, body) = signed_get(
            &app,
            "example",
            &format!("{path}?status=all"),
            CLIENT_SECRET,
        )
        .await;
        assert_eq!(json_body(&body)["deposits"].as_array().unwrap().len(), 2);

        // 400 after a valid signature.
        let (status, body) = signed_get(
            &app,
            "example",
            &format!("{path}?status=pending"),
            CLIENT_SECRET,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(keys(&json_body(&body)), vec!["error", "status"]);
    }

    #[tokio::test]
    async fn req_cl_6_unsigned_wrongly_signed_or_other_clients_requests_are_401() {
        let (app, _service, _db, _rpc) = client_harness().await;
        let path = "/evm/clients/example/deposits";
        let (status, body) = call(&app, Method::GET, path, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(keys(&json_body(&body)), vec!["error", "status"]);
        let (status, _) = signed_get(&app, "example", path, b"another-secret").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Signed by a known client for another client's path.
        let (status, _) = signed_get(
            &app,
            "example",
            "/evm/clients/other/deposits",
            CLIENT_SECRET,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // The admin bearer token is not a client's signature.
        let (status, _) = call(&app, Method::GET, path, None, Some("dev-admin-token")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // ------------------------------------------------------ REQ-CL-8 (0010 A6)

    async fn signed_post(
        app: &Router,
        client: &str,
        body: &str,
        secret: &[u8],
    ) -> (StatusCode, Value) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let sig = clients::sign(secret, "POST", "/evm/sweep", &ts, body.as_bytes());
        let req = Request::builder()
            .method(Method::POST)
            .uri("/evm/sweep")
            .header("content-type", "application/json")
            .header("x-evmhot-client", client)
            .header("x-evmhot-timestamp", ts)
            .header("x-evmhot-signature", sig)
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, json_body(std::str::from_utf8(&bytes).unwrap()))
    }

    fn sweep_body(op: &str, reg: &str, deposit: &str, to: &str, amount: &str) -> String {
        json!({"operation_id": op, "registration_id": reg, "deposit_id": deposit, "to": to, "amount": amount})
            .to_string()
    }

    async fn released_harness() -> (Router, Arc<HotWalletService>, NamedTempFile, MockServer) {
        let (app, service, db, rpc) = client_harness().await;
        for (id, url) in [
            ("r1", CLIENT_URL),
            ("r2", "https://someone.example.invalid/hook"),
        ] {
            let (status, _) = call(
                &app,
                Method::POST,
                "/evm/register",
                Some(json!({"id": id, "webhook_url": url})),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        for d in [
            deposit("0xa1", 3, "r1", Some(900)),
            deposit("0xb2", 1, "r2", Some(901)),
            deposit("0xc3", 0, "r1", None),
            deposit("0xd4", 5, "r1", None),
        ] {
            assert!(service.db().record_erc20_deposit_atomic(&d, None).unwrap());
        }
        (app, service, db, rpc)
    }

    #[tokio::test]
    async fn req_cl_8_a_release_is_recorded_once_and_listed_as_releasing() {
        let (app, _service, _db, _rpc) = released_harness().await;
        let body = sweep_body("op-1", "r1", "polygon:0xa1:3", CLIENT_DEST, "5000000");
        let (status, v) = signed_post(&app, "example", &body, CLIENT_SECRET).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{v}");
        assert_eq!(v["status"], "releasing");
        assert_eq!(v["deposit_id"], "polygon:0xa1:3");
        assert_eq!(v["to"], CLIENT_DEST);
        // The same request again, keys in another order and the address in
        // another case: 200 and the same release.
        let again =
            json!({"amount": "5000000", "to": CLIENT_DEST.to_uppercase().replace("0X", "0x"),
            "deposit_id": "polygon:0xa1:3", "registration_id": "r1", "operation_id": "op-1"})
            .to_string();
        let (status, v2) = signed_post(&app, "example", &again, CLIENT_SECRET).await;
        assert_eq!(status, StatusCode::OK, "{v2}");
        assert_eq!(v2["requested_at"], v["requested_at"]);

        let (_, list) = signed_get(
            &app,
            "example",
            "/evm/clients/example/deposits?status=releasing",
            CLIENT_SECRET,
        )
        .await;
        let list = json_body(&list);
        assert_eq!(list["deposits"].as_array().unwrap().len(), 1);
        assert_eq!(list["deposits"][0]["status"], "releasing");
        assert_eq!(list["deposits"][0]["release"]["operation_id"], "op-1");
        assert_eq!(list["deposits"][0]["release"]["to"], CLIENT_DEST);
        assert_eq!(list["deposits"][0]["release"]["sweeps"], json!([]));
        let (_, held) = signed_get(
            &app,
            "example",
            "/evm/clients/example/deposits",
            CLIENT_SECRET,
        )
        .await;
        let ids: Vec<String> = json_body(&held)["deposits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["polygon:0xc3:0", "polygon:0xd4:5"]);
    }

    #[tokio::test]
    async fn req_cl_8_every_check_answers_its_status_in_order() {
        let (app, service, _db, _rpc) = released_harness().await;
        let post = |body: String| {
            let app = app.clone();
            async move { signed_post(&app, "example", &body, CLIENT_SECRET).await }
        };
        // 401
        let (status, _) = signed_post(
            &app,
            "example",
            &sweep_body("op-x", "r1", "polygon:0xa1:3", CLIENT_DEST, "5000000"),
            b"wrong",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // 400
        for bad in [
            "not json".to_string(),
            json!({"operation_id": "op 1", "registration_id": "r1", "deposit_id": "polygon:0xa1:3", "to": CLIENT_DEST, "amount": "5000000"}).to_string(),
            json!({"operation_id": "op-1", "registration_id": "r1", "deposit_id": "polygon:0xa1:3", "to": CLIENT_DEST, "amount": 5000000}).to_string(),
            sweep_body("op-1", "r1", "polygon:0xa1:3", "0x2222", "5000000"),
            sweep_body("op-1", "r1", "polygon:0xa1:3", CLIENT_DEST, "5e6"),
            sweep_body("op-1", "r1", "0xa1", CLIENT_DEST, "5000000"),
        ] {
            let (status, v) = post(bad.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {v}");
        }
        // 404: unknown deposit, another registration's, not the client's.
        for (reg, dep) in [
            ("r1", "polygon:0xff:0"),
            ("r2", "polygon:0xa1:3"),
            ("r2", "polygon:0xb2:1"),
            ("r1", "base:0xa1:3"),
        ] {
            let (status, v) = post(sweep_body("op-404", reg, dep, CLIENT_DEST, "5000000")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{reg} {dep}: {v}");
        }
        // 422, in order: amount, then destination (a lookalike is refused).
        let (status, v) = post(sweep_body(
            "op-a",
            "r1",
            "polygon:0xa1:3",
            CLIENT_DEST,
            "4999999",
        ))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert!(v["error"].as_str().unwrap().contains("amount"));
        let lookalike = "0x2222000000000000000000000000000000002222";
        let (status, v) = post(sweep_body(
            "op-b",
            "r1",
            "polygon:0xa1:3",
            lookalike,
            "5000000",
        ))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert!(v["error"].as_str().unwrap().contains("destinations"));
        // A deposit in review is not held.
        service
            .db()
            .mark_erc20_deposits_needs_review_for_keys(
                "polygon",
                &["0xd4:5".to_string()],
                "held_sender",
            )
            .unwrap();
        let (status, _) = post(sweep_body(
            "op-c",
            "r1",
            "polygon:0xd4:5",
            CLIENT_DEST,
            "5000000",
        ))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        // 202, then 409 for the operation_id with another body and for
        // another operation_id on the same deposit.
        let (status, _) = post(sweep_body(
            "op-1",
            "r1",
            "polygon:0xa1:3",
            CLIENT_DEST,
            "5000000",
        ))
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, _) = post(sweep_body(
            "op-1",
            "r1",
            "polygon:0xc3:0",
            CLIENT_DEST,
            "5000000",
        ))
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = post(sweep_body(
            "op-2",
            "r1",
            "polygon:0xa1:3",
            CLIENT_DEST,
            "5000000",
        ))
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }
}

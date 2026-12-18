// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
use a2a::A2AError;
use async_trait::async_trait;
use axum::extract::Query;
use axum::http::{HeaderMap, Uri, header};
use serde_json::Value;
use std::collections::HashMap;

/// Service parameters — metadata from HTTP headers or gRPC metadata.
pub type ServiceParams = HashMap<String, Vec<String>>;

/// The major version this build implements (§3.6.2). Minor is accepted
/// unconditionally since nothing here branches on it.
const SUPPORTED_MAJOR_VERSION: u32 = 1;

/// Mirrors a2acli's own `parse_protocol_version`: tolerant of a bare major,
/// extra trailing components, and surrounding whitespace.
fn parse_major_version(value: &str) -> Option<u32> {
    value.trim().split('.').next()?.parse().ok()
}

/// §3.6.2: reject a request whose `A2A-Version` service parameter names an
/// unsupported major version. §3.6.1/§3.6.2 both require an absent value
/// to be interpreted as "0.3", not as "whatever this interface happens to
/// serve" -- so it's rejected here exactly like any other unsupported
/// version, rather than silently processed as this build's version.
///
/// Every protocol binding calls this before dispatching a request, since
/// §3.6.2 applies to each interface the agent exposes.
pub fn check_a2a_version(params: &ServiceParams) -> Result<(), A2AError> {
    let requested = params
        .get("a2a-version")
        .and_then(|v| v.first())
        .map(String::as_str)
        .unwrap_or("0.3");
    match parse_major_version(requested) {
        Some(SUPPORTED_MAJOR_VERSION) => Ok(()),
        _ => Err(A2AError::version_not_supported(requested)),
    }
}

/// Check whether `Content-Type` names a JSON media type (`application/json`
/// or an `application/*+json` subtype such as `application/a2a+json`),
/// case-insensitively and ignoring parameters such as `; charset=utf-8`.
pub(crate) fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let media_type = value.split(';').next().unwrap_or("").trim();
    let Some((ty, subtype)) = media_type.split_once('/') else {
        return false;
    };
    if !ty.eq_ignore_ascii_case("application") {
        return false;
    }
    subtype.eq_ignore_ascii_case("json")
        || (subtype.len() > "+json".len()
            && subtype[subtype.len() - "+json".len()..].eq_ignore_ascii_case("+json"))
}

/// Build [`ServiceParams`] from an axum [`HeaderMap`].
///
/// Header names are normalized to lowercase (axum does this for us), values
/// that aren't valid ASCII are silently skipped, and multi-valued headers
/// produce a `Vec<String>` in insertion order.
pub(crate) fn extract_service_params(headers: &HeaderMap) -> ServiceParams {
    let mut params = ServiceParams::new();
    for (name, value) in headers {
        if let Ok(v) = value.to_str() {
            params
                .entry(name.as_str().to_owned())
                .or_default()
                .push(v.to_owned());
        }
    }
    params
}

/// §3.6.1 lets a client send `A2A-Version` as a query parameter instead of a
/// header, so the query form fills in when the header is absent. Every HTTP
/// binding calls this before [`check_a2a_version`].
pub(crate) fn add_query_version(params: &mut ServiceParams, uri: &Uri) {
    if params.contains_key("a2a-version") {
        return;
    }
    let from_query = Query::<HashMap<String, String>>::try_from_uri(uri)
        .ok()
        .and_then(|Query(query)| {
            query
                .into_iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(a2a::SVC_PARAM_VERSION))
        });
    if let Some((_, version)) = from_query {
        params.insert("a2a-version".to_owned(), vec![version]);
    }
}

/// Authenticated user information.
#[derive(Debug, Clone)]
pub struct User {
    pub name: String,
    pub authenticated: bool,
    pub attributes: HashMap<String, Value>,
}

impl User {
    pub fn authenticated(name: impl Into<String>) -> Self {
        User {
            name: name.into(),
            authenticated: true,
            attributes: HashMap::new(),
        }
    }
}

/// Context for a single request being processed.
pub struct CallContext {
    pub method: String,
    pub service_params: ServiceParams,
    pub tenant: Option<String>,
    pub user: Option<User>,
}

impl CallContext {
    pub fn new(method: impl Into<String>, params: ServiceParams) -> Self {
        CallContext {
            method: method.into(),
            service_params: params,
            tenant: None,
            user: None,
        }
    }
}

/// Server-side interceptor for modifying requests and responses.
#[async_trait]
pub trait CallInterceptor: Send + Sync + 'static {
    async fn before(&self, ctx: &mut CallContext, request: &Value) -> Result<(), A2AError> {
        let _ = (ctx, request);
        Ok(())
    }

    async fn after(
        &self,
        ctx: &CallContext,
        result: &Result<Value, A2AError>,
    ) -> Result<(), A2AError> {
        let _ = (ctx, result);
        Ok(())
    }
}

/// Wraps a [`RequestHandler`](crate::RequestHandler) with interceptors.
pub struct InterceptedHandler<H> {
    pub handler: H,
    pub interceptors: Vec<Box<dyn CallInterceptor>>,
}

impl<H> InterceptedHandler<H> {
    pub fn new(handler: H) -> Self {
        InterceptedHandler {
            handler,
            interceptors: Vec::new(),
        }
    }

    pub fn with_interceptor(mut self, interceptor: impl CallInterceptor) -> Self {
        self.interceptors.push(Box::new(interceptor));
        self
    }
}

/// Server-side logging interceptor.
pub struct LoggingInterceptor;

#[async_trait]
impl CallInterceptor for LoggingInterceptor {
    async fn before(&self, ctx: &mut CallContext, _request: &Value) -> Result<(), A2AError> {
        tracing::info!(method = %ctx.method, "A2A server request");
        Ok(())
    }

    async fn after(
        &self,
        ctx: &CallContext,
        result: &Result<Value, A2AError>,
    ) -> Result<(), A2AError> {
        match result {
            Ok(_) => tracing::info!(method = %ctx.method, "A2A server response"),
            Err(e) => tracing::warn!(method = %ctx.method, error = %e, "A2A server error"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn test_extract_service_params_empty() {
        let headers = HeaderMap::new();
        let params = extract_service_params(&headers);
        assert!(params.is_empty());
    }

    #[test]
    fn test_extract_service_params_basic() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer token-abc"),
        );
        headers.insert("x-tenant-id", HeaderValue::from_static("acme"));

        let params = extract_service_params(&headers);

        assert_eq!(
            params.get("authorization"),
            Some(&vec!["Bearer token-abc".to_string()])
        );
        assert_eq!(params.get("x-tenant-id"), Some(&vec!["acme".to_string()]));
    }

    #[test]
    fn test_extract_service_params_multi_value() {
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", HeaderValue::from_static("10.0.0.1"));
        headers.append("x-forwarded-for", HeaderValue::from_static("10.0.0.2"));

        let params = extract_service_params(&headers);

        assert_eq!(
            params.get("x-forwarded-for"),
            Some(&vec!["10.0.0.1".to_string(), "10.0.0.2".to_string()]),
        );
    }

    #[test]
    fn test_extract_service_params_lowercases_names() {
        let mut headers = HeaderMap::new();
        // HeaderMap normalizes the name to lowercase regardless of casing here.
        headers.insert("Authorization", HeaderValue::from_static("Bearer cased"));
        let params = extract_service_params(&headers);
        assert_eq!(
            params.get("authorization"),
            Some(&vec!["Bearer cased".to_string()])
        );
        assert!(!params.contains_key("Authorization"));
    }

    #[test]
    fn test_extract_service_params_skips_non_ascii_values() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ascii", HeaderValue::from_static("ok"));
        headers.insert(
            "x-binary",
            HeaderValue::from_bytes(&[0xff, 0xfe, 0xfd]).unwrap(),
        );

        let params = extract_service_params(&headers);

        assert_eq!(params.get("x-ascii"), Some(&vec!["ok".to_string()]));
        assert!(
            !params.contains_key("x-binary"),
            "non-ASCII value should be skipped, not produce an empty entry"
        );
    }

    #[test]
    fn test_user_authenticated() {
        let user = User::authenticated("alice");
        assert_eq!(user.name, "alice");
        assert!(user.authenticated);
        assert!(user.attributes.is_empty());
    }

    #[test]
    fn test_call_context_new() {
        let params = ServiceParams::new();
        let ctx = CallContext::new(a2a::jsonrpc::methods::SEND_MESSAGE, params);
        assert_eq!(ctx.method, a2a::jsonrpc::methods::SEND_MESSAGE);
        assert!(ctx.tenant.is_none());
        assert!(ctx.user.is_none());
    }

    #[test]
    fn test_intercepted_handler_new() {
        let handler = "dummy";
        let ih = InterceptedHandler::new(handler);
        assert_eq!(ih.handler, "dummy");
        assert!(ih.interceptors.is_empty());
    }

    #[test]
    fn test_intercepted_handler_with_interceptor() {
        let handler = "dummy";
        let ih = InterceptedHandler::new(handler).with_interceptor(LoggingInterceptor);
        assert_eq!(ih.interceptors.len(), 1);
    }

    struct NoopInterceptor;

    #[async_trait]
    impl CallInterceptor for NoopInterceptor {}

    #[tokio::test]
    async fn test_noop_interceptor_before() {
        let interceptor = NoopInterceptor;
        let mut ctx = CallContext::new("test", ServiceParams::new());
        let result = interceptor.before(&mut ctx, &Value::Null).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_noop_interceptor_after() {
        let interceptor = NoopInterceptor;
        let ctx = CallContext::new("test", ServiceParams::new());
        let result = interceptor.after(&ctx, &Ok(Value::Null)).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_logging_interceptor_before() {
        let interceptor = LoggingInterceptor;
        let mut ctx = CallContext::new(a2a::jsonrpc::methods::SEND_MESSAGE, ServiceParams::new());
        let result = interceptor.before(&mut ctx, &Value::Null).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_logging_interceptor_after_ok() {
        let interceptor = LoggingInterceptor;
        let ctx = CallContext::new(a2a::jsonrpc::methods::SEND_MESSAGE, ServiceParams::new());
        let result = interceptor.after(&ctx, &Ok(Value::Null)).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_logging_interceptor_after_err() {
        let interceptor = LoggingInterceptor;
        let ctx = CallContext::new(a2a::jsonrpc::methods::SEND_MESSAGE, ServiceParams::new());
        let err: Result<Value, A2AError> = Err(A2AError::internal("boom"));
        let result = interceptor.after(&ctx, &err).await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_is_json_content_type_table() {
        for (value, expected) in [
            ("application/json", true),
            ("application/json; charset=utf-8", true),
            ("  application/json  ; charset=utf-8", true),
            ("application/a2a+json", true),
            ("application/vnd.api+json", true),
            ("APPLICATION/VND.API+JSON; charset=utf-8", true),
            ("application/jsonx", false),
            ("application/json5", false),
            ("application/+json", false),
            ("text/plain", false),
            ("application/x-www-form-urlencoded", false),
            ("", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, value.parse().unwrap());
            assert_eq!(is_json_content_type(&headers), expected, "value={value:?}");
        }

        // Missing header
        assert!(!is_json_content_type(&HeaderMap::new()));

        // Non-visible ASCII bytes (to_str() fails)
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            axum::http::HeaderValue::from_bytes(b"application/json\xff").unwrap(),
        );
        assert!(!is_json_content_type(&headers));
    }
}

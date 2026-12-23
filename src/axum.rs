//! A tower layer for axum servers that opens a server span per request and
//! continues an incoming `traceparent`
//!
//! ```
//! # async fn handler() {}
//! let app: axum::Router = axum::Router::new()
//!     .route("/", axum::routing::get(handler))
//!     .layer(tracing_otlp_env::axum::OtelTraceLayer);
//! ```
//!
//! With the feature `client-ip`, put an
//! `axum_trusted_client_ip::ClientIpLayer` outside of this one (a later
//! `.layer()` call) to record the real client behind the reverse proxy as
//! `client.address`. `network.peer.address` is always the TCP peer from
//! `ConnectInfo<SocketAddr>`, i.e. the reverse proxy.

use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use opentelemetry::trace::TraceContextExt as _;
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

/// The layer, see the [module documentation](self)
#[derive(Debug, Clone, Copy, Default)]
pub struct OtelTraceLayer;

impl<S> tower::Layer<S> for OtelTraceLayer {
    type Service = OtelTraceService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        OtelTraceService { inner }
    }
}

/// the service created by [`OtelTraceLayer`]
#[derive(Debug, Clone)]
pub struct OtelTraceService<S> {
    /// the wrapped service
    inner: S,
}

/// the span of one request, with the fields recorded later left empty
fn request_span<B>(req: &http::Request<B>) -> tracing::Span {
    let method = req.method().as_str();
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(axum::extract::MatchedPath::as_str);
    let name = route.map_or_else(|| method.to_owned(), |route| format!("{method} {route}"));
    let span = tracing::info_span!(
        "http_request",
        otel.name = %name,
        otel.kind = "server",
        otel.status_code = tracing::field::Empty,
        http.request.method = %method,
        http.route = tracing::field::Empty,
        http.response.status_code = tracing::field::Empty,
        url.path = %req.uri().path(),
        client.address = tracing::field::Empty,
        network.peer.address = tracing::field::Empty,
    );
    if let Some(route) = route {
        span.record("http.route", route);
    }
    #[cfg(feature = "client-ip")]
    if let Some(axum_trusted_client_ip::ClientIp(ip)) = req.extensions().get() {
        span.record("client.address", tracing::field::display(ip));
    }
    if let Some(axum::extract::ConnectInfo(peer)) = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
    {
        span.record("network.peer.address", tracing::field::display(peer.ip()));
    }
    let parent = crate::http::context_from_headers(req.headers());
    if parent.span().span_context().is_valid() {
        // fails only without the OpenTelemetry layer
        let _ignored: Result<(), _> = span.set_parent(parent);
    }
    span
}

impl<S, B, ResB> tower::Service<http::Request<B>> for OtelTraceService<S>
where
    S: tower::Service<http::Request<B>, Response = http::Response<ResB>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let span = request_span(&req);
        let future = {
            let _entered = span.enter();
            self.inner.call(req)
        };
        Box::pin(async move {
            let result = future.instrument(span.clone()).await;
            match &result {
                Ok(response) => {
                    let status = response.status();
                    span.record("http.response.status_code", status.as_u16());
                    if status.is_server_error() {
                        span.record("otel.status_code", "ERROR");
                    }
                }
                Err(_) => {
                    span.record("otel.status_code", "ERROR");
                }
            }
            result
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use pretty_assertions::assert_eq;
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn continues_incoming_trace() -> Result<(), Box<dyn std::error::Error>> {
        let (subscriber, exporter, provider) = crate::test_support::subscriber();
        let _default = tracing::subscriber::set_default(subscriber);
        let app = axum::Router::new()
            .route(
                "/report/{kind}",
                axum::routing::post(async || http::StatusCode::NO_CONTENT),
            )
            .layer(OtelTraceLayer);
        let mut req = http::Request::builder()
            .method("POST")
            .uri("/report/csp")
            .header(
                "traceparent",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            )
            .body(axum::body::Body::empty())?;
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                4711,
            ))));
        let response = app.oneshot(req).await?;
        assert_eq!(response.status(), http::StatusCode::NO_CONTENT);
        provider.force_flush()?;
        let spans = exporter.get_finished_spans()?;
        let span = spans.first().ok_or("no span exported")?;
        assert_eq!(span.name, "POST /report/{kind}");
        assert_eq!(span.span_kind, opentelemetry::trace::SpanKind::Server);
        assert_eq!(
            span.span_context.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(span.parent_span_id.to_string(), "b7ad6b7169203331");
        let attribute = |key: &str| {
            span.attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.to_string())
        };
        assert_eq!(
            attribute("http.response.status_code").as_deref(),
            Some("204")
        );
        assert_eq!(attribute("http.route").as_deref(), Some("/report/{kind}"));
        assert_eq!(
            attribute("network.peer.address").as_deref(),
            Some("127.0.0.1")
        );
        Ok(())
    }

    #[cfg(feature = "client-ip")]
    #[tokio::test]
    async fn records_client_ip_and_errors() -> Result<(), Box<dyn std::error::Error>> {
        let (subscriber, exporter, provider) = crate::test_support::subscriber();
        let _default = tracing::subscriber::set_default(subscriber);
        let app = axum::Router::new()
            .route(
                "/",
                axum::routing::get(async || http::StatusCode::BAD_GATEWAY),
            )
            .layer(OtelTraceLayer)
            .layer(axum_trusted_client_ip::ClientIpLayer::header(
                http::HeaderName::from_static("x-real-ip"),
            ));
        let mut req = http::Request::builder()
            .uri("/")
            .header("x-real-ip", "203.0.113.9")
            .body(axum::body::Body::empty())?;
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                4711,
            ))));
        let _response = app.oneshot(req).await?;
        provider.force_flush()?;
        let spans = exporter.get_finished_spans()?;
        let span = spans.first().ok_or("no span exported")?;
        let attribute = |key: &str| {
            span.attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.to_string())
        };
        assert_eq!(attribute("client.address").as_deref(), Some("203.0.113.9"));
        assert_eq!(
            span.status,
            opentelemetry::trace::Status::Error {
                description: "".into()
            }
        );
        Ok(())
    }
}

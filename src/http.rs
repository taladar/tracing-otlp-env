//! Trace context in HTTP headers (`traceparent`, `tracestate`, `baggage`)
//!
//! For HTTP clients such as reqwest, which take an [`http::HeaderMap`]:
//!
//! ```ignore
//! let response = client
//!     .get(url)
//!     .headers(tracing_otlp_env::http::current_context_headers())
//!     .send()
//!     .await?;
//! ```

use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::TraceContextExt as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

/// Adds the trace context of the current span to `headers`
///
/// Does nothing without a valid current context (no OpenTelemetry layer, or
/// outside of all spans).
pub fn inject_current_context(headers: &mut http::HeaderMap) {
    let context = tracing::Span::current().context();
    if context.span().span_context().is_valid() {
        crate::propagator()
            .inject_context(&context, &mut opentelemetry_http::HeaderInjector(headers));
    }
}

/// The trace context of the current span as headers, empty without a valid
/// current context
#[must_use]
pub fn current_context_headers() -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    inject_current_context(&mut headers);
    headers
}

/// The trace context from incoming request headers, an empty context if
/// there is no valid `traceparent`
#[must_use]
pub fn context_from_headers(headers: &http::HeaderMap) -> opentelemetry::Context {
    crate::propagator().extract(&opentelemetry_http::HeaderExtractor(headers))
}

#[cfg(test)]
mod test {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let (subscriber, _exporter, _provider) = crate::test_support::subscriber();
        let (headers, trace_id) = tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("client");
            let _entered = span.enter();
            (
                current_context_headers(),
                span.context().span().span_context().trace_id(),
            )
        });
        assert!(headers.contains_key("traceparent"), "no traceparent header");
        let context = context_from_headers(&headers);
        assert_eq!(context.span().span_context().trace_id(), trace_id);
        Ok(())
    }

    #[test]
    fn nothing_without_layer() {
        let headers = tracing::subscriber::with_default(tracing_subscriber::registry(), || {
            let span = tracing::info_span!("client");
            let _entered = span.enter();
            current_context_headers()
        });
        assert!(headers.is_empty(), "headers without a layer: {headers:?}");
    }
}

#![doc = include_str!("../README.md")]

use std::collections::HashMap;
use std::time::Duration;

use opentelemetry::propagation::{TextMapCompositePropagator, TextMapPropagator as _};
use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::Layer as _;

#[cfg(feature = "axum")]
pub mod axum;
pub mod command;
#[cfg(feature = "http")]
pub mod http;
pub mod log;
#[cfg(feature = "sqlx")]
pub mod sqlx;

/// how long dropping the [`OtelGuard`] waits for the remaining spans to be
/// exported
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// the environment variables of the trace context, from the OpenTelemetry
/// specification "Environment Variables as Context Propagation Carriers"
pub const CONTEXT_ENV_VARS: [&str; 3] = ["TRACEPARENT", "TRACESTATE", "BAGGAGE"];

/// Error type for tracing-otlp-env
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// the filter in the filter environment variable could not be parsed
    #[error("error parsing the filter in {0}: {1}")]
    FilterParse(String, tracing_subscriber::filter::ParseError),
    /// the OTLP exporter could not be created
    #[error("error creating the OTLP exporter: {0}")]
    Exporter(#[from] opentelemetry_otlp::ExporterBuildError),
}

/// Keeps the tracer provider alive and exports the remaining spans when it is
/// dropped
///
/// Keep it in a variable in `main` until the program ends. Dropping it shuts
/// the provider down, which exports all finished spans, waiting up to five
/// seconds. Spans still open at that point are lost, as are all spans when
/// the program ends with [`std::process::exit`] without dropping the guard.
#[derive(Debug)]
#[must_use = "dropping the guard immediately shuts the tracer provider down"]
pub struct OtelGuard {
    /// the provider, `None` when the export is not active
    provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
}

impl OtelGuard {
    /// whether spans are exported
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.provider.is_some()
    }
}

impl Drop for OtelGuard {
    fn drop(&mut self) {
        if let Some(provider) = self.provider.take()
            && let Err(error) = provider.shutdown_with_timeout(SHUTDOWN_TIMEOUT)
        {
            tracing::warn!(%error, "error shutting down the OpenTelemetry tracer provider");
        }
    }
}

/// Whether the environment asks for a trace export
///
/// That is the case when `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` or
/// `OTEL_EXPORTER_OTLP_ENDPOINT` is set and neither `OTEL_SDK_DISABLED` is
/// `true` nor `OTEL_TRACES_EXPORTER` is `none`.
#[must_use]
pub fn export_requested(lookup: impl Fn(&str) -> Option<String>) -> bool {
    let set = |name: &str| lookup(name).is_some_and(|value| !value.trim().is_empty());
    let is = |name: &str, expected: &str| {
        lookup(name).is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
    };
    (set("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") || set("OTEL_EXPORTER_OTLP_ENDPOINT"))
        && !is("OTEL_SDK_DISABLED", "true")
        && !is("OTEL_TRACES_EXPORTER", "none")
}

/// looks up an environment variable, `None` if it is unset or not UTF-8
fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// the resource describing this program: `service.name` and
/// `service.version` from the program, overridden by `OTEL_RESOURCE_ATTRIBUTES`
/// and `OTEL_SERVICE_NAME`
fn resource(
    service_name: &str,
    service_version: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> opentelemetry_sdk::Resource {
    let mut builder = opentelemetry_sdk::Resource::builder_empty()
        .with_detector(Box::new(
            opentelemetry_sdk::resource::TelemetryResourceDetector,
        ))
        .with_attributes([
            opentelemetry::KeyValue::new("service.name", service_name.to_owned()),
            opentelemetry::KeyValue::new("service.version", service_version.to_owned()),
            opentelemetry::KeyValue::new("process.pid", i64::from(std::process::id())),
        ])
        .with_detector(Box::new(
            opentelemetry_sdk::resource::EnvResourceDetector::new(),
        ));
    if let Some(name) = lookup("OTEL_SERVICE_NAME").filter(|name| !name.trim().is_empty()) {
        builder = builder.with_service_name(name);
    }
    builder.build()
}

/// the filter for the OpenTelemetry layer from the given environment
/// variable, `INFO` by default
fn filter(
    filter_env_var: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<tracing_subscriber::EnvFilter, Error> {
    tracing_subscriber::EnvFilter::builder()
        .with_default_directive(tracing_subscriber::filter::LevelFilter::INFO.into())
        .parse(lookup(filter_env_var).unwrap_or_default())
        .map_err(|error| Error::FilterParse(filter_env_var.to_owned(), error))
}

/// builds the OpenTelemetry layer for the given provider
fn layer_for<S>(
    provider: &opentelemetry_sdk::trace::SdkTracerProvider,
    filter: tracing_subscriber::EnvFilter,
) -> impl tracing_subscriber::Layer<S> + use<S>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    tracing_opentelemetry::layer()
        .with_tracer(provider.tracer("tracing-otlp-env"))
        .with_filter(filter)
}

/// Sets up the OpenTelemetry trace export from the standard `OTEL_*`
/// environment variables
///
/// When [`export_requested`] is false, this returns `None` as the layer and
/// starts nothing, so a program can call this unconditionally. Otherwise it
/// returns a layer for the `tracing_subscriber` registry that exports the
/// spans via OTLP over HTTP/protobuf to the configured endpoint, e.g.
/// `OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318`. The usual variables
/// for headers, timeout, sampler (`OTEL_TRACES_SAMPLER`, default
/// `parentbased_always_on`) and resource attributes apply. gRPC is not
/// supported.
///
/// `service_name` and `service_version` are the defaults for the resource,
/// `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` take precedence. The
/// layer has its own filter, read from the environment variable
/// `filter_env_var` (`EnvFilter` syntax) with a default of `INFO`, so that
/// libraries do not export their trace level spans.
///
/// This also sets the global tracer provider and the global propagator (W3C
/// trace context and baggage) for libraries that use them.
///
/// # Errors
///
/// fails if the filter can not be parsed or the exporter can not be created
pub fn init<S>(
    service_name: &str,
    service_version: &str,
    filter_env_var: &str,
) -> Result<
    (
        Option<impl tracing_subscriber::Layer<S> + use<S>>,
        OtelGuard,
    ),
    Error,
>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    opentelemetry::global::set_text_map_propagator(propagator());
    if !export_requested(env_lookup) {
        return Ok((None, OtelGuard { provider: None }));
    }
    let filter = filter(filter_env_var, env_lookup)?;
    let exporter = {
        use opentelemetry_otlp::WithExportConfig as _;
        opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_protocol(opentelemetry_otlp::Protocol::HttpBinary)
            .build()?
    };
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_resource(resource(service_name, service_version, env_lookup))
        .with_batch_exporter(exporter)
        .build();
    opentelemetry::global::set_tracer_provider(provider.clone());
    let layer = layer_for(&provider, filter);
    Ok((
        Some(layer),
        OtelGuard {
            provider: Some(provider),
        },
    ))
}

/// the propagator for W3C trace context and baggage
#[must_use]
pub fn propagator() -> TextMapCompositePropagator {
    TextMapCompositePropagator::new(vec![
        Box::new(opentelemetry_sdk::propagation::TraceContextPropagator::new()),
        Box::new(opentelemetry_sdk::propagation::BaggagePropagator::new()),
    ])
}

/// Reads the trace context from `TRACEPARENT`, `TRACESTATE` and `BAGGAGE`
/// using the given lookup
///
/// Returns an empty context if there is no valid `TRACEPARENT`.
#[must_use]
pub fn context_from(lookup: impl Fn(&str) -> Option<String>) -> opentelemetry::Context {
    let values: HashMap<String, String> = CONTEXT_ENV_VARS
        .iter()
        .filter_map(|name| Some((name.to_ascii_lowercase(), lookup(name)?)))
        .collect();
    propagator().extract(&values)
}

/// Reads the trace context from the environment variables `TRACEPARENT`,
/// `TRACESTATE` and `BAGGAGE`
///
/// This is how a program started by another traced program (a shell script,
/// PHP, Jenkins, ...) continues its trace.
#[must_use]
pub fn context_from_env() -> opentelemetry::Context {
    context_from(env_lookup)
}

/// Makes the trace context from the environment the parent of `span`
///
/// Call this on the root span of `main` before entering it. Without a valid
/// `TRACEPARENT` or without the OpenTelemetry layer this does nothing.
pub fn set_parent_from_env(span: &tracing::Span) {
    let context = context_from_env();
    if context.span().span_context().is_valid() {
        // fails only without the OpenTelemetry layer, then there is nothing
        // to continue anyway
        let _ignored: Result<(), _> = span.set_parent(context);
    }
}

/// The current trace context as environment variables for a child process
///
/// Returns `None` if the current span has no valid OpenTelemetry context
/// (no layer, or outside of all spans). Otherwise the values for all of
/// [`CONTEXT_ENV_VARS`], `None` for those that are empty.
#[must_use]
pub fn current_context_env() -> Option<Vec<(&'static str, Option<String>)>> {
    let context = tracing::Span::current().context();
    if !context.span().span_context().is_valid() {
        return None;
    }
    let mut values = HashMap::new();
    propagator().inject_context(&context, &mut values);
    Some(
        CONTEXT_ENV_VARS
            .iter()
            .map(|name| {
                (
                    *name,
                    values
                        .remove(&name.to_ascii_lowercase())
                        .filter(|value| !value.is_empty()),
                )
            })
            .collect(),
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    //! an in-memory exporter for tests

    use super::*;

    /// a subscriber with an OpenTelemetry layer exporting synchronously into
    /// memory, and the exporter to read the spans back
    pub(crate) fn subscriber() -> (
        impl tracing::Subscriber
        + for<'span> tracing_subscriber::registry::LookupSpan<'span>
        + Send
        + Sync,
        opentelemetry_sdk::trace::InMemorySpanExporter,
        opentelemetry_sdk::trace::SdkTracerProvider,
    ) {
        use tracing_subscriber::layer::SubscriberExt as _;
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry().with(layer_for(
            &provider,
            tracing_subscriber::EnvFilter::new("trace"),
        ));
        (subscriber, exporter, provider)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use pretty_assertions::assert_eq;

    /// an environment lookup from a list of pairs
    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn export_only_with_endpoint() {
        assert!(!export_requested(env(&[])), "no endpoint");
        assert!(
            export_requested(env(&[(
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "http://127.0.0.1:4318"
            )])),
            "generic endpoint"
        );
        assert!(
            export_requested(env(&[(
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "http://127.0.0.1:4318/v1/traces"
            )])),
            "traces endpoint"
        );
        assert!(
            !export_requested(env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", " ")])),
            "empty endpoint"
        );
        assert!(
            !export_requested(env(&[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318"),
                ("OTEL_SDK_DISABLED", "TRUE"),
            ])),
            "SDK disabled"
        );
        assert!(
            !export_requested(env(&[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318"),
                ("OTEL_TRACES_EXPORTER", "none"),
            ])),
            "traces exporter none"
        );
    }

    #[test]
    fn resource_prefers_environment() {
        let get = |resource: &opentelemetry_sdk::Resource, key: &'static str| {
            resource
                .get(&opentelemetry::Key::from_static_str(key))
                .map(|value| value.to_string())
        };
        let r = resource("tool", "1.2.3", env(&[]));
        assert_eq!(get(&r, "service.name").as_deref(), Some("tool"));
        assert_eq!(get(&r, "service.version").as_deref(), Some("1.2.3"));
        let r = resource("tool", "1.2.3", env(&[("OTEL_SERVICE_NAME", "renamed")]));
        assert_eq!(get(&r, "service.name").as_deref(), Some("renamed"));
    }

    #[test]
    fn invalid_filter_is_an_error() {
        assert!(
            filter("TOOL_OTLP_LOG", env(&[("TOOL_OTLP_LOG", "=[")])).is_err(),
            "invalid filter accepted"
        );
    }

    #[test]
    fn context_from_traceparent() {
        let context = context_from(env(&[
            (
                "TRACEPARENT",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            ),
            ("TRACESTATE", "vendor=value"),
        ]));
        let span = context.span();
        let span_context = span.span_context();
        assert!(span_context.is_valid(), "context not valid");
        assert_eq!(
            span_context.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(span_context.span_id().to_string(), "b7ad6b7169203331");
        assert_eq!(span_context.trace_state().header(), "vendor=value");
    }

    #[test]
    fn no_context_without_traceparent() {
        let context = context_from(env(&[("TRACESTATE", "vendor=value")]));
        assert!(
            !context.span().span_context().is_valid(),
            "context without traceparent"
        );
    }

    #[test]
    fn parent_from_environment_and_back() -> Result<(), Box<dyn std::error::Error>> {
        let (subscriber, exporter, provider) = test_support::subscriber();
        let env_values = tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("root");
            let parent = context_from(env(&[(
                "TRACEPARENT",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            )]));
            let _ignored: Result<(), _> = span.set_parent(parent);
            let _entered = span.enter();
            current_context_env()
        });
        provider.force_flush()?;
        let spans = exporter.get_finished_spans()?;
        let root = spans.first().ok_or("no span exported")?;
        assert_eq!(
            root.span_context.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(root.parent_span_id.to_string(), "b7ad6b7169203331");
        let env_values = env_values.ok_or("no context for the child")?;
        let traceparent = env_values
            .iter()
            .find(|(name, _)| *name == "TRACEPARENT")
            .and_then(|(_, value)| value.clone())
            .ok_or("no TRACEPARENT")?;
        assert_eq!(
            traceparent,
            format!(
                "00-0af7651916cd43dd8448eb211c80319c-{}-01",
                root.span_context.span_id()
            )
        );
        Ok(())
    }

    #[test]
    fn no_child_context_without_layer() {
        let subscriber = tracing_subscriber::registry();
        let env_values = tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("root");
            let _entered = span.enter();
            current_context_env()
        });
        assert_eq!(env_values, None);
    }
}

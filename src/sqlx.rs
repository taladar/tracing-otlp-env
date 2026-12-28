//! Client spans for the queries of [sqlx](https://docs.rs/sqlx)
//!
//! sqlx creates no spans of its own. After each statement it logs an event
//! with the target `sqlx::query` (at `DEBUG` by default, slow statements at
//! the level configured with `log_slow_statements`) that holds the SQL with
//! its placeholders (never the bound values), the number of rows and the
//! elapsed time. This layer turns each such event into a client span that
//! ends at the time of the event and starts `elapsed` earlier, as a child of
//! the closest enclosing span that is exported via OpenTelemetry. Spans the
//! OpenTelemetry layer filtered out (e.g. debug level spans of a library) are
//! skipped. A query outside of any exported span creates no span, so that
//! e.g. a periodic background task without a span of its own does not
//! produce a trace for every query.
//!
//! ```no_run
//! use tracing_subscriber::layer::SubscriberExt as _;
//! use tracing_subscriber::util::SubscriberInitExt as _;
//!
//! # fn main() -> Result<(), tracing_otlp_env::Error> {
//! let (otel_layer, _otel_guard) =
//!     tracing_otlp_env::init("my-service", env!("CARGO_PKG_VERSION"), "MY_SERVICE_OTLP_LOG")?;
//! tracing_subscriber::registry()
//!     .with(otel_layer)
//!     .with(tracing_otlp_env::sqlx::layer("postgresql"))
//!     .init();
//! # Ok(())
//! # }
//! ```
//!
//! The statement events have to be enabled in sqlx (the default, unless
//! `log_statements` was set to `Off` in the connect options). The layer
//! enables the `sqlx::query` target for itself, independent of the filters of
//! the other layers.

use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use opentelemetry::trace::{Span as _, SpanKind, TraceContextExt as _, Tracer as _};
use tracing_subscriber::Layer as _;

/// the target of the statement events of sqlx
const SQLX_QUERY_TARGET: &str = "sqlx::query";

/// Returns the layer that turns sqlx statement events into client spans
///
/// `db_system` is the value for the `db.system.name` attribute, e.g.
/// `postgresql`, `mysql`, `mariadb` or `sqlite`. Returns `None` if the
/// environment does not ask for a trace export (see
/// [`export_requested`](crate::export_requested)), so that, like the layer of
/// [`init`](crate::init), it can be added unconditionally. The spans are
/// created with the global tracer provider, which [`init`](crate::init) sets.
#[must_use]
pub fn layer<S>(db_system: &'static str) -> Option<impl tracing_subscriber::Layer<S> + use<S>>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    crate::export_requested(crate::env_lookup).then(|| filtered(SqlxQueryLayer::new(db_system)))
}

/// the layer with a filter that only lets the statement events of sqlx
/// through to it
fn filtered<S>(layer: SqlxQueryLayer) -> impl tracing_subscriber::Layer<S> + use<S>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    layer.with_filter(
        tracing_subscriber::filter::Targets::new()
            .with_target(SQLX_QUERY_TARGET, tracing::Level::TRACE),
    )
}

/// The layer, see the [module documentation](self)
struct SqlxQueryLayer {
    /// the value of the `db.system.name` attribute
    db_system: &'static str,
    /// the tracer, taken from the global tracer provider on first use so
    /// that the layer can be created before [`init`](crate::init) sets it
    tracer: OnceLock<opentelemetry::global::BoxedTracer>,
    /// the dispatcher this layer is part of, to look up spans unfiltered
    dispatch: OnceLock<tracing::dispatcher::WeakDispatch>,
}

impl std::fmt::Debug for SqlxQueryLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqlxQueryLayer")
            .field("db_system", &self.db_system)
            .finish_non_exhaustive()
    }
}

impl SqlxQueryLayer {
    /// creates the layer, using the global tracer provider
    const fn new(db_system: &'static str) -> Self {
        Self {
            db_system,
            tracer: OnceLock::new(),
            dispatch: OnceLock::new(),
        }
    }

    /// the tracer to create the spans with
    fn tracer(&self) -> &opentelemetry::global::BoxedTracer {
        self.tracer
            .get_or_init(|| opentelemetry::global::tracer("tracing-otlp-env"))
    }
}

/// The fields of a sqlx statement event
#[derive(Debug, Default)]
struct QueryFields {
    /// the first words of the statement, with ` …` appended if there are more
    summary: Option<String>,
    /// the whole statement if the summary is shortened, otherwise empty
    statement: Option<String>,
    /// the number of rows returned
    rows_returned: Option<u64>,
    /// the number of rows affected
    rows_affected: Option<u64>,
    /// the time the statement took, in seconds
    elapsed_secs: Option<f64>,
    /// the message, only set for slow statements
    message: Option<String>,
}

impl tracing::field::Visit for QueryFields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "summary" => self.summary = Some(value.to_owned()),
            "db.statement" => self.statement = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        match field.name() {
            "rows_returned" => self.rows_returned = Some(value),
            "rows_affected" => self.rows_affected = Some(value),
            _ => {}
        }
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        if field.name() == "elapsed_secs" {
            self.elapsed_secs = Some(value);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        // the message is a format_args, the other fields are typed
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        }
    }
}

/// the word after the first occurrence of `keyword` (ignoring case)
fn word_after<'text>(
    keyword: &str,
    mut words: std::str::SplitWhitespace<'text>,
) -> Option<&'text str> {
    words
        .by_ref()
        .find(|word| word.eq_ignore_ascii_case(keyword))
        .and_then(|_keyword| words.next())
}

/// The operation and the table of a statement, guessed from its first words
///
/// The OpenTelemetry semantic conventions name a database span
/// `{operation} {table}`, e.g. `SELECT users`. This only looks at the first
/// keyword and the word after `FROM` (`SELECT`, `DELETE`), `INTO` (`INSERT`)
/// or the keyword itself (`UPDATE`), which is right for simple statements and
/// leaves the table out for everything else.
fn operation_and_table(text: &str) -> (Option<String>, Option<String>) {
    let mut words = text.split_whitespace();
    let Some(operation) = words.next().map(str::to_ascii_uppercase) else {
        return (None, None);
    };
    let table = match operation.as_str() {
        "SELECT" | "DELETE" => word_after("FROM", words),
        "INSERT" => word_after("INTO", words),
        "UPDATE" => words.next(),
        _ => None,
    }
    .map(|table| {
        table
            .trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
            .to_owned()
    })
    .filter(|table| !table.is_empty());
    (Some(operation), table)
}

impl QueryFields {
    /// the span name, `{operation} {table}` if those can be guessed, else
    /// the summary of sqlx (the first words) without the ` …` sqlx appends
    fn name(&self, operation: Option<&str>, table: Option<&str>) -> String {
        match (operation, table) {
            (Some(operation), Some(table)) => format!("{operation} {table}"),
            (Some(operation), None) => operation.to_owned(),
            _ => self
                .summary
                .as_deref()
                .map(|summary| summary.trim_end_matches('…').trim_end())
                .filter(|summary| !summary.is_empty())
                .unwrap_or("query")
                .to_owned(),
        }
    }

    /// the whole statement: sqlx only logs it separately if the summary is
    /// shortened
    fn query_text(&self) -> Option<String> {
        self.statement
            .as_deref()
            .map(str::trim)
            .filter(|statement| !statement.is_empty())
            .or(self.summary.as_deref())
            .map(ToOwned::to_owned)
    }
}

/// the OpenTelemetry context of the closest span, starting at `id` and
/// walking up its parents, that is exported via OpenTelemetry
fn exported_context<S>(
    dispatch: &tracing::Dispatch,
    subscriber: &S,
    id: &tracing::span::Id,
) -> Option<opentelemetry::Context>
where
    S: for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    let mut next = Some(id.clone());
    while let Some(id) = next {
        if let Some(context) = tracing_opentelemetry::get_otel_context(&id, dispatch)
            && context.span().span_context().is_valid()
        {
            return Some(context);
        }
        next = subscriber
            .span(&id)
            .and_then(|span| span.parent().map(|parent| parent.id()));
    }
    None
}

impl<S> tracing_subscriber::Layer<S> for SqlxQueryLayer
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    fn on_register_dispatch(&self, subscriber: &tracing::Dispatch) {
        // only the first registration counts, a layer belongs to one
        // subscriber
        let _ignored: Result<(), _> = self.dispatch.set(subscriber.downgrade());
    }

    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != SQLX_QUERY_TARGET {
            return;
        }
        let end = SystemTime::now();
        // the context passed to on_event is filtered by this layer's filter,
        // which disables all spans, so look the spans up in the unfiltered
        // registry of the dispatcher instead; the default dispatcher can not
        // be used here, tracing blocks re-entering it while it dispatches
        let Some(dispatch) = self
            .dispatch
            .get()
            .and_then(tracing::dispatcher::WeakDispatch::upgrade)
        else {
            return;
        };
        let Some(subscriber) = dispatch.downcast_ref::<S>() else {
            return;
        };
        let id = if let Some(id) = event.parent() {
            id.clone()
        } else if event.is_contextual()
            && let Some(id) = dispatch.current_span().id()
        {
            id.clone()
        } else {
            return;
        };
        let Some(parent) = exported_context(&dispatch, subscriber, &id) else {
            return;
        };
        let mut fields = QueryFields::default();
        event.record(&mut fields);
        let elapsed = fields
            .elapsed_secs
            .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
            .unwrap_or_default();
        let start = end.checked_sub(elapsed).unwrap_or(end);
        let text = fields.query_text();
        let (operation, table) = text.as_deref().map(operation_and_table).unwrap_or_default();
        let name = fields.name(operation.as_deref(), table.as_deref());
        let mut attributes = vec![opentelemetry::KeyValue::new(
            "db.system.name",
            self.db_system,
        )];
        if let Some(text) = text {
            attributes.push(opentelemetry::KeyValue::new("db.query.text", text));
        }
        if let Some(operation) = operation {
            attributes.push(opentelemetry::KeyValue::new("db.operation.name", operation));
        }
        if let Some(table) = table {
            attributes.push(opentelemetry::KeyValue::new("db.collection.name", table));
        }
        if let Some(rows) = fields
            .rows_returned
            .and_then(|rows| i64::try_from(rows).ok())
        {
            attributes.push(opentelemetry::KeyValue::new(
                "db.response.returned_rows",
                rows,
            ));
        }
        if let Some(rows) = fields
            .rows_affected
            .and_then(|rows| i64::try_from(rows).ok())
        {
            attributes.push(opentelemetry::KeyValue::new("sqlx.rows_affected", rows));
        }
        if let Some(message) = fields.message {
            attributes.push(opentelemetry::KeyValue::new("sqlx.message", message));
        }
        let tracer = self.tracer();
        let mut span = tracer
            .span_builder(name)
            .with_kind(SpanKind::Client)
            .with_start_time(start)
            .with_attributes(attributes)
            .start_with_context(tracer, &parent);
        span.end_with_timestamp(end);
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use pretty_assertions::assert_eq;
    use tracing_subscriber::layer::SubscriberExt as _;

    /// a sqlx statement event as sqlx 0.9 logs it
    fn query_event(summary: &str, statement: &str, elapsed_secs: f64) {
        tracing::debug!(
            target: "sqlx::query",
            summary,
            db.statement = statement,
            rows_affected = 0_u64,
            rows_returned = 2_u64,
            elapsed_secs,
        );
    }

    #[test]
    fn operation_and_table_of_simple_statements() {
        let guess = |text: &str| {
            let (operation, table) = operation_and_table(text);
            (operation.unwrap_or_default(), table.unwrap_or_default())
        };
        let pair = |operation: &str, table: &str| (operation.to_owned(), table.to_owned());
        assert_eq!(
            guess("SELECT id as \"id: UserId\", login FROM users LEFT JOIN x"),
            pair("SELECT", "users")
        );
        assert_eq!(
            guess("select count(*) from public.sessions where id = $1"),
            pair("SELECT", "public.sessions")
        );
        assert_eq!(
            guess("INSERT INTO sessions\n (id, session) SELECT $1, $2"),
            pair("INSERT", "sessions")
        );
        assert_eq!(guess("UPDATE \"users\" SET x = 1"), pair("UPDATE", "users"));
        assert_eq!(
            guess("DELETE FROM sessions WHERE x"),
            pair("DELETE", "sessions")
        );
        assert_eq!(
            guess("WITH a AS (SELECT 1) SELECT * FROM a"),
            pair("WITH", "")
        );
        assert_eq!(guess("BEGIN"), pair("BEGIN", ""));
        assert_eq!(guess("   "), pair("", ""));
    }

    #[test]
    fn query_becomes_child_of_exported_span() -> Result<(), Box<dyn std::error::Error>> {
        use opentelemetry::trace::TracerProvider as _;
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let sqlx_layer = SqlxQueryLayer::new("postgresql");
        let _ignored = sqlx_layer
            .tracer
            .set(opentelemetry::global::BoxedTracer::new(Box::new(
                provider.tracer("test"),
            )));
        // the OpenTelemetry layer exports INFO spans only, so the debug span
        // in between is skipped
        let subscriber = tracing_subscriber::registry()
            .with(crate::layer_for(
                &provider,
                tracing_subscriber::EnvFilter::new("info"),
            ))
            .with(filtered(sqlx_layer));
        tracing::subscriber::with_default(subscriber, || {
            // no exported span around it: no span
            query_event("SELECT 1", "", 0.001);
            let request = tracing::info_span!("request");
            let _request = request.enter();
            let inner = tracing::debug_span!("not_exported");
            let _inner = inner.enter();
            query_event(
                "SELECT id, login FROM …",
                "\n\nSELECT id, login FROM users WHERE id = $1\n",
                0.25,
            );
            query_event("SELECT 1", "", 0.001);
        });
        provider.force_flush()?;
        let spans = exporter.get_finished_spans()?;
        let request = spans
            .iter()
            .find(|span| span.name == "request")
            .ok_or("no request span")?;
        let queries: Vec<_> = spans
            .iter()
            .filter(|span| span.span_kind == SpanKind::Client)
            .collect();
        assert_eq!(queries.len(), 2, "one span per query inside the request");
        let query = queries.first().ok_or("no query span")?;
        assert_eq!(query.name, "SELECT users");
        assert_eq!(query.parent_span_id, request.span_context.span_id());
        assert_eq!(
            query.span_context.trace_id(),
            request.span_context.trace_id()
        );
        let attribute = |key: &str| {
            query
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.to_string())
        };
        assert_eq!(attribute("db.system.name").as_deref(), Some("postgresql"));
        assert_eq!(
            attribute("db.query.text").as_deref(),
            Some("SELECT id, login FROM users WHERE id = $1")
        );
        assert_eq!(attribute("db.response.returned_rows").as_deref(), Some("2"));
        let duration = query.end_time.duration_since(query.start_time)?;
        assert_eq!(duration, Duration::from_millis(250));
        let short = queries.get(1).ok_or("no second query span")?;
        assert_eq!(short.name, "SELECT");
        assert_eq!(
            short
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == "db.query.text")
                .map(|kv| kv.value.to_string())
                .as_deref(),
            Some("SELECT 1")
        );
        Ok(())
    }
}

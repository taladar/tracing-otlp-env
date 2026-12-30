//! The trace ID in the log output of a program
//!
//! With the trace ID in the logs, a log viewer can link a log line to its
//! trace and a trace to its log lines. There is one adapter per kind of log
//! output, both independent of how the log layer filters or formats spans:
//!
//! - [`TraceIdWriter`] for the text formats of `tracing_subscriber::fmt`
//!   appends ` trace_id=<32 hex digits>` to each event
//! - [`TraceIdFields`] for layers that store the fields of spans, such as
//!   `tracing_journald`, where events then get the field `F_TRACE_ID`
//!
//! Events outside of an entered, exported span have no trace ID and stay as
//! they are, as do all events without an active export. The layer from
//! [`init`](crate::init) has to be added to the registry before the log
//! layers.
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
//!     .with(
//!         tracing_subscriber::fmt::layer()
//!             .with_writer(tracing_otlp_env::log::TraceIdWriter::new(std::io::stdout)),
//!     )
//!     .init();
//! # Ok(())
//! # }
//! ```

use std::io::Write;

use opentelemetry::trace::TraceContextExt as _;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::Context;

/// The trace ID of the current span as 32 lower case hex digits
///
/// Returns `None` outside of all exported spans or without an active export.
/// Use it for output that does not go through `tracing`.
#[must_use]
pub fn current_trace_id() -> Option<String> {
    opentelemetry::Context::map_current(|context| {
        let span = context.span();
        let span_context = span.span_context();
        span_context
            .is_valid()
            .then(|| span_context.trace_id().to_string())
    })
}

/// Wraps the writer of a `tracing_subscriber::fmt` layer and appends
/// ` trace_id=<id>` to each event
///
/// It relies on the layer writing each event with a single `write_all`, and
/// is meant for the text formats. It would break the JSON format.
#[derive(Debug, Clone, Copy, Default)]
pub struct TraceIdWriter<M> {
    /// the wrapped writer factory
    inner: M,
}

impl<M> TraceIdWriter<M> {
    /// wraps a writer factory, e.g. `std::io::stdout` or a file appender
    pub const fn new(inner: M) -> Self {
        Self { inner }
    }
}

impl<'writer, M> MakeWriter<'writer> for TraceIdWriter<M>
where
    M: MakeWriter<'writer>,
{
    type Writer = EventWriter<M::Writer>;

    fn make_writer(&'writer self) -> Self::Writer {
        EventWriter {
            inner: self.inner.make_writer(),
            trace_id: current_trace_id(),
        }
    }

    fn make_writer_for(&'writer self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        EventWriter {
            inner: self.inner.make_writer_for(meta),
            trace_id: current_trace_id(),
        }
    }
}

/// The writer for a single event, created by [`TraceIdWriter`]
#[derive(Debug)]
pub struct EventWriter<W> {
    /// the wrapped writer
    inner: W,
    /// the trace ID to append, if any
    trace_id: Option<String>,
}

impl<W: Write> Write for EventWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match (&self.trace_id, buf.strip_suffix(b"\n")) {
            (Some(trace_id), Some(event)) => {
                // in one piece, so lines of several threads or processes
                // do not mix
                let mut line = event.to_vec();
                line.extend_from_slice(b" trace_id=");
                line.extend_from_slice(trace_id.as_bytes());
                line.push(b'\n');
                self.inner.write_all(&line)
            }
            _ => self.inner.write_all(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Wraps a layer that stores the fields of spans, such as
/// `tracing_journald::Layer`, and records the field `trace_id` on the
/// outermost span of each trace
///
/// The wrapped layer sees the field as if the span had recorded it, so its
/// events carry it like every other span field. `tracing_journald` writes it
/// as `F_TRACE_ID`. Filter the wrapped layer from the outside
/// (`TraceIdFields::new(layer).with_filter(filter)`). Spans the filter
/// disables are skipped, then the outermost enabled span gets the field.
#[derive(Debug, Clone, Copy, Default)]
pub struct TraceIdFields<L> {
    /// the wrapped layer
    inner: L,
}

impl<L> TraceIdFields<L> {
    /// wraps a layer
    pub const fn new(inner: L) -> Self {
        Self { inner }
    }
}

/// marks a span whose trace ID was recorded
struct TraceIdRecorded;

/// calls `f` with a record of the single field `trace_id`
fn with_trace_id_record(trace_id: &str, f: impl FnOnce(&tracing::span::Record<'_>)) {
    /// only provides the metadata for the field, never used for a span
    static CALLSITE: tracing::callsite::DefaultCallsite = {
        /// the metadata with the field
        static META: tracing::Metadata<'static> = tracing::metadata! {
            name: "trace_id",
            target: module_path!(),
            level: tracing::Level::ERROR,
            fields: &["trace_id"],
            callsite: &CALLSITE,
            kind: tracing::metadata::Kind::SPAN,
        };
        tracing::callsite::DefaultCallsite::new(&META)
    };
    let fields = tracing::callsite::Callsite::metadata(&CALLSITE).fields();
    if let Some(field) = fields.field("trace_id") {
        let value: &dyn tracing::Value = &trace_id;
        let values = [(&field, Some(value))];
        f(&tracing::span::Record::new(&fields.value_set(&values)));
    }
}

impl<S, L> tracing_subscriber::Layer<S> for TraceIdFields<L>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
    L: tracing_subscriber::Layer<S>,
{
    fn on_register_dispatch(&self, subscriber: &tracing::Dispatch) {
        self.inner.on_register_dispatch(subscriber);
    }

    fn on_layer(&mut self, subscriber: &mut S) {
        self.inner.on_layer(subscriber);
    }

    fn register_callsite(
        &self,
        metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        self.inner.register_callsite(metadata)
    }

    fn enabled(&self, metadata: &tracing::Metadata<'_>, ctx: Context<'_, S>) -> bool {
        self.inner.enabled(metadata, ctx)
    }

    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: Context<'_, S>,
    ) {
        self.inner.on_new_span(attrs, id, ctx);
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        self.inner.max_level_hint()
    }

    fn on_record(
        &self,
        span: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: Context<'_, S>,
    ) {
        self.inner.on_record(span, values, ctx);
    }

    fn on_follows_from(
        &self,
        span: &tracing::span::Id,
        follows: &tracing::span::Id,
        ctx: Context<'_, S>,
    ) {
        self.inner.on_follows_from(span, follows, ctx);
    }

    fn event_enabled(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) -> bool {
        self.inner.event_enabled(event, ctx)
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        self.inner.on_event(event, ctx);
    }

    fn on_enter(&self, id: &tracing::span::Id, ctx: Context<'_, S>) {
        // The trace ID is only known now: the parent from TRACEPARENT is set
        // after the span was created. The OpenTelemetry layer, which comes
        // first, has just made the context of this span the current one.
        let recorded = ctx.span_scope(id).is_none_or(|mut scope| {
            scope.any(|span| span.extensions().get::<TraceIdRecorded>().is_some())
        });
        if !recorded
            && let Some(trace_id) = current_trace_id()
            && let Some(span) = ctx.span(id)
        {
            span.extensions_mut().insert(TraceIdRecorded);
            with_trace_id_record(&trace_id, |record| {
                self.inner.on_record(id, record, ctx.clone());
            });
        }
        self.inner.on_enter(id, ctx);
    }

    fn on_exit(&self, id: &tracing::span::Id, ctx: Context<'_, S>) {
        self.inner.on_exit(id, ctx);
    }

    fn on_close(&self, id: tracing::span::Id, ctx: Context<'_, S>) {
        self.inner.on_close(id, ctx);
    }

    fn on_id_change(&self, old: &tracing::span::Id, new: &tracing::span::Id, ctx: Context<'_, S>) {
        self.inner.on_id_change(old, new, ctx);
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::sync::{Arc, Mutex, PoisonError};
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    /// the trace ID of the parent in the tests
    const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";

    /// a writer into shared memory
    #[derive(Debug, Clone, Default)]
    struct Memory(Arc<Mutex<Vec<u8>>>);

    impl Memory {
        /// what was written so far
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
                .into_owned()
        }
    }

    impl Write for Memory {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// a layer that stores span fields and writes them with each event, like
    /// `tracing_journald`
    #[derive(Debug, Default)]
    struct FieldLayer(Arc<Mutex<Vec<Vec<String>>>>);

    /// the stored fields of a span
    struct Fields(Vec<String>);

    /// collects fields as `name=value`
    struct Collect<'fields>(&'fields mut Vec<String>);

    impl tracing::field::Visit for Collect<'_> {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.push(format!("{}={value}", field.name()));
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push(format!("{}={value:?}", field.name()));
        }
    }

    impl<S> tracing_subscriber::Layer<S> for FieldLayer
    where
        S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            id: &tracing::span::Id,
            ctx: Context<'_, S>,
        ) {
            let mut fields = Vec::new();
            attrs.record(&mut Collect(&mut fields));
            if let Some(span) = ctx.span(id) {
                span.extensions_mut().insert(Fields(fields));
            }
        }

        fn on_record(
            &self,
            id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            ctx: Context<'_, S>,
        ) {
            if let Some(span) = ctx.span(id)
                && let Some(fields) = span.extensions_mut().get_mut::<Fields>()
            {
                values.record(&mut Collect(&mut fields.0));
            }
        }

        fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
            let mut fields = Vec::new();
            for span in ctx.event_scope(event).into_iter().flatten() {
                if let Some(stored) = span.extensions().get::<Fields>() {
                    fields.extend(stored.0.iter().cloned());
                }
            }
            event.record(&mut Collect(&mut fields));
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(fields);
        }
    }

    /// makes the test trace the parent of a span
    fn continue_trace(span: &tracing::Span) {
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        let parent = crate::context_from(|name| {
            (name == "TRACEPARENT").then(|| format!("00-{TRACE_ID}-b7ad6b7169203331-01"))
        });
        let _ignored: Result<(), _> = span.set_parent(parent);
    }

    /// logs outside of a span, in a root span and in a nested one
    fn log_events() {
        tracing::info!("outside");
        let root = tracing::info_span!("root");
        continue_trace(&root);
        root.in_scope(|| {
            tracing::info!("in root");
            tracing::info_span!("nested").in_scope(|| tracing::info!("two\nlines"));
            tracing::info!("in root again");
        });
        root.in_scope(|| tracing::info!("entered again"));
        tracing::info!("outside again");
    }

    /// a text layer without the time, which would differ between runs
    fn text_layer<S, W>(writer: W, ansi: bool) -> impl tracing_subscriber::Layer<S>
    where
        S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
        W: for<'writer> MakeWriter<'writer> + 'static,
    {
        tracing_subscriber::fmt::layer()
            .without_time()
            .with_target(false)
            .with_ansi(ansi)
            .with_writer(writer)
            // the trace ID must not depend on the log showing the spans
            .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                metadata.is_event()
            }))
    }

    #[test]
    fn text_gets_the_trace_id() {
        let (subscriber, _exporter, _provider) = crate::test_support::subscriber();
        let memory = Memory::default();
        let writer = memory.clone();
        let subscriber = subscriber.with(text_layer(
            TraceIdWriter::new(move || writer.clone()),
            false,
        ));
        tracing::subscriber::with_default(subscriber, log_events);
        assert_eq!(
            memory.text(),
            format!(
                " INFO outside\n INFO in root trace_id={TRACE_ID}\n INFO two\nlines trace_id={TRACE_ID}\n INFO in root again trace_id={TRACE_ID}\n INFO entered again trace_id={TRACE_ID}\n INFO outside again\n"
            )
        );
    }

    #[test]
    fn text_keeps_its_colours() {
        let (subscriber, _exporter, _provider) = crate::test_support::subscriber();
        let (plain, wrapped) = (Memory::default(), Memory::default());
        let (plain_writer, wrapped_writer) = (plain.clone(), wrapped.clone());
        let subscriber = subscriber
            .with(text_layer(move || plain_writer.clone(), true))
            .with(text_layer(
                TraceIdWriter::new(move || wrapped_writer.clone()),
                true,
            ));
        tracing::subscriber::with_default(subscriber, log_events);
        assert!(plain.text().contains('\u{1b}'), "no colours in the test");
        assert_eq!(
            wrapped.text().replace(&format!(" trace_id={TRACE_ID}"), ""),
            plain.text()
        );
    }

    #[test]
    fn fields_get_the_trace_id_once() {
        let (subscriber, _exporter, _provider) = crate::test_support::subscriber();
        let events = Arc::default();
        let subscriber = subscriber.with(
            TraceIdFields::new(FieldLayer(Arc::clone(&events)))
                .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
        );
        tracing::subscriber::with_default(subscriber, log_events);
        let trace_id = format!("trace_id={TRACE_ID}");
        let expected = [
            vec!["message=outside".to_owned()],
            vec![trace_id.clone(), "message=in root".to_owned()],
            vec![trace_id.clone(), "message=two\nlines".to_owned()],
            vec![trace_id.clone(), "message=in root again".to_owned()],
            vec![trace_id, "message=entered again".to_owned()],
            vec!["message=outside again".to_owned()],
        ];
        assert_eq!(
            *events.lock().unwrap_or_else(PoisonError::into_inner),
            expected
        );
    }

    #[test]
    fn fields_skip_spans_the_filter_disables() {
        let (subscriber, _exporter, _provider) = crate::test_support::subscriber();
        let events = Arc::default();
        let subscriber = subscriber.with(
            TraceIdFields::new(FieldLayer(Arc::clone(&events))).with_filter(
                tracing_subscriber::filter::filter_fn(|metadata| metadata.name() != "root"),
            ),
        );
        tracing::subscriber::with_default(subscriber, || {
            let root = tracing::info_span!("root");
            continue_trace(&root);
            root.in_scope(|| {
                tracing::info_span!("nested").in_scope(|| tracing::info!("event"));
            });
        });
        assert_eq!(
            *events.lock().unwrap_or_else(PoisonError::into_inner),
            [vec![
                format!("trace_id={TRACE_ID}"),
                "message=event".to_owned()
            ]]
        );
    }

    #[test]
    fn nothing_changes_without_the_export() {
        let (plain, wrapped) = (Memory::default(), Memory::default());
        let (plain_writer, wrapped_writer) = (plain.clone(), wrapped.clone());
        let events = Arc::default();
        let subscriber = tracing_subscriber::registry()
            .with(text_layer(move || plain_writer.clone(), false))
            .with(text_layer(
                TraceIdWriter::new(move || wrapped_writer.clone()),
                false,
            ))
            .with(TraceIdFields::new(FieldLayer(Arc::clone(&events))));
        tracing::subscriber::with_default(subscriber, log_events);
        assert_eq!(wrapped.text(), plain.text());
        assert!(
            !events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .flatten()
                .any(|field| field.starts_with("trace_id=")),
            "trace ID without an export"
        );
    }
}

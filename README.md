# tracing-otlp-env

tracing-otlp-env:
[![Crates.io Version tracing-otlp-env](https://img.shields.io/crates/v/tracing-otlp-env)](https://crates.io/crates/tracing-otlp-env)
[![lib.rs Version tracing-otlp-env](https://img.shields.io/crates/v/tracing-otlp-env?label=lib.rs)](https://lib.rs/crates/tracing-otlp-env)
[![docs.rs tracing-otlp-env](https://img.shields.io/docsrs/tracing-otlp-env)](https://docs.rs/tracing-otlp-env/latest/tracing-otlp-env)
[![Dependency status tracing-otlp-env](https://deps.rs/crate/tracing-otlp-env/latest/status.svg)](https://deps.rs/crate/tracing-otlp-env/)

OpenTelemetry trace export for programs that already use `tracing`,
configured by the standard `OTEL_*` environment variables, with trace context
propagation for CLI tools, subprocesses and HTTP.

- `init` returns an optional layer for the `tracing_subscriber` registry and a
  guard. Without `OTEL_EXPORTER_OTLP_ENDPOINT` (or
  `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`) there is no layer and nothing is
  started, so programs can call it unconditionally. With it, spans are
  exported over OTLP HTTP/protobuf, e.g. to a local collector at
  `http://127.0.0.1:4318`. The layer has its own `EnvFilter`, `INFO` by
  default, so libraries do not export their trace level spans.
- Dropping the guard exports the remaining spans, also for short-lived CLI
  runs.
- `set_parent_from_env` continues a trace from `TRACEPARENT`, `TRACESTATE` and
  `BAGGAGE` in the environment, following the OpenTelemetry specification
  "Environment Variables as Context Propagation Carriers". This is how a tool
  called from a shell script, PHP or a CI job joins the caller's trace.
- `command::TraceContextCommandExt::with_trace_context` sets these variables
  for child processes (`std::process::Command`, and `tokio::process::Command`
  with the feature `tokio`).
- Feature `http`: inject the current context into an `http::HeaderMap` for
  HTTP clients such as reqwest, and extract it from incoming headers.
- Feature `axum`: a tower layer that opens a server span per request, named
  after the matched route, and continues an incoming `traceparent`.
- Feature `client-ip`: the server span records the client address from
  [axum-trusted-client-ip](https://crates.io/crates/axum-trusted-client-ip)
  instead of only the reverse proxy.
- Feature `sqlx`: a layer that turns the statement events sqlx logs (target
  `sqlx::query`) into client spans with the SQL (placeholders, no bound
  values), row count and the real start and end, as children of the closest
  exported span. sqlx creates no spans of its own. Queries outside of any
  exported span create no span.
- `log::TraceIdWriter` and `log::TraceIdFields` put the trace ID into the
  program's own log output, so a log viewer can link log lines and traces. The
  first appends `trace_id=<id>` to the events of a `tracing_subscriber::fmt`
  text layer, the second adds the field `trace_id` to layers that store span
  fields, such as `tracing_journald` (as `F_TRACE_ID`). Neither depends on the
  log showing spans, and without an active export neither changes anything. See
  `examples/log.rs`.

```rust
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (otel_layer, _otel_guard) = tracing_otlp_env::init(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        "MY_TOOL_OTLP_LOG",
    )?;
    tracing_subscriber::registry().with(otel_layer).init();

    let root = tracing::info_span!("main");
    tracing_otlp_env::set_parent_from_env(&root);
    let _entered = root.enter();
    tracing::info!("doing the work");
    Ok(())
}
```

The guard has to live until the end of `main`; ending the program with
`std::process::exit` skips it, and the last spans are lost.

The exporter uses the blocking reqwest client on the exporter's own thread,
so it works with and without a tokio runtime. gRPC is not supported.

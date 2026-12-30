//! A CLI tool that logs to stdout and to the systemd journal, with the trace
//! ID in both
//!
//! ```sh
//! OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 \
//! TRACEPARENT=00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01 \
//!   cargo run --example log
//! journalctl -o verbose F_TRACE_ID=0af7651916cd43dd8448eb211c80319c
//! ```

use tracing_otlp_env::log::{TraceIdFields, TraceIdWriter};
use tracing_subscriber::Layer as _;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (otel_layer, otel_guard) = tracing_otlp_env::init(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        "LOG_OTLP_LOG",
    )?;
    tracing_subscriber::registry()
        // before the log layers, they use its trace context
        .with(otel_layer)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(TraceIdWriter::new(std::io::stdout))
                .with_filter(LevelFilter::INFO),
        )
        .with(TraceIdFields::new(tracing_journald::layer()?).with_filter(LevelFilter::INFO))
        .init();

    tracing::info!("before the trace");
    let root = tracing::info_span!("main");
    tracing_otlp_env::set_parent_from_env(&root);
    root.in_scope(|| {
        tracing::info!("in the root span");
        tracing::info_span!("nested").in_scope(|| tracing::warn!("two\nlines"));
    });
    drop(root);
    // exports the remaining spans
    drop(otel_guard);
    Ok(())
}

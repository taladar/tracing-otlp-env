//! A short-lived CLI tool that exports its spans and continues the caller's
//! trace
//!
//! ```sh
//! OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 \
//! TRACEPARENT=00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01 \
//!   cargo run --example cli
//! ```

use tracing_otlp_env::command::TraceContextCommandExt as _;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (otel_layer, otel_guard) = tracing_otlp_env::init(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        "CLI_OTLP_LOG",
    )?;
    tracing_subscriber::registry().with(otel_layer).init();

    let root = tracing::info_span!("main");
    tracing_otlp_env::set_parent_from_env(&root);
    {
        let _entered = root.enter();
        tracing::info!(export = otel_guard.is_active(), "doing the work");
        // the child sees this span as its parent in TRACEPARENT
        let status = std::process::Command::new("sh")
            .args([
                "-c",
                "test -z \"$TRACEPARENT\" || echo \"child TRACEPARENT=$TRACEPARENT\" >&2",
            ])
            .with_trace_context()
            .status()?;
        tracing::info!(%status, "child finished");
    }
    drop(root);
    // exports the remaining spans
    drop(otel_guard);
    Ok(())
}

//! Passing the trace context to child processes in `TRACEPARENT`,
//! `TRACESTATE` and `BAGGAGE`

/// Sets the trace context of the current span in the environment of a child
/// process
pub trait TraceContextCommandExt {
    /// Sets `TRACEPARENT`, `TRACESTATE` and `BAGGAGE` from the current span,
    /// so the child continues this trace
    ///
    /// Variables the current context has no value for are removed. Without a
    /// valid current context (no OpenTelemetry layer, or outside of all
    /// spans) the environment is left as it is, so a context this program
    /// got from its own environment is passed on unchanged.
    fn with_trace_context(&mut self) -> &mut Self;
}

impl TraceContextCommandExt for std::process::Command {
    fn with_trace_context(&mut self) -> &mut Self {
        if let Some(values) = crate::current_context_env() {
            for (name, value) in values {
                match value {
                    Some(value) => self.env(name, value),
                    None => self.env_remove(name),
                };
            }
        }
        self
    }
}

#[cfg(feature = "tokio")]
impl TraceContextCommandExt for tokio::process::Command {
    fn with_trace_context(&mut self) -> &mut Self {
        if let Some(values) = crate::current_context_env() {
            for (name, value) in values {
                match value {
                    Some(value) => self.env(name, value),
                    None => self.env_remove(name),
                };
            }
        }
        self
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn sets_traceparent_and_removes_empty() -> Result<(), Box<dyn std::error::Error>> {
        let (subscriber, _exporter, _provider) = crate::test_support::subscriber();
        let mut command = std::process::Command::new("true");
        command.env("TRACESTATE", "stale=1");
        let span_id = tracing::subscriber::with_default(subscriber, || {
            use opentelemetry::trace::TraceContextExt as _;
            use tracing_opentelemetry::OpenTelemetrySpanExt as _;
            let span = tracing::info_span!("parent");
            let _entered = span.enter();
            command.with_trace_context();
            span.context().span().span_context().span_id().to_string()
        });
        let envs: Vec<(String, Option<String>)> = command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        let traceparent = envs
            .iter()
            .find(|(name, _)| name == "TRACEPARENT")
            .and_then(|(_, value)| value.clone())
            .ok_or("no TRACEPARENT")?;
        assert!(
            traceparent.ends_with(&format!("-{span_id}-01")),
            "traceparent {traceparent} does not name span {span_id}"
        );
        // removed, not inherited from the stale value
        assert_eq!(
            envs.iter().find(|(name, _)| name == "TRACESTATE"),
            Some(&("TRACESTATE".to_owned(), None))
        );
        Ok(())
    }

    #[test]
    fn leaves_environment_without_context() {
        let mut command = std::process::Command::new("true");
        command.with_trace_context();
        assert_eq!(command.get_envs().count(), 0);
    }
}

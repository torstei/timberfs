use std::fmt::{self, Write as _};
use std::sync::Arc;

use chrono::{SecondsFormat, Utc};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

use crate::client::{Client, Options};

/// Writes each event to timberfs as one stamped line:
///
/// ```text
/// 2026-12-11T10:11:12.123Z  INFO checkout::cart: item added item=42 qty=2
/// ```
///
/// Enclosing spans, outermost first, come before the target as `span:`.
pub struct TimberfsLayer {
    client: Arc<Client>,
}

/// Closes the client when dropped, writing what is still queued. Keep it
/// until the program ends: a layer installed as the global subscriber is
/// never dropped.
#[must_use = "dropping the guard at once closes the client"]
pub struct FlushGuard(Arc<Client>);

impl Drop for FlushGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl TimberfsLayer {
    pub fn new(options: Options) -> (TimberfsLayer, FlushGuard) {
        let client = Arc::new(Client::new(options));
        (
            TimberfsLayer {
                client: client.clone(),
            },
            FlushGuard(client),
        )
    }

    pub fn client(&self) -> &Client {
        &self.client
    }
}

impl<S> Layer<S> for TimberfsLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut line = format!(
            "{} {:>5} ",
            Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            meta.level()
        );
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                line.push_str(span.name());
                line.push(':');
            }
        }
        line.push_str(meta.target());
        line.push(':');
        let mut fields = Fields {
            message: String::new(),
            rest: String::new(),
        };
        event.record(&mut fields);
        if !fields.message.is_empty() {
            line.push(' ');
            line.push_str(&fields.message);
        }
        line.push_str(&fields.rest);
        line.push('\n');
        self.client.log(line.into_bytes());
    }
}

/// The message, and the other fields as ` name=value`.
struct Fields {
    message: String,
    rest: String,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            write!(self.message, "{value:?}").ok();
        } else {
            write!(self.rest, " {}={value:?}", field.name()).ok();
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            write!(self.rest, " {}={value:?}", field.name()).ok();
        }
    }
}

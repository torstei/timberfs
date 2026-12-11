use std::fmt::{self, Write as _};
use std::sync::Arc;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

use crate::client::{Client, Options};
use crate::level::{stamp, Level};

/// Writes each event to timberfs as one stamped line:
///
/// ```text
/// 2026-12-11T10:11:12.123Z  INFO checkout::cart: item added item=42 qty=2
/// ```
///
/// Enclosing spans, outermost first, come before the target, with their
/// fields: `conn{id=42}:`.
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

impl From<&tracing::Level> for Level {
    fn from(level: &tracing::Level) -> Level {
        match *level {
            tracing::Level::ERROR => Level::Error,
            tracing::Level::WARN => Level::Warn,
            tracing::Level::INFO => Level::Info,
            tracing::Level::DEBUG => Level::Debug,
            tracing::Level::TRACE => Level::Trace,
        }
    }
}

/// A span's fields as they were recorded, written with its name.
struct SpanFields(String);

impl<S> Layer<S> for TimberfsLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        span.extensions_mut().insert(SpanFields(fields.rest));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut fields = Fields::default();
        values.record(&mut fields);
        let mut extensions = span.extensions_mut();
        if let Some(have) = extensions.get_mut::<SpanFields>() {
            have.0.push_str(&fields.rest);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut text = String::new();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                text.push_str(span.name());
                if let Some(fields) = span.extensions().get::<SpanFields>() {
                    if !fields.0.is_empty() {
                        write!(text, "{{{}}}", fields.0.trim_start()).ok();
                    }
                }
                text.push(':');
            }
        }
        text.push_str(meta.target());
        text.push(':');
        let mut fields = Fields::default();
        event.record(&mut fields);
        if !fields.message.is_empty() {
            text.push(' ');
            text.push_str(&fields.message);
        }
        text.push_str(&fields.rest);
        let level = Level::from(meta.level());
        self.client.log(level, stamp(level, &text).into_bytes());
    }
}

/// The message, and the other fields as ` name=value`.
#[derive(Default)]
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

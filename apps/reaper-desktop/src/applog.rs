//! In-memory event log (Tor connection events and errors, app warnings), shown in the Tor log
//! window. Nothing here is written to disk except panics (see `crash.log`).
//!
//! Tor (arti) and the engine report through `tracing`; `TraceLayer` copies those events in here.
use std::collections::VecDeque;
use std::sync::Mutex;

const KEEP: usize = 2000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source { Tor, App }

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level { Error, Warn, Info, Debug }

#[derive(Clone, Debug)]
pub struct Entry { pub at: chrono::DateTime<chrono::Local>, pub source: Source, pub level: Level, pub text: String }

static LOG: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

pub fn push_level(source: Source, level: Level, text: impl Into<String>) {
    let Ok(mut l) = LOG.lock() else { return };
    if l.len() >= KEEP { l.pop_front(); }
    l.push_back(Entry { at: chrono::Local::now(), source, level, text: text.into() });
}
pub fn push(source: Source, text: impl Into<String>) { push_level(source, Level::Info, text) }
pub fn entries() -> Vec<Entry> { LOG.lock().map(|l| l.iter().cloned().collect()).unwrap_or_default() }
pub fn clear() { if let Ok(mut l) = LOG.lock() { l.clear(); } }

/// Copies `tracing` events into the log: Tor (arti, tor-*) at info and above, everything else at warn and above.
pub struct TraceLayer;

struct Msg(String);
impl tracing::field::Visit for Msg {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" { self.0 = format!("{value:?}{}", self.0); } else { self.0.push_str(&format!(" {}={value:?}", field.name())); }
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" { self.0 = format!("{value}{}", self.0); } else { self.0.push_str(&format!(" {}={value}", field.name())); }
    }
}

fn wanted(meta: &tracing::Metadata<'_>) -> bool {
    let t = meta.target();
    let tor = t.starts_with("arti") || t.starts_with("tor_") || t.starts_with("reaper_tor");
    *meta.level() <= if tor { tracing::Level::INFO } else { tracing::Level::WARN }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TraceLayer {
    fn enabled(&self, meta: &tracing::Metadata<'_>, _: tracing_subscriber::layer::Context<'_, S>) -> bool { meta.is_event() && wanted(meta) }
    fn on_event(&self, ev: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let meta = ev.metadata();
        let target = meta.target();
        let tor = target.starts_with("arti") || target.starts_with("tor_") || target.starts_with("reaper_tor");
        let level = match *meta.level() {
            tracing::Level::ERROR => Level::Error,
            tracing::Level::WARN => Level::Warn,
            tracing::Level::INFO => Level::Info,
            _ => Level::Debug,
        };
        let wanted = if tor { level <= Level::Info } else { level <= Level::Warn };
        if !wanted { return; }
        let mut m = Msg(String::new());
        ev.record(&mut m);
        push_level(if tor { Source::Tor } else { Source::App }, level, m.0);
    }
}

pub fn install() {
    use tracing_subscriber::layer::SubscriberExt;
    let sub = tracing_subscriber::registry().with(TraceLayer);
    let _ = tracing::subscriber::set_global_default(sub);
}

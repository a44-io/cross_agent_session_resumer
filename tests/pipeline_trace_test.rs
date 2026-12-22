//! The trace events a conversion emits, captured in process.
//!
//! Keep this file to **one test**. `tracing` decides once per log point, for
//! the whole process, whether anyone listens. A test on another thread that
//! reaches a log point without a subscriber can switch it off for this one, so
//! next to other tests this one failed at random.

use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use casr::{
    discovery::ProviderRegistry,
    pipeline::{ConversionPipeline, ConvertOptions},
    providers::{claude_code::ClaudeCode, codex::Codex},
};
use tracing_subscriber::prelude::*;

#[derive(Debug, Clone)]
struct CapturedEvent {
    level: tracing::Level,
    fields: BTreeMap<String, String>,
}

#[derive(Clone, Default)]
struct LogCollector {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
}

impl LogCollector {
    fn snapshot(&self) -> Vec<CapturedEvent> {
        self.events.lock().expect("log collector lock").clone()
    }
}

impl<S> tracing_subscriber::Layer<S> for LogCollector
where
    S: tracing::Subscriber,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let meta = event.metadata();
        let mut fields = BTreeMap::new();
        event.record(&mut FieldVisitor {
            fields: &mut fields,
        });
        self.events
            .lock()
            .expect("log collector lock")
            .push(CapturedEvent {
                level: *meta.level(),
                fields,
            });
    }
}

struct FieldVisitor<'a> {
    fields: &'a mut BTreeMap<String, String>,
}

impl tracing::field::Visit for FieldVisitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        self.fields
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

fn event_has_message(event: &CapturedEvent, needle: &str) -> bool {
    event
        .fields
        .get("message")
        .is_some_and(|msg| msg.contains(needle))
}

/// Copy the `cc_simple` fixture into a Claude Code home; returns its id.
fn seed_cc_fixture(claude_home: &Path) -> String {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude_code/cc_simple.jsonl");
    let project = claude_home.join("projects/-data-projects-webapp");
    fs::create_dir_all(&project).expect("create CC project dir");
    fs::copy(&source, project.join("cc-simple-001.jsonl")).expect("copy CC fixture");
    "cc-simple-001".to_string()
}

#[test]
fn pipeline_emits_trace_events_for_detection_read_write_verify() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    // SAFETY: this is the only test in the binary, so no other thread reads or
    // writes the environment.
    unsafe {
        std::env::set_var("CLAUDE_HOME", tmp.path().join("claude"));
        std::env::set_var("CODEX_HOME", tmp.path().join("codex"));
    }
    let cc_sid = seed_cc_fixture(&tmp.path().join("claude"));

    let collector = LogCollector::default();
    let subscriber = tracing_subscriber::registry().with(
        collector
            .clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::TRACE),
    );
    let _guard = tracing::subscriber::set_default(subscriber);

    let pipeline = ConversionPipeline {
        registry: ProviderRegistry::new(vec![Box::new(ClaudeCode), Box::new(Codex)]),
    };
    pipeline
        .convert("cod", &cc_sid, ConvertOptions::default())
        .expect("conversion should succeed");

    let events = collector.snapshot();
    for (level, message) in [
        (tracing::Level::INFO, "starting conversion"),
        (tracing::Level::TRACE, "detection"),
        (tracing::Level::DEBUG, "found Claude Code session"),
        (tracing::Level::DEBUG, "Claude Code session parsed"),
        (tracing::Level::INFO, "atomic write complete"),
        // Read-back verification.
        (tracing::Level::DEBUG, "Codex session parsed"),
    ] {
        assert!(
            events
                .iter()
                .any(|event| event.level == level && event_has_message(event, message)),
            "missing {level} event '{message}'; got {events:#?}"
        );
    }
}

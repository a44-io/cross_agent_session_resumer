//! Unit tests for provider detection and session discovery (`ProviderRegistry`).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use casr::{
    discovery::{DetectionResult, ProviderRegistry, SourceHint},
    error::CasrError,
    model::{CanonicalMessage, CanonicalSession, MessageRole},
    providers::{Provider, WriteOptions, WrittenSession},
};

#[derive(Clone)]
struct MockProvider {
    name: String,
    slug: String,
    alias: String,
    installed: bool,
    roots: Vec<PathBuf>,
    owns: HashMap<String, PathBuf>,
    /// Sessions the provider lists but does not find by the listed id.
    listed_only: Vec<(String, PathBuf)>,
    can_read_orphan_paths: bool,
}

impl MockProvider {
    fn new(name: &str, slug: &str, alias: &str, installed: bool, roots: Vec<PathBuf>) -> Self {
        Self {
            name: name.to_string(),
            slug: slug.to_string(),
            alias: alias.to_string(),
            installed,
            roots,
            owns: HashMap::new(),
            listed_only: Vec::new(),
            can_read_orphan_paths: false,
        }
    }

    fn with_owned_session(mut self, session_id: &str, path: impl Into<PathBuf>) -> Self {
        self.owns.insert(session_id.to_string(), path.into());
        self
    }

    fn with_orphan_path_read_support(mut self) -> Self {
        self.can_read_orphan_paths = true;
        self
    }
}

impl Provider for MockProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn slug(&self) -> &str {
        &self.slug
    }

    fn cli_alias(&self) -> &str {
        &self.alias
    }

    fn detect(&self) -> DetectionResult {
        DetectionResult {
            installed: self.installed,
            version: None,
            evidence: vec![format!("installed={}", self.installed)],
        }
    }

    fn session_roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }

    fn owns_session(&self, session_id: &str) -> Option<PathBuf> {
        self.owns.get(session_id).cloned()
    }

    fn list_sessions(&self) -> Option<Vec<(String, PathBuf)>> {
        let mut listed: Vec<(String, PathBuf)> = self.owns.clone().into_iter().collect();
        listed.extend(self.listed_only.clone());
        Some(listed)
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        if !self.can_read_orphan_paths {
            return Err(anyhow::anyhow!("mock provider cannot read this path"));
        }

        let mut session = CanonicalSession {
            session_id: "mock-session".to_string(),
            provider_slug: self.slug.clone(),
            workspace: None,
            title: None,
            started_at: None,
            ended_at: None,
            messages: vec![
                CanonicalMessage {
                    idx: 0,
                    role: MessageRole::User,
                    content: "hi".to_string(),
                    timestamp: None,
                    author: None,
                    tool_calls: Vec::new(),
                    tool_results: Vec::new(),
                    extra: serde_json::json!({}),
                },
                CanonicalMessage {
                    idx: 1,
                    role: MessageRole::Assistant,
                    content: "hello".to_string(),
                    timestamp: None,
                    author: None,
                    tool_calls: Vec::new(),
                    tool_results: Vec::new(),
                    extra: serde_json::json!({}),
                },
            ],
            metadata: serde_json::json!({}),
            source_path: path.to_path_buf(),
            model_name: None,
        };
        if std::fs::read_to_string(path).is_ok_and(|content| content == "no answer") {
            session.messages.truncate(1);
        }
        Ok(session)
    }

    fn write_session(
        &self,
        _session: &CanonicalSession,
        _opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        Err(anyhow::anyhow!("not used in discovery tests"))
    }

    fn resume_command(&self, session_id: &str) -> String {
        format!("{} --resume {session_id}", self.alias)
    }
}

fn make_registry() -> ProviderRegistry {
    ProviderRegistry::new(vec![
        Box::new(MockProvider::new(
            "Claude Code",
            "claude-code",
            "cc",
            true,
            vec![PathBuf::from("/tmp/mock-cc")],
        )),
        Box::new(MockProvider::new(
            "Codex",
            "codex",
            "cod",
            true,
            vec![PathBuf::from("/tmp/mock-cod")],
        )),
        Box::new(MockProvider::new(
            "Gemini CLI",
            "gemini",
            "gmi",
            false,
            vec![PathBuf::from("/tmp/mock-gmi")],
        )),
    ])
}

#[test]
fn registry_find_by_slug_and_alias() {
    let registry = make_registry();
    assert_eq!(registry.all_providers().len(), 3);

    let by_slug = registry
        .find_by_slug("claude-code")
        .expect("claude-code slug should resolve");
    assert_eq!(by_slug.cli_alias(), "cc");

    let by_alias = registry
        .find_by_alias("cod")
        .expect("cod alias should resolve");
    assert_eq!(by_alias.slug(), "codex");

    let gmi_alias = registry
        .find_by_alias("gmi")
        .expect("gmi alias should resolve");
    assert_eq!(gmi_alias.slug(), "gemini");

    let claude_name = registry
        .find_by_alias("claude")
        .expect("claude standard name should resolve");
    assert_eq!(claude_name.slug(), "claude-code");

    let gemini_cli = registry
        .find_by_alias("gemini-cli")
        .expect("gemini-cli standard name should resolve");
    assert_eq!(gemini_cli.slug(), "gemini");

    assert!(registry.find_by_slug("missing").is_none());
    assert!(registry.find_by_alias("missing").is_none());
}

#[test]
fn detect_all_reports_every_provider_with_evidence() {
    let registry = make_registry();
    let statuses = registry.detect_all();
    assert_eq!(statuses.len(), 3);

    let mut by_slug: HashMap<String, DetectionResult> = HashMap::new();
    for (provider, status) in statuses {
        by_slug.insert(provider.slug().to_string(), status);
    }

    assert!(by_slug["claude-code"].installed);
    assert!(by_slug["codex"].installed);
    assert!(!by_slug["gemini"].installed);
    assert!(
        by_slug["claude-code"]
            .evidence
            .iter()
            .any(|e| e.contains("installed=true"))
    );
}

#[test]
fn installed_providers_filters_only_installed_entries() {
    let registry = make_registry();
    let installed = registry.installed_providers();
    let slugs: Vec<&str> = installed.iter().map(|p| p.slug()).collect();
    assert_eq!(slugs, vec!["claude-code", "codex"]);
}

#[test]
fn resolve_auto_finds_unique_match() {
    let cc = MockProvider::new(
        "Claude Code",
        "claude-code",
        "cc",
        true,
        vec![PathBuf::from("/tmp/mock-cc")],
    )
    .with_owned_session("sid-cc", "/tmp/mock-cc/sid-cc.jsonl");
    let cod = MockProvider::new(
        "Codex",
        "codex",
        "cod",
        true,
        vec![PathBuf::from("/tmp/mock-cod")],
    )
    .with_owned_session("sid-cod", "/tmp/mock-cod/sid-cod.jsonl");
    let gmi = MockProvider::new(
        "Gemini CLI",
        "gemini",
        "gmi",
        true,
        vec![PathBuf::from("/tmp/mock-gmi")],
    )
    .with_owned_session("sid-gmi", "/tmp/mock-gmi/sid-gmi.json");

    let registry = ProviderRegistry::new(vec![Box::new(cc), Box::new(cod), Box::new(gmi)]);

    let resolved_cc = registry
        .resolve_session("sid-cc", None)
        .expect("sid-cc should resolve uniquely");
    assert_eq!(resolved_cc.provider.slug(), "claude-code");
    assert_eq!(resolved_cc.path, PathBuf::from("/tmp/mock-cc/sid-cc.jsonl"));

    let resolved_cod = registry
        .resolve_session("sid-cod", None)
        .expect("sid-cod should resolve uniquely");
    assert_eq!(resolved_cod.provider.slug(), "codex");

    let resolved_gmi = registry
        .resolve_session("sid-gmi", None)
        .expect("sid-gmi should resolve uniquely");
    assert_eq!(resolved_gmi.provider.slug(), "gemini");
}

#[test]
fn resolve_auto_session_not_found_reports_installed_providers() {
    let registry = make_registry();
    let err = registry
        .resolve_session("missing-session", None)
        .expect_err("missing session should error");
    match err {
        CasrError::SessionNotFound {
            providers_checked, ..
        } => {
            assert_eq!(providers_checked, vec!["Claude Code", "Codex"]);
        }
        other => panic!("expected SessionNotFound, got {other:?}"),
    }
}

/// Claude Code and Codex with the given session ids. Each session is a file
/// that is a minute newer than the one before it.
fn registry_with_sessions(dir: &Path, claude: &[&str], codex: &[&str]) -> ProviderRegistry {
    let mut age = 0;
    let mut provider = |name: &str, slug: &str, alias: &str, ids: &[&str]| {
        let mut provider = MockProvider::new(name, slug, alias, true, vec![dir.join(slug)]);
        std::fs::create_dir_all(dir.join(slug)).expect("create the sessions folder");
        for id in ids {
            let path = dir.join(slug).join(format!("{id}.jsonl"));
            let file = std::fs::File::create(&path).expect("create a session file");
            age += 60;
            let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(age);
            file.set_modified(modified).expect("set the time");
            provider = provider.with_owned_session(id, path);
        }
        Box::new(provider)
    };
    ProviderRegistry::new(vec![
        provider("Claude Code", "claude-code", "cc", claude),
        provider("Codex", "codex", "cod", codex),
    ])
}

/// The error for an id casr can't resolve, with its candidates as
/// `<provider>:<id>`.
fn resolve_error(
    registry: &ProviderRegistry,
    session_id: &str,
    source: Option<&str>,
) -> (CasrError, Vec<String>) {
    let hint = source.map(SourceHint::parse);
    let error = registry
        .resolve_session(session_id, hint.as_ref())
        .expect_err(session_id);
    let candidates = error
        .candidates()
        .iter()
        .map(|c| format!("{}:{}", c.provider, c.session_id))
        .collect();
    (error, candidates)
}

#[test]
fn an_unknown_id_suggests_the_sessions_it_starts() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let claude = ["abc-1", "abc-2", "xyz-1", "ABC-3"];
    let codex = ["abc-4", "abc-5", "abc-6", "1abc"];
    let registry = registry_with_sessions(tmp.path(), &claude, &codex);

    for (id, source, expected) in [
        // The five newest, in any case.
        (
            "abc",
            None,
            &[
                "codex:abc-6",
                "codex:abc-5",
                "codex:abc-4",
                "claude-code:ABC-3",
                "claude-code:abc-2",
            ][..],
        ),
        (
            "Abc-",
            Some("cc"),
            &[
                "claude-code:ABC-3",
                "claude-code:abc-2",
                "claude-code:abc-1",
            ],
        ),
        ("xyz", None, &["claude-code:xyz-1"]),
        ("xyz", Some("cod"), &[]),
        ("bc-1", None, &[]),
        ("abc-1-and-more", None, &[]),
        ("ab\u{e7}", None, &[]),
        ("", None, &[]),
    ] {
        let (error, candidates) = resolve_error(&registry, id, source);
        assert!(
            matches!(error, CasrError::SessionNotFound { .. }),
            "{id:?}: {error:?}"
        );
        assert_eq!(candidates, expected, "{id:?} from {source:?}");
    }
}

#[test]
fn the_start_of_one_id_resolves_to_its_session() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let claude = ["abcdefgh-1", "exact-id", "exact-id-2", "same-start-1"];
    let codex = ["ABCDEFGH_9", "exact-id-3", "same-start-2"];
    let registry = registry_with_sessions(tmp.path(), &claude, &codex);

    // What was typed, --source, and the provider and whole id.
    for (typed, source, provider, id) in [
        ("abcdefgh-", None, "claude-code", "abcdefgh-1"),
        ("ABCDEFGH-", None, "claude-code", "abcdefgh-1"),
        ("abcdefgh_", None, "codex", "ABCDEFGH_9"),
        ("abcdefgh", Some("cc"), "claude-code", "abcdefgh-1"),
        ("abcdefgh", Some("cod"), "codex", "ABCDEFGH_9"),
        ("same-start", Some("cod"), "codex", "same-start-2"),
    ] {
        let hint = source.map(SourceHint::parse);
        let found = registry
            .resolve_session(typed, hint.as_ref())
            .unwrap_or_else(|e| panic!("{typed} from {source:?}: {e}"));
        assert_eq!(found.provider.slug(), provider, "{typed} from {source:?}");
        let file = tmp.path().join(provider).join(format!("{id}.jsonl"));
        assert_eq!(found.path, file, "{typed}");
        assert_eq!(
            found.warnings,
            [format!("Resolved '{typed}' to {id} ({provider}).")]
        );
    }

    // A whole id wins over the longer ones it starts.
    let found = registry.resolve_session("exact-id", None).expect("exact");
    assert!(found.path.ends_with("claude-code/exact-id.jsonl"));
    assert!(found.warnings.is_empty());
}

#[test]
fn the_start_of_several_ids_is_ambiguous() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let many: Vec<String> = (10..25).map(|n| format!("many-of-them-{n}")).collect();
    let mut claude = vec!["abcdefgh-1", "abcdefgh-2"];
    claude.extend(many.iter().map(String::as_str));
    let codex = ["abcdefgh-3"];
    let registry = registry_with_sessions(tmp.path(), &claude, &codex);

    for (typed, source, expected) in [
        (
            "abcdefgh",
            None,
            &[
                "codex:abcdefgh-3",
                "claude-code:abcdefgh-2",
                "claude-code:abcdefgh-1",
            ][..],
        ),
        (
            "abcdefgh",
            Some("cc"),
            &["claude-code:abcdefgh-2", "claude-code:abcdefgh-1"],
        ),
    ] {
        let (error, candidates) = resolve_error(&registry, typed, source);
        assert!(
            matches!(error, CasrError::AmbiguousSessionId { .. }),
            "{typed} from {source:?}: {error:?}"
        );
        assert_eq!(candidates, expected, "{typed} from {source:?}");
    }

    // The newest ten.
    let (error, candidates) = resolve_error(&registry, "many-of-them", None);
    assert!(matches!(error, CasrError::AmbiguousSessionId { .. }));
    assert_eq!(candidates.len(), 10);
    assert_eq!(candidates[0], "claude-code:many-of-them-24");
}

#[test]
fn fewer_than_eight_characters_never_resolve() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let registry =
        registry_with_sessions(tmp.path(), &["abcdefgh-1"], &["\u{e9}\u{e9}\u{e9}\u{e9}-1"]);

    // The accented characters are eight bytes, but only four characters.
    for (typed, suggestion) in [
        ("abcdefg", "claude-code:abcdefgh-1"),
        (
            "\u{e9}\u{e9}\u{e9}\u{e9}",
            "codex:\u{e9}\u{e9}\u{e9}\u{e9}-1",
        ),
    ] {
        let (error, candidates) = resolve_error(&registry, typed, None);
        assert!(
            matches!(error, CasrError::SessionNotFound { .. }),
            "{typed}: {error:?}"
        );
        assert_eq!(candidates, [suggestion]);
    }

    // Long enough, but not how an id starts.
    for typed in [
        "bcdefgh-1",
        "abcdefgh-1/",
        "abcdefgh*",
        "../abcdefgh",
        "        ",
    ] {
        let (error, candidates) = resolve_error(&registry, typed, None);
        assert!(
            matches!(error, CasrError::SessionNotFound { .. }),
            "{typed}: {error:?}"
        );
        assert!(candidates.is_empty(), "{typed}: {candidates:?}");
    }
}

#[test]
fn suggestions_are_ids_the_provider_accepts() {
    let mut provider = MockProvider::new("Claude Code", "claude-code", "cc", true, vec![]);
    provider
        .listed_only
        .push(("abc-1".to_string(), PathBuf::from("/tmp/mock-cc/other")));
    let registry = ProviderRegistry::new(vec![Box::new(provider)]);
    assert!(resolve_error(&registry, "abc", None).1.is_empty());
}

#[test]
fn resolve_auto_ambiguous_session_reports_candidates() {
    let cc = MockProvider::new(
        "Claude Code",
        "claude-code",
        "cc",
        true,
        vec![PathBuf::from("/tmp/mock-cc")],
    )
    .with_owned_session("same-id", "/tmp/mock-cc/same.jsonl");
    let cod = MockProvider::new(
        "Codex",
        "codex",
        "cod",
        true,
        vec![PathBuf::from("/tmp/mock-cod")],
    )
    .with_owned_session("same-id", "/tmp/mock-cod/same.jsonl");

    let registry = ProviderRegistry::new(vec![Box::new(cc), Box::new(cod)]);
    let err = registry
        .resolve_session("same-id", None)
        .expect_err("ambiguous session id should error");

    match err {
        CasrError::AmbiguousSessionId { candidates, .. } => {
            assert_eq!(candidates.len(), 2);
            assert!(candidates.iter().any(|c| c.provider == "claude-code"));
            assert!(candidates.iter().any(|c| c.provider == "codex"));
        }
        other => panic!("expected AmbiguousSessionId, got {other:?}"),
    }
}

#[test]
fn source_alias_hint_narrows_resolution_scope() {
    let cc = MockProvider::new(
        "Claude Code",
        "claude-code",
        "cc",
        true,
        vec![PathBuf::from("/tmp/mock-cc")],
    )
    .with_owned_session("same-id", "/tmp/mock-cc/same.jsonl");
    let cod = MockProvider::new(
        "Codex",
        "codex",
        "cod",
        true,
        vec![PathBuf::from("/tmp/mock-cod")],
    )
    .with_owned_session("same-id", "/tmp/mock-cod/same.jsonl");

    let registry = ProviderRegistry::new(vec![Box::new(cc), Box::new(cod)]);
    let hint = SourceHint::Alias("cc".to_string());
    let resolved = registry
        .resolve_session("same-id", Some(&hint))
        .expect("alias hint should disambiguate");

    assert_eq!(resolved.provider.slug(), "claude-code");
    assert_eq!(resolved.path, PathBuf::from("/tmp/mock-cc/same.jsonl"));
}

#[test]
fn source_alias_hint_unknown_alias_errors() {
    let registry = make_registry();
    let hint = SourceHint::Alias("missing-alias".to_string());
    let err = registry
        .resolve_session("whatever", Some(&hint))
        .expect_err("unknown alias should error");
    assert!(matches!(err, CasrError::UnknownProviderAlias { .. }));
}

#[test]
fn source_path_hint_bypasses_discovery_and_uses_owning_provider() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let cc_root = tmp.path().join("cc");
    std::fs::create_dir_all(&cc_root).expect("create cc root");
    let session_path = cc_root.join("session.jsonl");
    std::fs::write(&session_path, "{}").expect("seed source file");

    let cc = MockProvider::new(
        "Claude Code",
        "claude-code",
        "cc",
        true,
        vec![cc_root.clone()],
    );
    let cod = MockProvider::new("Codex", "codex", "cod", true, vec![tmp.path().join("cod")]);
    let registry = ProviderRegistry::new(vec![Box::new(cc), Box::new(cod)]);

    let hint = SourceHint::Path(session_path.clone());
    let resolved = registry
        .resolve_session("ignored-by-path-hint", Some(&hint))
        .expect("path hint should resolve");

    assert_eq!(resolved.provider.slug(), "claude-code");
    assert_eq!(resolved.path, session_path);
}

#[test]
fn source_path_hint_accepts_virtual_child_of_file() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("state.vscdb");
    std::fs::write(&db_path, "x").expect("seed db file");

    // Simulate providers that address specific sessions via `<file>/<id>` virtual paths.
    let virtual_path = db_path.join("session-123");

    let cur = MockProvider::new("Cursor", "cursor", "cur", true, vec![db_path.clone()]);
    let registry = ProviderRegistry::new(vec![Box::new(cur)]);

    let hint = SourceHint::Path(virtual_path.clone());
    let resolved = registry
        .resolve_session("ignored-by-path-hint", Some(&hint))
        .expect("virtual path hint should resolve");

    assert_eq!(resolved.provider.slug(), "cursor");
    assert_eq!(resolved.path, virtual_path);
}

#[test]
fn source_path_hint_non_file_non_virtual_errors() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let dir_path = tmp.path().join("not-a-file");
    std::fs::create_dir_all(&dir_path).expect("create dir");

    let cc = MockProvider::new(
        "Claude Code",
        "claude-code",
        "cc",
        true,
        vec![tmp.path().to_path_buf()],
    );
    let registry = ProviderRegistry::new(vec![Box::new(cc)]);

    let hint = SourceHint::Path(dir_path);
    let err = registry
        .resolve_session("ignored-by-path-hint", Some(&hint))
        .expect_err("dir path hint should error");

    assert!(matches!(err, CasrError::SessionNotFound { .. }));
}

#[test]
fn source_path_hint_without_root_match_selects_best_effort_provider() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let orphan_path = tmp.path().join("orphan.json");
    std::fs::write(&orphan_path, "{}").expect("seed orphan file");

    let cc = MockProvider::new(
        "Claude Code",
        "claude-code",
        "cc",
        true,
        vec![tmp.path().join("cc-root")],
    );
    let cod = MockProvider::new(
        "Codex",
        "codex",
        "cod",
        true,
        vec![tmp.path().join("cod-root")],
    )
    .with_orphan_path_read_support();
    let registry = ProviderRegistry::new(vec![Box::new(cc), Box::new(cod)]);

    let hint = SourceHint::Path(orphan_path.clone());
    let resolved = registry
        .resolve_session("ignored", Some(&hint))
        .expect("best-effort provider should be selected");
    assert_eq!(resolved.provider.slug(), "codex");
    assert_eq!(resolved.path, orphan_path);
    assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);

    // A question without an answer is not much to go by.
    std::fs::write(&orphan_path, "no answer").expect("seed orphan file");
    let resolved = registry
        .resolve_session("ignored", Some(&hint))
        .expect("best-effort provider should be selected");
    assert_eq!(resolved.warnings.len(), 1, "{:?}", resolved.warnings);
    assert!(resolved.warnings[0].contains("read it as a Codex session"));
}

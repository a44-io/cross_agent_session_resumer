//! End-to-end CLI integration tests for casr.
//!
//! Uses `assert_cmd` to invoke the compiled binary and validate output.
//! All tests use temp directories with env overrides (`CLAUDE_HOME`,
//! `CODEX_HOME`, `GEMINI_HOME`, `CURSOR_HOME`, `CLINE_HOME`, `AIDER_HOME`,
//! `AMP_HOME`, `OPENCODE_HOME`, `CHATGPT_HOME`, `CLAWDBOT_HOME`, `VIBE_HOME`,
//! `FACTORY_HOME`) so they never touch real provider data. A stand-in takes the
//! place of `opencode`, which casr runs to add sessions.

mod fake_opencode;

use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::json;
use tempfile::TempDir;

/// Root of the fixtures directory.
fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Build a `Command` for the casr binary with isolated provider homes.
///
/// Sets provider home overrides to subdirs of the provided temp dir so the
/// CLI never touches real provider data.
fn casr_cmd(tmp: &TempDir) -> Command {
    Command::from_std(casr_std_cmd(tmp))
}

/// [`casr_cmd`] with control over where the output goes.
fn casr_std_cmd(tmp: &TempDir) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_casr"));
    cmd.env("CLAUDE_HOME", tmp.path().join("claude"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("CODEX_HOME", tmp.path().join("codex"))
        .env("GEMINI_HOME", tmp.path().join("gemini"))
        .env_remove("GEMINI_CLI_HOME")
        .env("CURSOR_HOME", tmp.path().join("cursor"))
        .env("CLINE_HOME", tmp.path().join("cline"))
        .env("AIDER_HOME", tmp.path().join("aider"))
        .env("AMP_HOME", tmp.path().join("amp"))
        .env("OPENCODE_HOME", tmp.path().join("opencode"))
        .env("CHATGPT_HOME", tmp.path().join("chatgpt"))
        .env("CLAWDBOT_HOME", tmp.path().join("clawdbot"))
        .env("VIBE_HOME", tmp.path().join("vibe"))
        .env("FACTORY_HOME", tmp.path().join("factory"))
        .env("OPENCLAW_HOME", tmp.path().join("openclaw"))
        .env_remove("OPENCLAW_STATE_DIR")
        .env("PI_AGENT_HOME", tmp.path().join("pi-agent"))
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env("KIRO_HOME", tmp.path().join("kiro"))
        .env("GROK_HOME", tmp.path().join("grok"))
        .env("HOME", tmp.path().join("home"))
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg-config"))
        .env("XDG_DATA_HOME", tmp.path().join("xdg-data"))
        .env_remove("OPENCODE_DB")
        .env_remove("OPENCODE_DB_PATH")
        .envs(fake_opencode::env())
        // Suppress colored output in tests.
        .env("NO_COLOR", "1");
    cmd
}

/// [`setup_cc_fixture`] for a folder that exists. OpenCode takes sessions for
/// no others.
fn setup_cc_fixture_in_workspace(tmp: &TempDir, fixture_name: &str) -> String {
    let workspace = tmp.path().join("work");
    fs::create_dir_all(&workspace).expect("create the workspace");
    setup_cc_fixture_custom(tmp, fixture_name, workspace.to_str(), None)
}

/// Set up a Claude Code session fixture in the temp dir.
///
/// Creates the expected directory structure:
/// `<claude_home>/projects/<project-key>/<session-id>.jsonl`
fn setup_cc_fixture(tmp: &TempDir, fixture_name: &str) -> String {
    setup_cc_fixture_custom(tmp, fixture_name, None, None)
}

/// Set up a Claude Code session fixture with optional workspace/session-id overrides.
fn setup_cc_fixture_custom(
    tmp: &TempDir,
    fixture_name: &str,
    workspace_override: Option<&str>,
    session_id_override: Option<&str>,
) -> String {
    let source = fixtures_dir().join(format!("claude_code/{fixture_name}.jsonl"));
    let original_content = fs::read_to_string(&source)
        .unwrap_or_else(|e| panic!("Failed to read fixture {fixture_name}: {e}"));

    // Extract session ID and cwd from the fixture content.
    let first_line: serde_json::Value = original_content
        .lines()
        .find(|l| !l.trim().is_empty())
        .and_then(|l| serde_json::from_str(l).ok())
        .expect("fixture should have valid first line");

    let original_session_id = first_line["sessionId"].as_str().unwrap_or("unknown");
    let original_cwd = first_line["cwd"].as_str().unwrap_or("/tmp");
    let session_id = session_id_override
        .unwrap_or(original_session_id)
        .to_string();
    let cwd = workspace_override.unwrap_or(original_cwd);

    let content = original_content
        .replace(original_session_id, &session_id)
        .replace(original_cwd, cwd);

    // Derive project key: replace non-alphanumeric with dash.
    let project_key: String = cwd
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();

    let projects_dir = tmp.path().join("claude/projects").join(&project_key);
    fs::create_dir_all(&projects_dir).expect("create CC project dir");

    let target_path = projects_dir.join(format!("{session_id}.jsonl"));
    fs::write(&target_path, &content).expect("write CC fixture");

    session_id
}

/// Set up a Codex session fixture in the temp dir.
#[allow(dead_code)]
fn setup_codex_fixture(tmp: &TempDir, fixture_name: &str, ext: &str) -> String {
    let source = fixtures_dir().join(format!("codex/{fixture_name}.{ext}"));
    let content = fs::read_to_string(&source)
        .unwrap_or_else(|e| panic!("Failed to read fixture {fixture_name}: {e}"));

    // For JSONL, extract session ID from session_meta payload.
    let session_id = if ext == "jsonl" {
        content
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "session_meta")
            .and_then(|v| v["payload"]["id"].as_str().map(String::from))
            .unwrap_or_else(|| "unknown".to_string())
    } else {
        // Legacy JSON.
        let root: serde_json::Value = serde_json::from_str(&content).unwrap();
        root["session"]["id"]
            .as_str()
            .unwrap_or("unknown")
            .to_string()
    };

    // Place in sessions dir with correct hierarchy.
    let sessions_dir = tmp.path().join("codex/sessions/2026/01/01");
    fs::create_dir_all(&sessions_dir).expect("create Codex sessions dir");

    let filename = format!("rollout-2026-01-01T00-00-00-{session_id}.{ext}");
    let target_path = sessions_dir.join(&filename);
    fs::write(&target_path, &content).expect("write Codex fixture");

    session_id
}

/// Set up a Gemini session fixture in the temp dir.
#[allow(dead_code)]
fn setup_gemini_fixture(tmp: &TempDir, fixture_name: &str) -> String {
    let source = fixtures_dir().join(format!("gemini/{fixture_name}.json"));
    let content = fs::read_to_string(&source)
        .unwrap_or_else(|e| panic!("Failed to read fixture {fixture_name}: {e}"));

    let root: serde_json::Value = serde_json::from_str(&content).unwrap();
    let session_id = root["sessionId"].as_str().unwrap_or("unknown").to_string();

    // Place in <hash>/chats/ directory.
    let hash_dir = tmp.path().join("gemini/tmp/testhash123/chats");
    fs::create_dir_all(&hash_dir).expect("create Gemini chats dir");

    let filename = format!("session-{session_id}.json");
    let target_path = hash_dir.join(&filename);
    fs::write(&target_path, &content).expect("write Gemini fixture");

    session_id
}

// ---------------------------------------------------------------------------
// Basic CLI tests
// ---------------------------------------------------------------------------

#[test]
fn cli_version_outputs_metadata() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("casr"));
}

#[test]
fn cli_help_outputs_usage() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Cross Agent Session Resumer"))
        .stdout(predicate::str::contains("resume"))
        .stdout(predicate::str::contains("list"))
        .stdout(predicate::str::contains("providers"));
}

#[test]
fn cli_no_args_shows_error() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .assert()
        .failure()
        .stderr(predicate::str::contains("Usage"));
}

#[test]
fn cli_invalid_subcommand_fails() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp).arg("nonexistent").assert().failure();
}

// ---------------------------------------------------------------------------
// Providers command
// ---------------------------------------------------------------------------

#[test]
fn cli_providers_succeeds() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .arg("providers")
        .assert()
        .success()
        .stdout(predicate::str::contains("Claude Code"))
        .stdout(predicate::str::contains("Codex"))
        .stdout(predicate::str::contains("Gemini"))
        .stdout(predicate::str::contains("Cursor"))
        .stdout(predicate::str::contains("Cline"))
        .stdout(predicate::str::contains("Aider"))
        .stdout(predicate::str::contains("Amp"))
        .stdout(predicate::str::contains("OpenCode"));
}

#[test]
fn cli_providers_json_is_valid() {
    let tmp = TempDir::new().unwrap();
    let output = casr_cmd(&tmp)
        .args(["--json", "providers"])
        .output()
        .expect("providers should run");

    assert!(output.status.success(), "providers --json should succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("providers --json should emit valid JSON");
    assert!(parsed.is_array(), "providers JSON should be an array");
}

// ---------------------------------------------------------------------------
// List command
// ---------------------------------------------------------------------------

#[test]
fn cli_list_empty_shows_helpful_message() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("No sessions found"));
}

#[test]
fn cli_list_finds_cc_sessions() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");
    casr_cmd(&tmp)
        .args(["list", "--workspace", "/data/projects/myapp"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&session_id));
}

#[test]
fn cli_list_shows_full_session_id_and_last_active_for_current_project_scope() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace).expect("create workspace");
    let workspace_str = workspace.to_string_lossy().to_string();
    let session_id = setup_cc_fixture_custom(
        &tmp,
        "cc_simple",
        Some(&workspace_str),
        Some("366bd160-20b3-4e69-b0be-5a559ef5ffec"),
    );

    casr_cmd(&tmp)
        .current_dir(&workspace)
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "current working-directory project",
        ))
        .stdout(predicate::str::contains("Last Active"))
        .stdout(predicate::str::contains("Size KB"))
        .stdout(predicate::str::contains("Unique Users"))
        .stdout(predicate::str::contains("Agent Avg Chars"))
        .stdout(predicate::str::contains("Tool Uses"))
        .stdout(predicate::str::contains(&session_id))
        .stdout(predicate::str::contains("…").not());
}

#[test]
fn cli_list_json_is_valid_array() {
    let tmp = TempDir::new().unwrap();
    setup_cc_fixture(&tmp, "cc_simple");
    let output = casr_cmd(&tmp)
        .args(["--json", "list", "--workspace", "/data/projects/myapp"])
        .output()
        .expect("list should run");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("list --json should emit valid JSON");
    assert!(
        parsed.is_object(),
        "list --json should be an envelope object"
    );
    assert_eq!(parsed["schema_version"], 2);
    let items = parsed["items"].as_array().expect("items should be array");
    assert!(!items.is_empty());
    let first = &items[0];
    assert!(first.get("file_size_kb").is_some());
    assert!(first.get("unique_user_messages").is_some());
    assert!(first.get("avg_agent_response_chars_rounded").is_some());
    assert!(first.get("tool_uses").is_some());
    assert!(first.get("schema_version").is_some());
    assert!(first.get("workspace_name").is_some());
    assert!(first.get("workspace_name_source").is_some());
}

#[test]
fn cli_list_limit_respects_bound() {
    let tmp = TempDir::new().unwrap();
    setup_cc_fixture(&tmp, "cc_simple");
    setup_cc_fixture_custom(&tmp, "cc_malformed", Some("/data/projects/myapp"), None);
    let output = casr_cmd(&tmp)
        .args([
            "--json",
            "list",
            "--workspace",
            "/data/projects/myapp",
            "--limit",
            "1",
        ])
        .output()
        .expect("list should run");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["items"].as_array().unwrap().len(), 1);
}

#[test]
fn cli_list_limit_applies_per_provider() {
    let tmp = TempDir::new().unwrap();
    setup_cc_fixture_custom(&tmp, "cc_simple", Some("/data/projects/backend"), None);
    setup_codex_fixture(&tmp, "codex_modern", "jsonl");

    let output = casr_cmd(&tmp)
        .args([
            "--json",
            "list",
            "--workspace",
            "/data/projects/backend",
            "--limit",
            "1",
        ])
        .output()
        .expect("list should run");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let sessions = parsed["items"]
        .as_array()
        .expect("list --json items should be an array");

    let mut counts_by_provider: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for session in sessions {
        let provider = session["provider"]
            .as_str()
            .expect("provider should be present")
            .to_string();
        *counts_by_provider.entry(provider).or_insert(0) += 1;
    }

    assert!(
        counts_by_provider.len() >= 2,
        "expected at least two providers in scoped list"
    );
    for (provider, count) in &counts_by_provider {
        assert!(
            *count <= 1,
            "expected per-provider limit=1, got {count} for provider {provider}"
        );
    }
}

/// Collect `session_id` values from a `list --json` invocation's stdout.
fn session_ids_from_json(output: &std::process::Output) -> Vec<String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("list --json should emit valid JSON");
    parsed["items"]
        .as_array()
        .expect("list --json items should be an array")
        .iter()
        .filter_map(|s| s["session_id"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn cli_list_all_lists_sessions_from_other_workspaces() {
    let tmp = TempDir::new().unwrap();
    let myapp_id = setup_cc_fixture(&tmp, "cc_simple"); // /data/projects/myapp
    let webapp_id = setup_cc_fixture(&tmp, "cc_complex"); // /data/projects/webapp

    // The default scope is the cwd, which matches neither fixture workspace.
    let scoped = casr_cmd(&tmp)
        .args(["--json", "list"])
        .output()
        .expect("list should run");
    assert!(scoped.status.success());
    let scoped_ids = session_ids_from_json(&scoped);
    assert!(
        !scoped_ids.contains(&myapp_id) && !scoped_ids.contains(&webapp_id),
        "cwd-scoped list must not surface other workspaces, got {scoped_ids:?}"
    );

    // `--all` lifts the workspace scope entirely.
    let all = casr_cmd(&tmp)
        .args(["--json", "list", "--all"])
        .output()
        .expect("list --all should run");
    assert!(all.status.success());
    let all_ids = session_ids_from_json(&all);
    assert!(
        all_ids.contains(&myapp_id),
        "expected the myapp session under --all, got {all_ids:?}"
    );
    assert!(
        all_ids.contains(&webapp_id),
        "expected the webapp session under --all, got {all_ids:?}"
    );
}

#[test]
fn cli_list_all_rejects_workspace_flag() {
    let tmp = TempDir::new().unwrap();
    let output = casr_cmd(&tmp)
        .args(["list", "--all", "--workspace", "/data/projects/myapp"])
        .output()
        .expect("list should run");
    assert!(
        !output.status.success(),
        "--all combined with --workspace must be rejected"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be used with"),
        "expected a clap conflict error, got: {stderr}"
    );
}

#[test]
fn cli_list_limit_zero_lifts_the_per_provider_cap() {
    let tmp = TempDir::new().unwrap();
    // 12 sessions in one workspace: more than the default limit of 10.
    let mut ids = Vec::new();
    for i in 0..12 {
        ids.push(setup_cc_fixture_custom(
            &tmp,
            "cc_simple",
            Some("/data/projects/myapp"),
            Some(&format!("aaaaaaaa-0000-4000-8000-limitzero{i:03}")),
        ));
    }

    let capped = casr_cmd(&tmp)
        .args(["--json", "list", "--workspace", "/data/projects/myapp"])
        .output()
        .expect("list should run");
    assert!(capped.status.success());
    assert_eq!(
        session_ids_from_json(&capped).len(),
        10,
        "the default limit should cap at 10"
    );

    let unlimited = casr_cmd(&tmp)
        .args([
            "--json",
            "list",
            "--workspace",
            "/data/projects/myapp",
            "--limit",
            "0",
        ])
        .output()
        .expect("list --limit 0 should run");
    assert!(unlimited.status.success());
    let unlimited_ids = session_ids_from_json(&unlimited);
    assert_eq!(
        unlimited_ids.len(),
        ids.len(),
        "--limit 0 should return every session, got {unlimited_ids:?}"
    );
}

#[cfg(unix)]
#[test]
fn cli_list_workspace_matches_symlink_spelling() {
    let tmp = TempDir::new().unwrap();
    // The session was recorded under the real directory; the filter names a
    // symlink to it. The spellings must reconcile (on macOS the same class of
    // divergence happens implicitly: /var vs /private/var).
    let real_ws = tmp.path().join("real-ws");
    std::fs::create_dir_all(&real_ws).unwrap();
    let link_ws = tmp.path().join("link-ws");
    std::os::unix::fs::symlink(&real_ws, &link_ws).unwrap();

    let recorded = real_ws.to_string_lossy().to_string();
    let session_id = setup_cc_fixture_custom(
        &tmp,
        "cc_simple",
        Some(&recorded),
        Some("bbbbbbbb-0000-4000-8000-symlinkspell"),
    );

    let output = casr_cmd(&tmp)
        .args([
            "--json",
            "list",
            "--workspace",
            link_ws.to_str().expect("utf-8 temp path"),
        ])
        .output()
        .expect("list should run");
    assert!(output.status.success());
    let ids = session_ids_from_json(&output);
    assert!(
        ids.contains(&session_id),
        "a symlink spelling of the workspace must match the recorded one, got {ids:?}"
    );
}

#[test]
fn cli_list_workspace_filter_filters_sessions() {
    let tmp = TempDir::new().unwrap();
    let myapp_id = setup_cc_fixture(&tmp, "cc_simple"); // /data/projects/myapp
    let webapp_id = setup_cc_fixture(&tmp, "cc_complex"); // /data/projects/webapp

    let output = casr_cmd(&tmp)
        .args(["--json", "list", "--workspace", "/data/projects/myapp"])
        .output()
        .expect("list should run");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let sessions = parsed["items"]
        .as_array()
        .expect("list --json items should be an array");

    assert!(
        sessions
            .iter()
            .any(|s| s["session_id"].as_str() == Some(&myapp_id)),
        "expected myapp session to be present"
    );
    assert!(
        !sessions
            .iter()
            .any(|s| s["session_id"].as_str() == Some(&webapp_id)),
        "expected webapp session to be filtered out"
    );
}

#[test]
fn cli_list_sort_messages_orders_descending() {
    let tmp = TempDir::new().unwrap();
    let simple_id = setup_cc_fixture(&tmp, "cc_simple");
    let complex_id =
        setup_cc_fixture_custom(&tmp, "cc_complex", Some("/data/projects/myapp"), None);

    let output = casr_cmd(&tmp)
        .args([
            "--json",
            "list",
            "--workspace",
            "/data/projects/myapp",
            "--sort",
            "messages",
            "--limit",
            "2",
        ])
        .output()
        .expect("list should run");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let sessions = parsed["items"]
        .as_array()
        .expect("list --json items should be an array");

    assert_eq!(sessions.len(), 2);
    assert_eq!(
        sessions[0]["session_id"].as_str(),
        Some(complex_id.as_str())
    );
    assert_eq!(sessions[1]["session_id"].as_str(), Some(simple_id.as_str()));
}

// ---------------------------------------------------------------------------
// Info command
// ---------------------------------------------------------------------------

#[test]
fn cli_info_shows_session_details() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");
    casr_cmd(&tmp)
        .args(["info", &session_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(&session_id))
        .stdout(predicate::str::contains("claude-code"))
        .stdout(predicate::str::contains("Messages:"));
}

#[test]
fn cli_info_json_is_valid() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");
    let output = casr_cmd(&tmp)
        .args(["--json", "info", &session_id])
        .output()
        .expect("info should run");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("info --json should emit valid JSON");
    assert_eq!(parsed["session_id"].as_str().unwrap(), session_id);
    assert_eq!(parsed["provider"].as_str().unwrap(), "claude-code");
}

#[test]
fn cli_info_unknown_session_fails() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .args(["info", "nonexistent-session-id"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Error"));
}

#[test]
fn cli_info_unknown_session_json_error() {
    let tmp = TempDir::new().unwrap();
    let output = casr_cmd(&tmp)
        .args(["--json", "info", "nonexistent-session-id"])
        .output()
        .expect("info should run");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value =
        serde_json::from_str(&stderr).expect("JSON error should be valid JSON");
    assert_eq!(parsed["ok"], false);
    assert!(parsed["error_type"].as_str().is_some());
}

// ---------------------------------------------------------------------------
// Resume command
// ---------------------------------------------------------------------------

#[test]
fn cli_resume_dry_run_does_not_write() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    // Resume CC→Codex with dry run.
    casr_cmd(&tmp)
        .args(["resume", "cod", &session_id, "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Would convert"));

    // Verify no Codex session files were written.
    let codex_sessions = tmp.path().join("codex/sessions");
    if codex_sessions.exists() {
        let entries: Vec<_> = walkdir::WalkDir::new(&codex_sessions)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .collect();
        assert!(
            entries.is_empty(),
            "Dry run should not write any files, but found: {:?}",
            entries
        );
    }
}

#[test]
fn cli_resume_writes_target_session() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    // Resume CC→Codex (actual write).
    casr_cmd(&tmp)
        .args(["resume", "cod", &session_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("claude-code"))
        .stdout(predicate::str::contains("codex"))
        .stdout(predicate::str::contains("Resume:"));

    // Verify a Codex session file was written.
    let codex_sessions = tmp.path().join("codex/sessions");
    assert!(
        codex_sessions.exists(),
        "Codex sessions dir should exist after conversion"
    );
    let files: Vec<_> = walkdir::WalkDir::new(&codex_sessions)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .collect();
    assert_eq!(
        files.len(),
        1,
        "Exactly one Codex session file should be written"
    );
}

#[test]
fn cli_resume_cc_to_codex_writes_each_tool_output_once() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_complex");

    casr_cmd(&tmp)
        .args(["resume", "cod", &session_id])
        .assert()
        .success();

    let rollout = walkdir::WalkDir::new(tmp.path().join("codex/sessions"))
        .into_iter()
        .filter_map(Result::ok)
        .find(|e| e.file_type().is_file())
        .expect("Codex rollout should be written");
    let content = std::fs::read_to_string(rollout.path()).unwrap();

    // Codex renders each tool call/result in its own block, so the pipeline
    // must not also synthesize `[Tool: …]` / `[Tool Output] …` message text:
    // the model would see every tool output twice.
    let mut rendered_results = 0;
    let mut edit_output_mentions = 0;
    for line in content.lines() {
        let entry: serde_json::Value = serde_json::from_str(line).unwrap();
        if entry["type"] != "response_item" {
            continue;
        }
        for block in entry["payload"]["content"].as_array().unwrap() {
            let text = block["text"].as_str().unwrap_or_default();
            edit_output_mentions += text.matches("Edit applied successfully").count();
            if block.get("casr_tool_result").is_some() {
                rendered_results += 1;
                continue;
            }
            assert!(
                !text.contains("[Tool Output]")
                    && !text.contains("[Tool Error]")
                    && !text.starts_with("[Tool: "),
                "message text duplicates a tool payload: {text}"
            );
        }
    }
    assert!(
        rendered_results > 0,
        "fixture tool results should be written as rendered blocks"
    );
    assert_eq!(
        edit_output_mentions, 1,
        "each tool output should reach the model exactly once"
    );
}

/// Claude Code harness records that must not reach another tool verbatim.
const CLAUDE_HARNESS_CHROME: [&str; 7] = [
    "<local-command-caveat>",
    "<bash-input>",
    "<bash-stdout>",
    "<system-reminder>",
    "<command-name>",
    "Base directory for this skill",
    "Claude in Chrome",
];

#[test]
fn cli_resume_cc_to_codex_translates_harness_records() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_harness_records");

    casr_cmd(&tmp)
        .args(["resume", "cod", &session_id])
        .assert()
        .success();

    let rollout = walkdir::WalkDir::new(tmp.path().join("codex/sessions"))
        .into_iter()
        .filter_map(Result::ok)
        .find(|e| e.file_type().is_file())
        .expect("Codex rollout should be written");
    let content = std::fs::read_to_string(rollout.path()).unwrap();
    for chrome in CLAUDE_HARNESS_CHROME {
        assert!(
            !content.contains(chrome),
            "rollout still carries {chrome:?}"
        );
    }

    let entries: Vec<serde_json::Value> = content
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // Codex resumes in the folder the session moved to, and loads its AGENTS.md.
    assert_eq!(entries[0]["payload"]["cwd"], "/data/projects/start/tool");

    // The UI transcript lists only what the user typed.
    let prompts: Vec<&str> = entries
        .iter()
        .filter(|e| e["type"] == "event_msg" && e["payload"]["type"] == "user_message")
        .map(|e| e["payload"]["message"].as_str().unwrap())
        .collect();
    assert_eq!(
        prompts,
        [
            "Why did the hook block that command?",
            "/review the parser changes",
            "Looks good. What should we rename?",
        ]
    );

    // The model sees the `!` command, both folders and the notification as
    // Codex's own context records.
    let model_user_texts: Vec<&str> = entries
        .iter()
        .filter(|e| e["type"] == "response_item" && e["payload"]["role"] == "user")
        .map(|e| e["payload"]["content"][0]["text"].as_str().unwrap())
        .collect();
    for (opener, expected) in [
        ("<user_shell_command>", 1),
        ("<environment_context>", 2),
        ("<codex_internal_context", 1),
    ] {
        assert_eq!(
            model_user_texts
                .iter()
                .filter(|text| text.starts_with(opener))
                .count(),
            expected,
            "{opener} records"
        );
    }
    assert_eq!(model_user_texts.len(), 7);
}

/// An empty thread index in the temp Codex home.
fn codex_thread_index(tmp: &TempDir) -> rusqlite::Connection {
    let home = tmp.path().join("codex");
    fs::create_dir_all(&home).unwrap();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL,
         title TEXT NOT NULL, first_user_message TEXT NOT NULL, preview TEXT NOT NULL)",
    )
    .unwrap();
    db
}

/// What Codex shows of the only thread in its list.
fn codex_thread_labels(db: &rusqlite::Connection) -> [String; 3] {
    db.query_row(
        "SELECT title, first_user_message, preview FROM threads",
        [],
        |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]),
    )
    .unwrap()
}

/// The moved session starts with a folder record, which must not show up as
/// its first prompt.
#[test]
fn cli_resume_to_codex_lists_the_thread_by_its_first_prompt() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_harness_records");
    let db = codex_thread_index(&tmp);

    casr_cmd(&tmp)
        .args(["resume", "cod", &session_id])
        .assert()
        .success();

    assert_eq!(
        codex_thread_labels(&db),
        ["Why did the hook block that command?"; 3]
    );
}

/// Codex puts the project instructions ahead of the first prompt.
#[test]
fn cli_codex_title_is_the_first_prompt() {
    let tmp = TempDir::new().unwrap();
    let id = "01a2a022-715c-7e70-a3a8-6b9a8357e054";
    let folder = tmp.path().join("codex/sessions/2026/12/22");
    fs::create_dir_all(&folder).unwrap();
    let message = |role: &str, text: &str| {
        json!({"type": "response_item", "timestamp": "2026-12-22T23:42:21Z", "payload": {
            "type": "message", "role": role, "content": [{"type": "input_text", "text": text}]}})
    };
    let rollout = [
        json!({"type": "session_meta", "timestamp": "2026-12-22T23:42:21Z",
               "payload": {"id": id, "cwd": "/w"}}),
        message(
            "user",
            "# AGENTS.md instructions for /w\n\n<INSTRUCTIONS>\nBe brief.\n</INSTRUCTIONS>",
        ),
        message("user", "Fix the parser"),
        message("assistant", "Done."),
    ]
    .map(|line| line.to_string());
    let name = format!("rollout-2026-12-22T17-42-21-{id}.jsonl");
    fs::write(folder.join(name), rollout.join("\n")).unwrap();

    let casr = |args: &[&str]| -> serde_json::Value {
        let output = casr_cmd(&tmp)
            .env("GROK_HOME", tmp.path().join("grok"))
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    assert_eq!(casr(&["info", id])["title"], "Fix the parser");
    let listed = casr(&["list", "--all"]);
    assert_eq!(listed["items"][0]["title"], "Fix the parser");
    // Grok stores the title. Claude Code shows the first prompt of the session,
    // so the instructions must not be in it.
    for target in ["cc", "grk"] {
        let written = casr(&["resume", target, id]);
        let new_id = written["target_session_id"].as_str().unwrap();
        let info = casr(&["info", new_id, "--source", target]);
        assert_eq!(info["title"], "Fix the parser", "{target}");
        assert_eq!(info["messages"], 2, "{target}");
    }
}

/// Codex's form of the context turns into Claude Code's again.
#[test]
fn cli_claude_session_through_codex_keeps_its_prompts() {
    let tmp = TempDir::new().unwrap();
    let id = setup_cc_fixture(&tmp, "cc_harness_records");
    let resume = |target: &str, id: &str| -> serde_json::Value {
        let output = casr_cmd(&tmp)
            .args(["--json", "resume", target, id])
            .output()
            .unwrap();
        assert!(output.status.success(), "{target}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let codex = resume("cod", &id);
    let back = resume("cc", codex["target_session_id"].as_str().unwrap());

    let content = fs::read_to_string(back["written_paths"][0].as_str().unwrap()).unwrap();
    let (mut prompts, mut context) = (Vec::new(), Vec::new());
    for line in content.lines() {
        let entry: serde_json::Value = serde_json::from_str(line).unwrap();
        let Some(text) = entry["message"]["content"].as_str() else {
            continue;
        };
        if entry["isMeta"] == true {
            context.push(text.to_string());
        } else {
            prompts.push(text.to_string());
        }
    }
    assert_eq!(
        prompts,
        [
            "Why did the hook block that command?",
            "/review the parser changes",
            "Looks good. What should we rename?",
        ]
    );
    let expected = [
        "Working directory: /data/projects/start\n",
        "$ git clone https://example.com/tool.git\n",
        "Working directory: /data/projects/start/tool\n",
        "<task-notification>",
    ];
    assert_eq!(context.len(), expected.len(), "{context:#?}");
    for (text, expected) in context.iter().zip(expected) {
        assert!(text.starts_with("<system-reminder>"), "{text}");
        assert!(text.contains(expected), "{text}");
    }
}

/// Claude Code warns on resume about a model it doesn't know. Its own models
/// survive a trip through Codex.
#[test]
fn cli_resume_to_claude_names_only_its_own_models() {
    let casr = |tmp: &TempDir, args: &[&str]| -> serde_json::Value {
        let output = casr_cmd(tmp).arg("--json").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    // Role and model of each record.
    let records = |written: &serde_json::Value| -> Vec<(String, Option<String>)> {
        fs::read_to_string(written["written_paths"][0].as_str().unwrap())
            .unwrap()
            .lines()
            .map(|line| {
                let entry: serde_json::Value = serde_json::from_str(line).unwrap();
                let model = entry["message"]["model"].as_str().map(String::from);
                (entry["type"].as_str().unwrap().to_string(), model)
            })
            .collect()
    };

    let tmp = TempDir::new().unwrap();
    let rollout = fixtures_dir().join("codex/codex_reasoning.jsonl");
    let source = rollout.to_str().unwrap();
    for flags in [&[][..], &["--keep-reasoning", "--enrich"]] {
        let args = [&["resume", "cc", "x", "--source", source][..], flags].concat();
        let records = records(&casr(&tmp, &args));
        assert!(records.iter().any(|(role, _)| role == "assistant"));
        for (role, model) in records {
            let expected = (role == "assistant").then_some("<synthetic>");
            assert_eq!(model.as_deref(), expected, "{flags:?} {role}");
        }
    }

    let id = setup_cc_fixture(&tmp, "cc_simple");
    let model = casr(&tmp, &["info", &id])["model_name"].clone();
    assert!(model.as_str().unwrap().starts_with("claude-"), "{model}");
    let codex = casr(&tmp, &["resume", "cod", &id]);
    let back = casr(
        &tmp,
        &["resume", "cc", codex["target_session_id"].as_str().unwrap()],
    );
    for (role, found) in records(&back) {
        let expected = (role == "assistant").then(|| model.as_str().unwrap());
        assert_eq!(found.as_deref(), expected, "{role}");
    }
}

/// A session that opens with a `!` command is titled by the first prompt, in
/// casr's own output and in the tool it goes to.
#[test]
fn cli_claude_title_has_no_harness_markup() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("claude/projects/-w");
    fs::create_dir_all(&project).unwrap();
    let id = "5f0c8a52-0000-4000-8000-000000000001";
    let records: Vec<String> = [
        ("user", "<bash-input>git status</bash-input>"),
        (
            "user",
            "<bash-stdout>On main</bash-stdout><bash-stderr></bash-stderr>",
        ),
        ("user", "Summarise the repo state"),
        ("assistant", "Clean tree on main."),
    ]
    .iter()
    .map(|(role, content)| {
        json!({"type": role, "sessionId": id, "cwd": "/w",
               "message": {"role": role, "content": content}})
        .to_string()
    })
    .collect();
    fs::write(project.join(format!("{id}.jsonl")), records.join("\n")).unwrap();
    let db = codex_thread_index(&tmp);

    let casr = |args: &[&str]| -> serde_json::Value {
        let output = casr_cmd(&tmp).arg("--json").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let title = "Summarise the repo state";
    assert_eq!(casr(&["info", id])["title"], title);
    assert_eq!(casr(&["list", "--all"])["items"][0]["title"], title);
    casr(&["resume", "cod", id]);
    assert_eq!(codex_thread_labels(&db), [title; 3]);
}

/// Codex names its files by the clock on the wall and lists threads by them.
#[cfg(unix)]
#[test]
fn cli_resume_to_codex_names_the_rollout_in_local_time() {
    // POSIX zones, which need no time zone database.
    for (zone, hours) in [("CST6", -6), ("JST-9", 9), ("UTC0", 0)] {
        let tmp = TempDir::new().unwrap();
        let session_id = setup_cc_fixture(&tmp, "cc_simple");
        casr_cmd(&tmp)
            .env("TZ", zone)
            .args(["resume", "cod", &session_id])
            .assert()
            .success();

        let sessions = tmp.path().join("codex/sessions");
        let rollout = walkdir::WalkDir::new(&sessions)
            .into_iter()
            .filter_map(Result::ok)
            .find(|e| e.file_type().is_file())
            .expect("Codex rollout should be written");
        let content = fs::read_to_string(rollout.path()).unwrap();
        let meta: serde_json::Value =
            serde_json::from_str(content.lines().next().unwrap()).unwrap();

        // The time inside the file stays UTC.
        let time = meta["payload"]["timestamp"].as_str().unwrap();
        assert!(time.ends_with('Z'), "{zone}: {time}");
        let local = time
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::offset(hours)));
        let id = meta["payload"]["id"].as_str().unwrap();
        assert_eq!(
            rollout.path().strip_prefix(&sessions).unwrap(),
            Path::new(&format!(
                "{}-{id}.jsonl",
                local.strftime("%Y/%m/%d/rollout-%Y-%m-%dT%H-%M-%S")
            )),
            "{zone}"
        );
        let id: uuid::Uuid = id.parse().unwrap();
        assert_eq!(id.get_version(), Some(uuid::Version::SortRand), "{zone}");
    }
}

/// A stand-in `codex` on PATH, ahead of any real one. It logs how casr ran
/// it, then answers like `codex migrate-rollouts --json` with `status` for
/// the thread it was given, or fails the way a Codex without that command
/// does when `exit_code` is not 0. Returns the PATH to run casr with.
#[cfg(unix)]
fn fake_codex_path(tmp: &TempDir, status: &str, exit_code: i32) -> String {
    use std::os::unix::fs::PermissionsExt;

    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let log = tmp.path().join("codex-calls.log");
    let script = format!(
        r#"#!/bin/sh
printf 'CODEX_HOME=%s %s\n' "$CODEX_HOME" "$*" >> '{log}'
if [ {exit_code} -ne 0 ]; then
  echo "error: unrecognized subcommand 'migrate-rollouts'" >&2
  echo "For more information, try '--help'." >&2
  exit {exit_code}
fi
printf '{{"outcomes":[{{"thread_id":"%s","status":"{status}","message":null}}]}}\n' "$3"
"#,
        log = log.display()
    );
    let codex = bin.join("codex");
    fs::write(&codex, script).unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// Make the temp Codex home look like one that keeps paginated history.
fn mark_codex_home_paginated(tmp: &TempDir) {
    let home = tmp.path().join("codex");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("thread_history_1.sqlite"), b"").unwrap();
}

fn resume_to_codex_json(tmp: &TempDir, path: &str) -> serde_json::Value {
    let session_id = setup_cc_fixture(tmp, "cc_simple");
    let output = casr_cmd(tmp)
        .env("PATH", path)
        .args(["--json", "resume", "cod", &session_id])
        .output()
        .unwrap();
    assert!(output.status.success(), "resume failed: {output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn codex_calls(tmp: &TempDir) -> Vec<String> {
    fs::read_to_string(tmp.path().join("codex-calls.log"))
        .map(|log| log.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

#[cfg(unix)]
#[test]
fn cli_resume_to_codex_moves_the_thread_to_paginated_history() {
    let tmp = TempDir::new().unwrap();
    mark_codex_home_paginated(&tmp);
    let path = fake_codex_path(&tmp, "migrated", 0);

    let json = resume_to_codex_json(&tmp, &path);
    let thread = json["target_session_id"].as_str().unwrap();
    assert_eq!(
        codex_calls(&tmp),
        [format!(
            "CODEX_HOME={} migrate-rollouts --thread {thread} --apply --json",
            tmp.path().join("codex").display()
        )]
    );
    let warnings = json["warnings"].to_string();
    assert!(
        !warnings.contains("paginated"),
        "unexpected warning: {warnings}"
    );
}

#[cfg(unix)]
#[test]
fn cli_resume_to_codex_warns_when_codex_cannot_migrate() {
    let tmp = TempDir::new().unwrap();
    mark_codex_home_paginated(&tmp);
    let path = fake_codex_path(&tmp, "migrated", 2);

    let json = resume_to_codex_json(&tmp, &path);
    let thread = json["target_session_id"].as_str().unwrap();
    let warning = json["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .find(|w| w.contains("paginated history"))
        .expect("a warning about paginated history");
    assert!(warning.contains("unrecognized subcommand"), "{warning}");
    assert!(
        warning.contains(&format!("codex migrate-rollouts --thread {thread} --apply")),
        "{warning}"
    );
}

#[cfg(unix)]
#[test]
fn cli_resume_to_codex_leaves_the_thread_alone_without_paginated_history() {
    let tmp = TempDir::new().unwrap();
    let path = fake_codex_path(&tmp, "migrated", 0);

    let json = resume_to_codex_json(&tmp, &path);
    assert!(codex_calls(&tmp).is_empty());
    assert!(!json["warnings"].to_string().contains("paginated"));
}

#[test]
fn cli_resume_cc_to_gemini_renders_harness_records_as_plain_text() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_harness_records");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "gmi", &session_id])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let written = walkdir::WalkDir::new(tmp.path().join("gemini"))
        .into_iter()
        .filter_map(Result::ok)
        .find(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "json"))
        .expect("Gemini session should be written");
    let content = std::fs::read_to_string(written.path()).unwrap();
    for chrome in CLAUDE_HARNESS_CHROME {
        assert!(
            !content.contains(chrome),
            "session still carries {chrome:?}"
        );
    }
    assert!(content.contains("The user ran a shell command themselves (not a request)"));
    assert!(content.contains("Working directory: /data/projects/start/tool"));
}

#[test]
fn cli_resume_json_output_is_valid() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "cod", &session_id, "--dry-run"])
        .output()
        .expect("resume should run");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("resume --json should emit valid JSON");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["source_provider"].as_str().unwrap(), "claude-code");
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "codex");
    assert_eq!(parsed["dry_run"], true);
}

#[test]
fn cli_resume_unknown_target_fails() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    casr_cmd(&tmp)
        .args(["resume", "nonexistent", &session_id])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Error"));
}

#[test]
fn cli_resume_unknown_session_fails() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .args(["resume", "cod", "nonexistent-session"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Error"));
}

#[test]
fn cli_resume_cc_to_gemini_works() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    casr_cmd(&tmp)
        .args(["resume", "gmi", &session_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("gemini"));

    // Verify Gemini file was written.
    let gemini_tmp = tmp.path().join("gemini/tmp");
    assert!(gemini_tmp.exists());
    let files: Vec<_> = walkdir::WalkDir::new(&gemini_tmp)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_type().is_file() && e.path().extension().is_some_and(|ext| ext == "json")
        })
        .collect();
    assert_eq!(
        files.len(),
        1,
        "Exactly one Gemini session file should be written"
    );
}

#[test]
fn cli_resume_shorthand_cod_flag_works() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    casr_cmd(&tmp)
        .args(["-cod", &session_id, "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Would convert"))
        .stdout(predicate::str::contains("codex"));
}

#[test]
fn cli_resume_shorthand_cc_flag_works() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_codex_fixture(&tmp, "codex_modern", "jsonl");

    casr_cmd(&tmp)
        .args(["-cc", &session_id, "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Would convert"))
        .stdout(predicate::str::contains("claude-code"));
}

#[test]
fn cli_resume_shorthand_gmi_flag_works_in_json_mode() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "-gmi", &session_id, "--dry-run"])
        .output()
        .expect("shorthand -gmi should run");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("shorthand -gmi should emit valid JSON");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["source_provider"].as_str().unwrap(), "claude-code");
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "gemini");
    assert_eq!(parsed["dry_run"], true);
}

#[test]
fn cli_resume_standard_name_claude_target_works() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_codex_fixture(&tmp, "codex_modern", "jsonl");

    casr_cmd(&tmp)
        .args(["resume", "claude", &session_id, "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Would convert"))
        .stdout(predicate::str::contains("claude-code"));
}

#[test]
fn cli_resume_source_standard_name_claude_works() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    casr_cmd(&tmp)
        .args([
            "resume",
            "codex",
            &session_id,
            "--source",
            "claude",
            "--dry-run",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Would convert"))
        .stdout(predicate::str::contains("claude-code"))
        .stdout(predicate::str::contains("codex"));
}

#[test]
fn cli_list_defaults_to_current_workspace_and_top_10() {
    let tmp = TempDir::new().unwrap();
    let current_ws = std::env::current_dir().expect("current dir should be available");
    let current_ws_str = current_ws.display().to_string();

    // Create 12 sessions in the current workspace context.
    for i in 0..12 {
        let sid = format!("11111111-1111-4111-8111-{i:012}");
        setup_cc_fixture_custom(&tmp, "cc_simple", Some(&current_ws_str), Some(&sid));
    }

    // Create one session in another workspace; default list should exclude it.
    let out_of_scope_sid = "99999999-9999-4999-8999-999999999999";
    setup_cc_fixture_custom(
        &tmp,
        "cc_simple",
        Some("/tmp/not-current-casr-workspace"),
        Some(out_of_scope_sid),
    );

    // Default list: current workspace + top 10 recent.
    let output = casr_cmd(&tmp)
        .args(["--json", "list"])
        .output()
        .expect("list should run");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("list --json should emit valid JSON");
    let arr = parsed["items"]
        .as_array()
        .expect("list --json items should be an array");

    assert_eq!(
        arr.len(),
        10,
        "default list should return the top 10 sessions"
    );
    for entry in arr {
        let ws = entry["workspace"].as_str().unwrap_or("");
        assert!(
            ws.starts_with(&current_ws_str),
            "default list should stay scoped to current workspace, got workspace={ws}"
        );
        let sid = entry["session_id"].as_str().unwrap_or("");
        assert_ne!(
            sid, out_of_scope_sid,
            "out-of-scope workspace session should not be included by default"
        );
    }

    // Explicit workspace override should include the out-of-scope session.
    let output = casr_cmd(&tmp)
        .args([
            "--json",
            "list",
            "--workspace",
            "/tmp/not-current-casr-workspace",
        ])
        .output()
        .expect("list --workspace should run");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("list --workspace --json should emit valid JSON");
    let arr = parsed["items"]
        .as_array()
        .expect("list --workspace --json items should be an array");
    assert!(
        arr.iter()
            .any(|e| e["session_id"].as_str() == Some(out_of_scope_sid)),
        "explicit workspace override should include out-of-scope fixture"
    );
}

#[test]
fn cli_list_provider_filter_accepts_claude_standard_name() {
    let tmp = TempDir::new().unwrap();
    setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args([
            "--json",
            "list",
            "--provider",
            "claude",
            "--workspace",
            "/data/projects/myapp",
        ])
        .output()
        .expect("list --provider claude should run");
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("list --json should emit valid JSON");
    let arr = parsed["items"]
        .as_array()
        .expect("list --json items should be an array");
    assert!(!arr.is_empty(), "should find at least one Claude session");
    assert!(
        arr.iter()
            .all(|entry| entry["provider"].as_str() == Some("claude-code")),
        "provider filter should only return Claude sessions"
    );
}

#[test]
fn cli_resume_cc_to_cursor_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "cur", &session_id])
        .output()
        .expect("resume should run");
    assert!(
        output.status.success(),
        "CC→Cursor conversion should succeed"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "cursor");
    let cursor_session_id = parsed["target_session_id"]
        .as_str()
        .expect("target_session_id should be present for non-dry-run");

    let cursor_db = tmp.path().join("cursor/User/globalStorage/state.vscdb");
    assert!(
        cursor_db.exists(),
        "Cursor DB should exist after CC→Cursor conversion"
    );

    casr_cmd(&tmp)
        .args(["--json", "info", cursor_session_id])
        .assert()
        .success();
}

#[test]
fn cli_resume_cursor_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let cursor_result = casr_cmd(&tmp)
        .args(["--json", "resume", "cur", &source_id])
        .output()
        .expect("CC→Cursor seed conversion should run");
    assert!(cursor_result.status.success());
    let cursor_json: serde_json::Value =
        serde_json::from_slice(&cursor_result.stdout).expect("seed conversion JSON should parse");
    let cursor_session_id = cursor_json["target_session_id"]
        .as_str()
        .expect("cursor target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", cursor_session_id, "--source", "cur"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("cursor"))
        .stdout(predicate::str::contains("claude-code"));
}

#[test]
fn cli_resume_cc_to_cline_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "cln", &session_id])
        .output()
        .expect("resume should run");
    assert!(
        output.status.success(),
        "CC→Cline conversion should succeed"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "cline");
    let cline_session_id = parsed["target_session_id"]
        .as_str()
        .expect("target_session_id should be present for non-dry-run");

    let cline_api = tmp
        .path()
        .join("cline/tasks")
        .join(cline_session_id)
        .join("api_conversation_history.json");
    assert!(
        cline_api.exists(),
        "Cline task API history should exist after CC→Cline conversion"
    );

    casr_cmd(&tmp)
        .args([
            "--json",
            "resume",
            "cc",
            cline_session_id,
            "--source",
            "cln",
            "--dry-run",
        ])
        .assert()
        .success();
}

#[test]
fn cli_resume_cline_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let cline_result = casr_cmd(&tmp)
        .args(["--json", "resume", "cln", &source_id])
        .output()
        .expect("CC→Cline seed conversion should run");
    assert!(cline_result.status.success());
    let cline_json: serde_json::Value =
        serde_json::from_slice(&cline_result.stdout).expect("seed conversion JSON should parse");
    let cline_session_id = cline_json["target_session_id"]
        .as_str()
        .expect("cline target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", cline_session_id, "--source", "cln"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("cline"))
        .stdout(predicate::str::contains("claude-code"));
}

#[test]
fn cli_resume_cc_to_amp_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "amp", &session_id])
        .output()
        .expect("resume should run");
    assert!(output.status.success(), "CC→Amp conversion should succeed");

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "amp");
    let amp_session_id = parsed["target_session_id"]
        .as_str()
        .expect("target_session_id should be present for non-dry-run");

    let amp_thread = tmp
        .path()
        .join("amp/threads")
        .join(format!("{amp_session_id}.json"));
    assert!(
        amp_thread.exists(),
        "Amp thread file should exist after CC→Amp conversion"
    );
    let warnings = parsed["warnings"].to_string();
    let instead = format!("amp threads import claude {session_id}");
    assert!(warnings.contains(&instead), "{warnings}");

    casr_cmd(&tmp)
        .args([
            "--json",
            "resume",
            "cc",
            amp_session_id,
            "--source",
            "amp",
            "--dry-run",
        ])
        .assert()
        .success();
}

#[test]
fn cli_resume_amp_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let amp_result = casr_cmd(&tmp)
        .args(["--json", "resume", "amp", &source_id])
        .output()
        .expect("CC→Amp seed conversion should run");
    assert!(amp_result.status.success());
    let amp_json: serde_json::Value =
        serde_json::from_slice(&amp_result.stdout).expect("seed conversion JSON should parse");
    let amp_session_id = amp_json["target_session_id"]
        .as_str()
        .expect("amp target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", amp_session_id, "--source", "amp"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("amp"))
        .stdout(predicate::str::contains("claude-code"));
}

/// Current Amp has its threads on a server, and `amp threads export` prints
/// them.
#[test]
fn cli_resume_reads_a_thread_that_amp_exported() {
    let tmp = TempDir::new().unwrap();
    let thread = fixtures_dir().join("amp/exported_thread.json");
    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "cc"])
        .arg("T-cccccccc-cccc-4ccc-8ccc-cccccccccccc")
        .arg("--source")
        .arg(&thread)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["source_provider"], "amp");

    let written = fs::read_to_string(parsed["written_paths"][0].as_str().unwrap()).unwrap();
    let places: Vec<_> = [
        "git status --short",
        "List the files, then read todo.txt",
        "Listing them.",
        "notes.txt\\nsrc",
        "File does not exist.",
        "Exit code 2",
        "two checks fail",
        "There is no todo.txt.\"",
    ]
    .iter()
    .map(|text| written.find(text).unwrap_or_else(|| panic!("no {text}")))
    .collect();
    assert!(places.is_sorted(), "{places:?}");
    assert!(!written.contains("NOT_FOR_THE_MODEL"));
}

/// Amp's `info` messages have a role that no other tool knows. Codex sends the
/// roles to an API that refuses such a request, and Vibe can't open the file.
#[test]
fn cli_writes_no_role_that_the_target_does_not_know() {
    let tmp = TempDir::new().unwrap();
    let thread = fixtures_dir().join("amp/exported_thread.json");
    for (target, role, known) in [
        (
            "cod",
            "/payload/role",
            &["user", "assistant", "system", "developer"],
        ),
        ("vib", "/role", &["user", "assistant", "system", "tool"]),
    ] {
        let output = casr_cmd(&tmp)
            .args(["--json", "resume", target, "x", "--source"])
            .arg(&thread)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let messages = parsed["written_paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|path| path.as_str())
            .find(|path| path.ends_with(".jsonl"))
            .unwrap();
        let messages = fs::read_to_string(messages).unwrap();
        assert!(messages.contains("two checks fail"), "{target}");
        let roles: Vec<String> = messages
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter_map(|line| Some(line.pointer(role)?.as_str()?.to_string()))
            .collect();
        assert!(roles.len() >= 7, "{target}: {roles:?}");
        assert!(
            roles.iter().all(|role| known.contains(&role.as_str())),
            "{target}: {roles:?}"
        );
    }
}

#[test]
fn cli_resume_cc_to_aider_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "aid", &session_id])
        .output()
        .expect("resume should run");
    assert!(
        output.status.success(),
        "CC→Aider conversion should succeed"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "aider");
    let aider_session_id = parsed["target_session_id"]
        .as_str()
        .expect("target_session_id should be present for non-dry-run");

    let aider_history = tmp.path().join("aider/.aider.chat.history.md");
    assert!(
        aider_history.exists(),
        "Aider history file should exist after CC→Aider conversion"
    );

    casr_cmd(&tmp)
        .args([
            "--json",
            "resume",
            "cc",
            aider_session_id,
            "--source",
            "aid",
            "--dry-run",
        ])
        .assert()
        .success();
}

#[test]
fn cli_resume_aider_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let aider_result = casr_cmd(&tmp)
        .args(["--json", "resume", "aid", &source_id])
        .output()
        .expect("CC→Aider seed conversion should run");
    assert!(aider_result.status.success());
    let aider_json: serde_json::Value =
        serde_json::from_slice(&aider_result.stdout).expect("seed conversion JSON should parse");
    let aider_session_id = aider_json["target_session_id"]
        .as_str()
        .expect("aider target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", aider_session_id, "--source", "aid"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("aider"))
        .stdout(predicate::str::contains("claude-code"));
}

#[test]
fn cli_resume_cc_to_opencode_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "opc", &session_id])
        .output()
        .expect("resume should run");
    assert!(
        output.status.success(),
        "CC→OpenCode conversion should succeed"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "opencode");
    let opencode_session_id = parsed["target_session_id"]
        .as_str()
        .expect("target_session_id should be present for non-dry-run");

    let opencode_db = tmp.path().join("opencode/opencode.db");
    assert!(
        opencode_db.exists(),
        "OpenCode DB should exist after CC→OpenCode conversion"
    );

    // The new id belongs to the OpenCode copy alone, so no --source is needed.
    let info = casr_cmd(&tmp)
        .args(["--json", "info", opencode_session_id])
        .output()
        .expect("info should run");
    assert!(info.status.success(), "info should succeed");
    let info_json: serde_json::Value =
        serde_json::from_slice(&info.stdout).expect("info --json should parse");
    assert_eq!(info_json["provider"].as_str().unwrap(), "opencode");
}

#[test]
fn cli_resume_opencode_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");

    let opencode_result = casr_cmd(&tmp)
        .args(["--json", "resume", "opc", &source_id])
        .output()
        .expect("CC→OpenCode seed conversion should run");
    assert!(opencode_result.status.success());
    let opencode_json: serde_json::Value =
        serde_json::from_slice(&opencode_result.stdout).expect("seed conversion JSON should parse");
    let opencode_session_id = opencode_json["target_session_id"]
        .as_str()
        .expect("opencode target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", opencode_session_id, "--source", "opc"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("opencode"))
        .stdout(predicate::str::contains("claude-code"));
}

// ---------------------------------------------------------------------------
// ChatGPT conversions
// ---------------------------------------------------------------------------

#[test]
fn cli_resume_cc_to_chatgpt_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "gpt", &session_id])
        .output()
        .expect("resume should run");
    assert!(
        output.status.success(),
        "CC→ChatGPT conversion should succeed"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "chatgpt");
    let gpt_session_id = parsed["target_session_id"]
        .as_str()
        .expect("target_session_id should be present for non-dry-run");

    casr_cmd(&tmp)
        .args(["--json", "info", gpt_session_id])
        .assert()
        .success();
}

#[test]
fn cli_resume_chatgpt_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let gpt_result = casr_cmd(&tmp)
        .args(["--json", "resume", "gpt", &source_id])
        .output()
        .expect("CC→ChatGPT seed conversion should run");
    assert!(gpt_result.status.success());
    let gpt_json: serde_json::Value =
        serde_json::from_slice(&gpt_result.stdout).expect("seed conversion JSON should parse");
    let gpt_session_id = gpt_json["target_session_id"]
        .as_str()
        .expect("chatgpt target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", gpt_session_id, "--source", "gpt"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("chatgpt"))
        .stdout(predicate::str::contains("claude-code"));
}

// ---------------------------------------------------------------------------
// ClawdBot conversions
// ---------------------------------------------------------------------------

#[test]
fn cli_resume_cc_to_clawdbot_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "cwb", &session_id])
        .output()
        .expect("resume should run");
    assert!(
        output.status.success(),
        "CC→ClawdBot conversion should succeed"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "clawdbot");
    assert!(parsed["target_session_id"].as_str().is_some());

    // Verify written file exists on disk.
    let written_paths = parsed["written_paths"].as_array().unwrap();
    assert!(!written_paths.is_empty(), "should have written paths");
    let path = std::path::Path::new(written_paths[0].as_str().unwrap());
    assert!(path.exists(), "ClawdBot output file should exist on disk");
    let warnings = parsed["warnings"].to_string();
    let instead = format!("casr resume ocl {session_id}");
    assert!(warnings.contains(&instead), "{warnings}");
}

/// ClawdBot had the format of OpenClaw before it got that name.
#[test]
fn cli_a_real_clawdbot_folder_is_read_as_openclaws() {
    const ID: &str = "33333333-0000-4000-8000-000000000001";
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("home/.clawdbot");
    let sessions = state.join("agents/main/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let time = "2026-01-20T10:00:00.000Z";
    let message = |id: &str, parent: Option<&str>, role: &str| {
        serde_json::json!({"type": "message", "id": id, "parentId": parent, "timestamp": time,
            "message": {"role": role, "content": [{"type": "text", "text": id}]}})
    };
    let lines = [
        serde_json::json!({"type": "session", "version": 3, "id": ID, "timestamp": time,
            "cwd": "/data/app"}),
        message("ask", None, "user"),
        message("answer", Some("ask"), "assistant"),
    ];
    let text = lines.map(|line| line.to_string()).join("\n");
    fs::write(sessions.join(format!("{ID}.jsonl")), text).unwrap();

    let output = casr_cmd(&tmp)
        .env_remove("OPENCLAW_HOME")
        .env("OPENCLAW_STATE_DIR", &state)
        .args(["--json", "resume", "cc", ID])
        .output()
        .unwrap();
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["source_provider"], "openclaw");
    let id = result["target_session_id"].as_str().unwrap();
    let info = casr_json(&tmp, &["info", id, "--source", "cc"]);
    assert_eq!(info["messages"], 2);
    assert_eq!(info["workspace"], "/data/app");
}

#[test]
fn cli_resume_clawdbot_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let cwb_result = casr_cmd(&tmp)
        .args(["--json", "resume", "cwb", &source_id])
        .output()
        .expect("CC→ClawdBot seed conversion should run");
    assert!(cwb_result.status.success());
    let cwb_json: serde_json::Value =
        serde_json::from_slice(&cwb_result.stdout).expect("seed conversion JSON should parse");
    let cwb_session_id = cwb_json["target_session_id"]
        .as_str()
        .expect("clawdbot target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", cwb_session_id, "--source", "cwb"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("clawdbot"))
        .stdout(predicate::str::contains("claude-code"));
}

// ---------------------------------------------------------------------------
// Vibe conversions
// ---------------------------------------------------------------------------

#[test]
fn cli_resume_cc_to_vibe_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "vib", &session_id])
        .output()
        .expect("resume should run");
    assert!(output.status.success(), "CC→Vibe conversion should succeed");

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "vibe");
    assert!(parsed["target_session_id"].as_str().is_some());

    // Verify written file exists on disk.
    let written_paths = parsed["written_paths"].as_array().unwrap();
    assert!(!written_paths.is_empty(), "should have written paths");
    let path = std::path::Path::new(written_paths[0].as_str().unwrap());
    assert!(path.exists(), "Vibe output file should exist on disk");
}

#[test]
fn cli_resume_vibe_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let vibe_result = casr_cmd(&tmp)
        .args(["--json", "resume", "vib", &source_id])
        .output()
        .expect("CC→Vibe seed conversion should run");
    assert!(vibe_result.status.success());
    let vibe_json: serde_json::Value =
        serde_json::from_slice(&vibe_result.stdout).expect("seed conversion JSON should parse");
    let vibe_session_id = vibe_json["target_session_id"]
        .as_str()
        .expect("vibe target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", vibe_session_id, "--source", "vib"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("vibe"))
        .stdout(predicate::str::contains("claude-code"));
}

/// Vibe finds a session by the start of its ID in the name of the folder, and
/// wants `meta.json` in it. That says where the session belongs, too.
#[test]
fn cli_vibe_sessions_are_in_the_folders_vibe_looks_for() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");
    let workspace = tmp.path().join("work");
    let workspace = workspace.to_str().unwrap();
    let original = casr_json(&tmp, &["info", &source_id]);

    let there = casr_json(&tmp, &["resume", "vib", &source_id]);
    let id = there["target_session_id"].as_str().unwrap();
    assert_eq!(there["resume_command"], format!("vibe --resume {id}"));

    let messages = Path::new(there["written_paths"][0].as_str().unwrap());
    let folder = messages.parent().unwrap();
    assert_eq!(
        folder.parent(),
        Some(&*tmp.path().join("vibe/logs/session"))
    );
    let name = folder.file_name().unwrap().to_str().unwrap();
    let parts: Vec<&str> = name.split('_').collect();
    assert_eq!(parts.len(), 4, "{name}");
    assert_eq!((parts[0], parts[3]), ("session", &id[..8]));
    assert_eq!((parts[1].len(), parts[2].len()), (8, 6), "{name}");

    let metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(folder.join("meta.json")).unwrap()).unwrap();
    assert_eq!(metadata["session_id"], id);
    assert_eq!(metadata["environment"]["working_directory"], workspace);
    let lines = fs::read_to_string(messages).unwrap().lines().count();
    assert_eq!(metadata["total_messages"], lines);

    // The start of the ID and the name of the folder find it as well.
    for wanted in [id, &id[..8], name] {
        let info = casr_json(&tmp, &["info", wanted, "--source", "vib"]);
        assert_eq!(info["session_id"], id, "{wanted}");
        assert_eq!(info["title"], original["title"]);
    }
    let list = casr_json(
        &tmp,
        &["list", "--workspace", workspace, "--provider", "vib"],
    );
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list:#}");
    assert_eq!(list["items"][0]["session_id"], id);

    // And back: a new session with the same title in the same folder.
    let back = casr_json(&tmp, &["resume", "cc", id]);
    let back = casr_json(&tmp, &["info", back["target_session_id"].as_str().unwrap()]);
    for field in ["title", "workspace", "messages"] {
        assert_eq!(back[field], original[field], "{field}");
    }
}

/// `VIBE_HOME` is Vibe's own variable for its home folder. casr used to read it
/// as the folder with the sessions, and wrote only the messages.
#[test]
fn cli_vibe_sessions_of_every_age_are_read() {
    const NATIVE: &str = "21c78d65-08d1-5ba9-2f1d-4d6bc8be4417";
    const OLD: &str = "aaaaaaaa-1111-4222-8333-444444444441";
    let tmp = TempDir::new().unwrap();
    let fixture = fixtures_dir().join("vibe/session_20261223_010956_21c78d65");
    let place = |folder: &str| {
        let folder = tmp.path().join("vibe").join(folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    };
    let native = place("logs/session/session_20261223_010956_21c78d65");
    for file in ["messages.jsonl", "meta.json"] {
        fs::copy(fixture.join(file), native.join(file)).unwrap();
    }
    let old = [OLD, &format!("logs/session/{OLD}")[..]].map(place);
    fs::copy(
        fixtures_dir().join("vibe/messages.jsonl"),
        old[0].join("messages.jsonl"),
    )
    .unwrap();
    let listed = || -> Vec<(String, String, Option<String>)> {
        let list = casr_json(&tmp, &["list", "--all", "--provider", "vib"]);
        let text = |value: &serde_json::Value| value.as_str().map(String::from);
        let items = list["items"].as_array().unwrap().iter();
        let mut items: Vec<_> = items
            .map(|item| {
                (
                    text(&item["session_id"]).unwrap(),
                    text(&item["title"]).unwrap(),
                    text(&item["workspace"]),
                )
            })
            .collect();
        items.sort();
        items
    };
    let expected = [
        (
            NATIVE.to_string(),
            "Read a note".to_string(),
            Some("/data/projects/app".to_string()),
        ),
        (
            OLD.to_string(),
            "Create a simple HTTP server in Go".to_string(),
            None,
        ),
    ];
    assert_eq!(listed(), expected);

    // An older casr had written there if the variable wasn't set.
    fs::rename(old[0].join("messages.jsonl"), old[1].join("messages.jsonl")).unwrap();
    assert_eq!(listed(), expected);

    casr_json(&tmp, &["resume", "cc", OLD]);
    let there = casr_json(&tmp, &["resume", "cc", NATIVE]);
    let written = fs::read_to_string(there["written_paths"][0].as_str().unwrap()).unwrap();
    for expected in ["Read the note, please.", "call00002", "missing.txt"] {
        assert!(written.contains(expected), "{expected}");
    }
    assert!(!written.contains("tool_error"), "{written}");
}

const VIBE_STORED: &str = "bbbbbbbb-2222-4333-8444-555555555551";

/// Put the recorded session of Vibe's store there under the given ID.
fn place_vibe_stored(tmp: &TempDir, id: &str) -> PathBuf {
    let source = fixtures_dir().join("vibe/unified").join(VIBE_STORED);
    let folder = tmp.path().join("vibe/logs/session/unified").join(id);
    for entry in walkdir::WalkDir::new(&source) {
        let entry = entry.unwrap();
        let path = folder.join(entry.path().strip_prefix(&source).unwrap());
        if entry.file_type().is_dir() {
            fs::create_dir_all(path).unwrap();
        } else {
            let content = fs::read_to_string(entry.path()).unwrap();
            fs::write(path, content.replace(VIBE_STORED, id)).unwrap();
        }
    }
    folder
}

/// Change what a stored session says about where it comes from.
fn change_vibe_runtime(folder: &Path, change: impl Fn(&mut serde_json::Value)) {
    let path = folder.join("generations/0000000000000169/runtime-state.json");
    let mut state = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    change(&mut state);
    fs::write(path, state.to_string()).unwrap();
}

#[test]
fn cli_sessions_of_vibes_store_are_read() {
    let tmp = TempDir::new().unwrap();
    place_vibe_stored(&tmp, VIBE_STORED);
    let child = place_vibe_stored(&tmp, "child-1");
    change_vibe_runtime(&child, |state| {
        state["identity"]["kind"] = "subagent".into()
    });

    let list = casr_json(&tmp, &["list", "--all", "--provider", "vib"]);
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list:#}");
    let item = &list["items"][0];
    for (name, expected) in [
        ("session_id", json!(VIBE_STORED)),
        ("title", json!("Read the note, please.")),
        ("workspace", json!("/data/projects/app")),
        ("messages", json!(43)),
    ] {
        assert_eq!(item[name], expected, "{name}");
    }
    let info = casr_json(&tmp, &["info", &VIBE_STORED[..8]]);
    assert_eq!(info["session_id"], VIBE_STORED);
    assert_eq!(info["model_name"], "example-model");

    let there = casr_json(&tmp, &["resume", "cc", VIBE_STORED, "--keep-reasoning"]);
    let written = fs::read_to_string(there["written_paths"][0].as_str().unwrap()).unwrap();
    let records: Vec<serde_json::Value> = written
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let blocks: Vec<&serde_json::Value> = records
        .iter()
        .filter_map(|record| record["message"]["content"].as_array())
        .flatten()
        .collect();
    let of_type = |name: &str| blocks.iter().filter(|b| b["type"] == name).count();
    assert_eq!((of_type("tool_use"), of_type("tool_result")), (9, 9));
    let failed = blocks.iter().filter(|b| b["is_error"] == true).count();
    assert_eq!(failed, 3);
    for expected in [
        "Thinking about \\\"Run it\\\".",
        "Summary of the conversation up to this point:",
        "$ exit 4",
        "client interrupt",
        "Local answer 16.",
    ] {
        assert!(written.contains(expected), "{expected}");
    }

    let without = casr_json(&tmp, &["resume", "cc", VIBE_STORED]);
    let written = fs::read_to_string(without["written_paths"][0].as_str().unwrap()).unwrap();
    assert!(!written.contains("Thinking about"), "{written}");
}

/// Vibe gives an older session a new ID when it takes it over. The older folder
/// stays, without the turns that follow.
#[test]
fn cli_a_session_that_vibe_took_over_goes_on_in_its_store() {
    let tmp = TempDir::new().unwrap();
    let original = setup_cc_fixture(&tmp, "cc_simple");
    let there = casr_json(&tmp, &["resume", "vib", &original]);
    let older = there["target_session_id"].as_str().unwrap();
    let ids = || -> Vec<String> {
        let list = casr_json(&tmp, &["list", "--all", "--provider", "vib"]);
        let items = list["items"].as_array().unwrap().iter();
        items
            .map(|item| item["session_id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(ids(), [older]);

    // The one that was taken over first is the one Vibe opens.
    for (id, time) in [
        ("later", "2026-12-23T02:00:00Z"),
        (VIBE_STORED, "2026-12-23T01:00:00Z"),
    ] {
        let folder = place_vibe_stored(&tmp, id);
        change_vibe_runtime(&folder, |state| {
            state["import_provenance"] = json!({
                "imported_at": time,
                "source": {"backend": "legacy", "session_id": older},
            });
        });
    }
    let mut listed = ids();
    listed.sort();
    assert_eq!(listed, [VIBE_STORED, "later"]);
    let info = casr_json(&tmp, &["info", older]);
    assert_eq!(info["session_id"], VIBE_STORED);
    assert_eq!(info["messages"], 43);
}

#[test]
fn cli_a_store_of_vibe_that_cannot_be_read_is_reported() {
    let tmp = TempDir::new().unwrap();
    let folder = place_vibe_stored(&tmp, VIBE_STORED);
    for chunk in fs::read_dir(folder.join("chunks")).unwrap() {
        let path = chunk.unwrap().path();
        if fs::read_to_string(&path)
            .unwrap()
            .contains("compaction_summary")
        {
            fs::remove_file(path).unwrap();
        }
    }
    let there = casr_json(&tmp, &["resume", "cc", VIBE_STORED, "--dry-run"]);
    let warnings = there["warnings"].to_string();
    assert!(warnings.contains("chunks"), "{warnings}");

    let current = folder.join("CURRENT");
    let content = fs::read_to_string(&current).unwrap();
    let newer = content.replace("\"store_format_minor\":10", "\"store_format_minor\":99");
    assert_ne!(newer, content);
    fs::write(&current, newer).unwrap();
    let error = casr_json_error(&tmp, &["resume", "cc", VIBE_STORED]).to_string();
    assert!(
        error.contains("version 99") && error.contains("CURRENT"),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// Factory conversions
// ---------------------------------------------------------------------------

#[test]
fn cli_resume_cc_to_factory_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "fac", &session_id])
        .output()
        .expect("resume should run");
    assert!(
        output.status.success(),
        "CC→Factory conversion should succeed"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "factory");
    assert!(parsed["target_session_id"].as_str().is_some());

    // Verify written file exists on disk.
    let written_paths = parsed["written_paths"].as_array().unwrap();
    assert!(!written_paths.is_empty(), "should have written paths");
    let path = std::path::Path::new(written_paths[0].as_str().unwrap());
    assert!(path.exists(), "Factory output file should exist on disk");
}

/// Factory's program is called `droid`. It counts without any session, too.
#[cfg(unix)]
#[test]
fn cli_factory_is_detected_by_its_program() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let factory = || {
        let output = casr_cmd(&tmp)
            .env("PATH", &bin)
            .args(["--json", "providers"])
            .output()
            .expect("providers should run");
        let providers: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let mut providers = providers.as_array().unwrap().iter();
        providers.find(|p| p["slug"] == "factory").unwrap().clone()
    };
    assert_eq!(factory()["installed"], false);

    let droid = bin.join("droid");
    fs::write(&droid, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&droid, fs::Permissions::from_mode(0o755)).unwrap();
    let found = factory();
    assert_eq!(found["installed"], true);
    assert_eq!(found["evidence"], json!(["droid binary found in PATH"]));
}

#[test]
fn cli_resume_factory_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let factory_result = casr_cmd(&tmp)
        .args(["--json", "resume", "fac", &source_id])
        .output()
        .expect("CC→Factory seed conversion should run");
    assert!(factory_result.status.success());
    let factory_json: serde_json::Value =
        serde_json::from_slice(&factory_result.stdout).expect("seed conversion JSON should parse");
    let factory_session_id = factory_json["target_session_id"]
        .as_str()
        .expect("factory target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", factory_session_id, "--source", "fac"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("factory"))
        .stdout(predicate::str::contains("claude-code"));
}

// ---------------------------------------------------------------------------
// OpenClaw conversions
// ---------------------------------------------------------------------------

#[test]
fn cli_resume_cc_to_openclaw_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "ocl", &session_id])
        .output()
        .expect("resume should run");
    assert!(
        output.status.success(),
        "CC→OpenClaw conversion should succeed"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "openclaw");
    assert!(parsed["target_session_id"].as_str().is_some());

    // Verify written file exists on disk.
    let written_paths = parsed["written_paths"].as_array().unwrap();
    assert!(!written_paths.is_empty(), "should have written paths");
    let path = std::path::Path::new(written_paths[0].as_str().unwrap());
    assert!(path.exists(), "OpenClaw output file should exist on disk");
}

#[test]
fn cli_resume_openclaw_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let openclaw_result = casr_cmd(&tmp)
        .args(["--json", "resume", "ocl", &source_id])
        .output()
        .expect("CC→OpenClaw seed conversion should run");
    assert!(openclaw_result.status.success());
    let openclaw_json: serde_json::Value =
        serde_json::from_slice(&openclaw_result.stdout).expect("seed conversion JSON should parse");
    let openclaw_session_id = openclaw_json["target_session_id"]
        .as_str()
        .expect("openclaw target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", openclaw_session_id, "--source", "ocl"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("openclaw"))
        .stdout(predicate::str::contains("claude-code"));
}

// ---------------------------------------------------------------------------
// Pi-Agent conversions
// ---------------------------------------------------------------------------

#[test]
fn cli_resume_cc_to_piagent_works_and_is_discoverable() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");

    let output = casr_cmd(&tmp)
        .args(["--json", "resume", "pi", &session_id])
        .output()
        .expect("resume should run");
    assert!(
        output.status.success(),
        "CC→PiAgent conversion should succeed"
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("resume --json output should parse");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["target_provider"].as_str().unwrap(), "pi-agent");
    assert!(parsed["target_session_id"].as_str().is_some());

    // Verify written file exists on disk.
    let written_paths = parsed["written_paths"].as_array().unwrap();
    assert!(!written_paths.is_empty(), "should have written paths");
    let path = std::path::Path::new(written_paths[0].as_str().unwrap());
    assert!(path.exists(), "PiAgent output file should exist on disk");

    // `pi --continue` only looks into the folder of the working directory.
    let header: serde_json::Value =
        serde_json::from_str(fs::read_to_string(path).unwrap().lines().next().unwrap()).unwrap();
    let cwd = header["cwd"].as_str().unwrap();
    let folder = format!("--{}--", cwd.trim_start_matches('/').replace('/', "-"));
    assert_eq!(
        path.parent().unwrap(),
        tmp.path().join("pi-agent/sessions").join(folder)
    );
}

/// What the user went back from stays in Pi's file, but is no longer part of the
/// conversation. A `!` command is, and not as a prompt.
#[test]
fn cli_resume_piagent_converts_the_live_branch() {
    const ID: &str = "019b0c4e-0000-7000-8000-00000000000d";
    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("pi-agent/sessions/--w--");
    fs::create_dir_all(&folder).unwrap();
    let entry = |id: &str, parent: Option<&str>, message: serde_json::Value| {
        json!({"type": "message", "id": id, "parentId": parent,
               "timestamp": "2026-12-01T10:00:00Z", "message": message})
    };
    let answer =
        |text: &str| json!({"role": "assistant", "content": [{"type": "text", "text": text}]});
    let entries = [
        json!({"type": "session", "version": 3, "id": ID, "cwd": "/w"}),
        entry("a", None, json!({"role": "user", "content": "First"})),
        entry("b", Some("a"), answer("First answer")),
        entry(
            "c",
            Some("b"),
            json!({"role": "user", "content": "Abandoned"}),
        ),
        entry("d", Some("c"), answer("Abandoned answer")),
        entry(
            "e",
            Some("b"),
            json!({"role": "bashExecution", "command": "git status", "output": "clean"}),
        ),
        entry("f", Some("e"), json!({"role": "user", "content": "Second"})),
        entry("g", Some("f"), answer("Second answer")),
    ];
    let name = format!("2026-12-01T10-00-00-000Z_{ID}.jsonl");
    fs::write(
        folder.join(name),
        entries.map(|entry| entry.to_string()).join("\n"),
    )
    .unwrap();

    assert_eq!(casr_json(&tmp, &["info", ID])["messages"], 5);
    for (target, command) in [
        ("cc", "\"isMeta\":true"),
        ("cod", "<user_shell_command>"),
        ("pi", "The user ran a shell command themselves"),
    ] {
        let source = if target == "pi" { "--enrich" } else { "--json" };
        let written = casr_json(&tmp, &["resume", target, ID, "--source", "pi", source]);
        let file = fs::read_to_string(written["written_paths"][0].as_str().unwrap()).unwrap();
        assert!(!file.contains("Abandoned"), "{target}");
        assert!(file.contains("Second answer"), "{target}");
        let line = file.lines().find(|line| line.contains("git status"));
        assert!(line.unwrap().contains(command), "{target}: {line:?}");
    }
}

/// Pi has two providers for OpenAI's models. Its settings tell which one the
/// user has.
#[test]
fn cli_resume_codex_to_piagent_names_the_users_openai_provider() {
    const ID: &str = "019b0c4e-0000-7000-8000-00000000000c";
    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("codex/sessions/2026/12/01");
    fs::create_dir_all(&folder).unwrap();
    let entry = |kind: &str, payload: serde_json::Value| {
        json!({"type": kind, "timestamp": "2026-12-01T10:00:00Z", "payload": payload}).to_string()
    };
    let message = |role: &str, kind: &str, text: &str| {
        entry(
            "response_item",
            json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]}),
        )
    };
    let rollout = [
        entry("session_meta", json!({"id": ID, "cwd": "/data/app"})),
        entry("turn_context", json!({"model": "gpt-6.2-sol"})),
        message("user", "input_text", "Hi"),
        message("assistant", "output_text", "Hello"),
    ];
    let name = format!("rollout-2026-12-01T10-00-00-{ID}.jsonl");
    fs::write(folder.join(name), rollout.join("\n")).unwrap();

    let agent_dir = tmp.path().join("pi-agent");
    fs::create_dir_all(&agent_dir).unwrap();
    for (settings, provider, api) in [
        ("{}", "openai-codex", "openai-codex-responses"),
        (
            r#"{"defaultProvider": "openai"}"#,
            "openai",
            "openai-responses",
        ),
    ] {
        fs::write(agent_dir.join("settings.json"), settings).unwrap();
        let written = casr_json(&tmp, &["resume", "pi", ID, "--source", "cod"]);
        let file = fs::read_to_string(written["written_paths"][0].as_str().unwrap()).unwrap();
        let answer: serde_json::Value = serde_json::from_str(file.lines().last().unwrap()).unwrap();
        assert_eq!(answer["message"]["model"], "gpt-6.2-sol", "{settings}");
        assert_eq!(answer["message"]["provider"], provider, "{settings}");
        assert_eq!(answer["message"]["api"], api, "{settings}");
    }
}

#[test]
fn cli_resume_piagent_to_cc_works_with_source_hint() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");

    let piagent_result = casr_cmd(&tmp)
        .args(["--json", "resume", "pi", &source_id])
        .output()
        .expect("CC→PiAgent seed conversion should run");
    assert!(piagent_result.status.success());
    let piagent_json: serde_json::Value =
        serde_json::from_slice(&piagent_result.stdout).expect("seed conversion JSON should parse");
    let piagent_session_id = piagent_json["target_session_id"]
        .as_str()
        .expect("piagent target_session_id should be present");

    casr_cmd(&tmp)
        .args(["resume", "cc", piagent_session_id, "--source", "pi"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Converted"))
        .stdout(predicate::str::contains("pi-agent"))
        .stdout(predicate::str::contains("claude-code"));
}

/// Pi names a file after the time and the id, and keeps an index next to them.
#[test]
fn cli_listed_piagent_ids_open_their_sessions() {
    const ID: &str = "019b0c4e-0000-7000-8000-00000000000a";
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("pi-agent/sessions/--data-project--");
    fs::create_dir_all(&project).unwrap();
    let file = project.join(format!("2026-12-01T10-00-00-000Z_{ID}.jsonl"));
    let entries = [
        json!({"type": "session", "version": 3, "id": ID, "cwd": "/data/project"}),
        json!({"type": "message", "message": {"role": "user", "content": "Hi"}}),
        json!({"type": "message", "message": {"role": "assistant", "content": "Hello"}}),
    ];
    fs::write(&file, entries.map(|entry| entry.to_string()).join("\n")).unwrap();
    fs::write(
        tmp.path().join("pi-agent/sessions/session-index.sqlite"),
        "",
    )
    .unwrap();

    let list = casr_json(&tmp, &["list", "--all", "--provider", "pi"]);
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{list:#}");
    assert_eq!(items[0]["session_id"], ID);

    let info = casr_json(&tmp, &["info", ID]);
    assert_eq!(info["source_path"], file.to_str().unwrap());
    casr_json(&tmp, &["resume", "cc", ID]);
    let same = casr_json(&tmp, &["resume", "pi", ID]);
    assert_eq!(
        same["resume_command"],
        format!("pi --session {}", file.display())
    );
}

/// `/proc/self/mem` opens, but every attempt to read it fails.
#[cfg(target_os = "linux")]
#[test]
fn cli_ends_if_a_session_file_can_not_be_read() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .args(["resume", "cc", "x", "--source", "/proc/self/mem"])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .code(1);

    // The same for each reader, with a file where its sessions are.
    for file in [
        "claude/projects/-work/broken.jsonl",
        "clawdbot/broken.jsonl",
        "vibe/broken/messages.jsonl",
        "factory/-work/broken.jsonl",
        "openclaw/broken.jsonl",
        "pi-agent/sessions/--work--/broken.jsonl",
    ] {
        let path = tmp.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/proc/self/mem", &path).unwrap();
        let output = casr_cmd(&tmp)
            .args(["info", "x", "--source"])
            .arg(&path)
            .timeout(std::time::Duration::from_secs(20))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{file}: {output:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("failed to read"), "{file}: {error}");
        assert!(error.contains("os error"), "no reason: {error}");
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn cli_resume_reports_lines_that_are_no_json() {
    let tmp = TempDir::new().unwrap();
    for (alias, file) in [
        ("cwb", "clawdbot/cut.jsonl"),
        ("vib", "vibe/cut/messages.jsonl"),
        ("fac", "factory/-work/cut.jsonl"),
    ] {
        let path = tmp.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let turn = |role: &str, text: &str| {
            let message = json!({"role": role, "content": text});
            json!({"type": "message", "message": message, "role": role, "content": text})
        };
        let (asked, answered) = (turn("user", "Hi"), turn("assistant", "Hello."));
        fs::write(&path, format!("{asked}\n{answered}\n{{\"cut\": ")).unwrap();
        let output = casr_cmd(&tmp)
            .args(["--json", "resume", "cc", "x", "--dry-run", "--source"])
            .arg(&path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{alias}: {output:?}");
        assert!(text.contains("Skipped 1 line(s)"), "{alias}: {text}");
    }
}

#[test]
fn cli_resume_piagent_leaves_out_reasoning_unless_asked() {
    const ID: &str = "019b0c4e-0000-7000-8000-00000000000e";
    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("pi-agent/sessions/--data-project--");
    fs::create_dir_all(&folder).unwrap();
    let answer = json!([
        {"type": "thinking", "thinking": "PRIVATE THOUGHT"},
        {"type": "text", "text": "The answer"},
    ]);
    let entries = [
        json!({"type": "session", "version": 3, "id": ID, "cwd": "/data/project"}),
        json!({"type": "message", "message": {"role": "user", "content": "Hi"}}),
        json!({"type": "message", "message": {"role": "assistant", "content": answer}}),
    ];
    fs::write(
        folder.join(format!("2026-12-01T10-00-00-000Z_{ID}.jsonl")),
        entries.map(|entry| entry.to_string()).join("\n"),
    )
    .unwrap();

    for (flags, kept) in [(&[][..], false), (&["--keep-reasoning"], true)] {
        let args = [&["resume", "cc", ID, "--source", "pi"], flags].concat();
        let written = casr_json(&tmp, &args);
        let file = fs::read_to_string(written["written_paths"][0].as_str().unwrap()).unwrap();
        assert!(file.contains("The answer"));
        assert_eq!(file.contains("PRIVATE THOUGHT"), kept, "{flags:?}");
        let warnings = written["warnings"].to_string();
        assert_eq!(
            warnings.contains("Dropped 1 source reasoning"),
            !kept,
            "{warnings}"
        );
    }
}

// ---------------------------------------------------------------------------
// Fresh target ids: a conversion never lands on an existing session
// ---------------------------------------------------------------------------

/// Every provider casr can write to, by alias. Antigravity is read only.
const WRITABLE_TARGETS: &[&str] = &[
    "cc", "cod", "gmi", "cur", "cln", "aid", "amp", "opc", "gpt", "cwb", "vib", "fac", "ocl", "pi",
    "kr", "grk",
];

/// Run `casr --json <args>`, require success, and return the parsed output.
fn casr_json(tmp: &TempDir, args: &[&str]) -> serde_json::Value {
    let output = casr_cmd(tmp)
        .arg("--json")
        .args(args)
        .output()
        .expect("casr should run");
    assert!(
        output.status.success(),
        "casr {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("--json output should parse")
}

#[test]
fn cli_converting_twice_mints_two_ids_and_keeps_the_source_id_unique() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");

    for target in WRITABLE_TARGETS.iter().filter(|t| **t != "cc") {
        // No --source: earlier conversions must not have made the id ambiguous.
        let first = casr_json(&tmp, &["resume", target, &source_id]);
        let second = casr_json(&tmp, &["resume", target, &source_id]);

        let first_id = first["target_session_id"].as_str().expect("first id");
        let second_id = second["target_session_id"].as_str().expect("second id");
        assert_ne!(first_id, second_id, "{target}: ids must be fresh");
        for id in [first_id, second_id] {
            assert!(
                !id.contains(&source_id),
                "{target}: target id '{id}' reuses the source id '{source_id}'"
            );
            let info = casr_json(&tmp, &["info", id, "--source", target]);
            assert_eq!(
                info["session_id"].as_str(),
                Some(id),
                "{target}: the printed id must resolve to the written session"
            );
        }
    }

    let info = casr_json(&tmp, &["info", &source_id]);
    assert_eq!(info["provider"], "claude-code");
}

#[test]
fn cli_help_lists_the_targets_casr_can_write_to() {
    let tmp = TempDir::new().unwrap();
    let output = casr_cmd(&tmp)
        .args(["resume", "--help"])
        .output()
        .expect("help should run");
    let context = format!("casr resume --help: {output:#?}");
    let help = String::from_utf8_lossy(&output.stdout);
    let (_, list) = help.split_once("Target provider alias (").expect(&context);
    let (list, _) = list.split_once(')').expect(&context);
    // The list can go over several lines.
    let mut listed: Vec<&str> = list.split(',').map(str::trim).collect();
    let mut expected = WRITABLE_TARGETS.to_vec();
    listed.sort_unstable();
    expected.sort_unstable();
    assert_eq!(listed, expected, "{context}");
}

/// A dry run has to say what the real run would.
#[test]
fn cli_antigravity_is_refused_as_a_target_before_the_source_is_read() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("claude/projects/-work");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("broken-session.jsonl"), "not a session\n").unwrap();
    // It can't be converted for anyone.
    casr_cmd(&tmp)
        .args(["resume", "cod", "broken-session", "--dry-run"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be a target").not());

    let refused = [
        &["resume", "agy", "broken-session", "--dry-run"][..],
        &["resume", "agy", "broken-session"],
        &["-agy", "broken-session", "--source", "cc"],
    ]
    .map(|args| casr_json_error(&tmp, args));
    for error in &refused {
        assert_eq!(error["error_type"], "TargetNotWritable", "{error:#}");
        let message = error["message"].as_str().unwrap();
        assert!(message.starts_with("Antigravity CLI cannot be a target: "));
        assert_eq!(error, &refused[0]);
    }

    // Resuming one of its own sessions takes no writing.
    const ID: &str = "7a910000-0000-4000-8000-000000000001";
    setup_agy_fixtures(&tmp);
    let own = casr_json(&tmp, &["resume", "agy", ID]);
    assert_eq!(own["written_paths"], json!([]));
    let command = own["resume_command"].as_str().unwrap();
    assert!(command.starts_with(&format!("agy --conversation {ID}")));
}

/// Copy the Antigravity fixtures into the sandbox. Returns the folder with the
/// conversation databases.
fn setup_agy_fixtures(tmp: &TempDir) -> PathBuf {
    let from = fixtures_dir().join("antigravity/antigravity-cli");
    let to = tmp.path().join("gemini/antigravity-cli");
    for entry in walkdir::WalkDir::new(&from) {
        let entry = entry.expect("walk the fixtures");
        let target = to.join(entry.path().strip_prefix(&from).unwrap());
        if entry.file_type().is_dir() {
            fs::create_dir_all(target).expect("create a folder");
        } else {
            fs::copy(entry.path(), target).expect("copy a file");
        }
    }
    to.join("conversations")
}

#[test]
fn cli_antigravity_sessions_belong_to_their_project() {
    const ID: &str = "7a910000-0000-4000-8000-000000000001";
    const WORKSPACE: &str = "/tmp/casr-fixture/agy project";
    let tmp = TempDir::new().unwrap();
    let databases = setup_agy_fixtures(&tmp);
    let count_files = || fs::read_dir(&databases).unwrap().count();
    let files_before = count_files();

    let info = casr_json(&tmp, &["info", ID, "--source", "agy"]);
    assert_eq!(info["workspace"], WORKSPACE);
    assert_eq!(info["metadata"]["git_root"], WORKSPACE);
    assert_eq!(info["metadata"]["repository"], "example/agy-project");
    assert!(
        !info.to_string().contains("example.invalid"),
        "a remote URL can hold a token and must not be shown"
    );

    let listed = |workspace: &str| -> Vec<String> {
        let list = casr_json(
            &tmp,
            &["list", "--workspace", workspace, "--provider", "agy"],
        );
        let items = list["items"].as_array().unwrap();
        items
            .iter()
            .map(|item| item["session_id"].as_str().unwrap().to_string())
            .collect()
    };
    // Without its subagent and the conversation nobody typed into.
    assert_eq!(listed(WORKSPACE), [ID]);
    assert!(listed("/tmp/casr-fixture/another project").is_empty());

    // Run from an unrelated folder, without --workspace.
    let resumed = casr_json(&tmp, &["resume", "cc", ID, "--source", "agy"]);
    let written = Path::new(resumed["written_paths"][0].as_str().unwrap());
    assert_eq!(
        written.parent().unwrap().file_name().unwrap(),
        casr::providers::claude_code::project_dir_key(Path::new(WORKSPACE)).as_str()
    );
    let warnings = resumed["warnings"].to_string();
    assert!(!warnings.contains("no recorded workspace"), "{warnings}");

    assert_eq!(count_files(), files_before, "casr left files behind");
}

#[test]
fn cli_antigravity_conversations_missing_from_list_are_still_reachable() {
    const PARENT: &str = "7a910000-0000-4000-8000-000000000001";
    const SUBAGENT: &str = "7a910000-0000-4000-8000-000000000002";
    const EMPTY: &str = "7a910000-0000-4000-8000-000000000003";
    let tmp = TempDir::new().unwrap();
    setup_agy_fixtures(&tmp);

    let list = casr_json(&tmp, &["list", "--all", "--provider", "agy"]);
    let listed = list["items"].to_string();
    assert!(listed.contains(PARENT));
    assert!(!listed.contains(SUBAGENT) && !listed.contains(EMPTY));

    let info = casr_json(&tmp, &["info", SUBAGENT, "--source", "agy"]);
    assert_eq!(info["metadata"]["parent_conversation_id"], PARENT);
    assert_eq!(info["title"], "Find every place that reads a.toml.");
    let info = casr_json(&tmp, &["info", EMPTY, "--source", "agy"]);
    assert_eq!(info["messages"], 0);
    // Without a user message there is nothing to convert. The session is
    // found, though, and the error says what is wrong with it.
    casr_cmd(&tmp)
        .args(["--json", "resume", "cc", EMPTY, "--source", "agy"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("ValidationError"));

    // A subagent's prompt is its task, without Antigravity's wrapper.
    let records = converted_agy_records(&tmp, "cc", SUBAGENT);
    assert_eq!(records[0]["type"], "user");
    assert_eq!(records[0].get("isMeta"), None);
    assert_eq!(
        records[0]["message"]["content"],
        "Find every place that reads a.toml.\nReport file and line."
    );

    let info = casr_json(&tmp, &["info", PARENT, "--source", "agy"]);
    assert_eq!(info["metadata"].get("parent_conversation_id"), None);
}

/// Convert an Antigravity fixture and return the lines of the written file.
fn converted_agy_records(tmp: &TempDir, target: &str, id: &str) -> Vec<serde_json::Value> {
    let resumed = casr_json(tmp, &["resume", target, id, "--source", "agy"]);
    fs::read_to_string(resumed["written_paths"][0].as_str().unwrap())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn cli_antigravity_tool_rounds_are_native_in_claude_code() {
    let tmp = TempDir::new().unwrap();
    setup_agy_fixtures(&tmp);
    let records = converted_agy_records(&tmp, "cc", "7a910000-0000-4000-8000-000000000001");
    let (calls, errors) = check_claude_tool_rounds(&records);
    assert_eq!((calls.len(), errors), (7, 2));

    let text = serde_json::to_string(&records).unwrap();
    assert!(!text.contains("Created At: "), "the times are not output");
    assert!(
        !text.contains("Maybe I should also look at"),
        "the user canceled this step before there was an answer"
    );

    // Notes of the harness are context, not something the user typed.
    let notes: Vec<_> = records.iter().filter(|r| r["isMeta"] == true).collect();
    assert_eq!(notes.len(), 3);
    for note in notes {
        let text = note["message"]["content"].as_str().unwrap();
        assert!(text.starts_with("<system-reminder>\n"), "{text}");
        assert!(!text.contains("[Message] timestamp="), "{text}");
    }
}

/// Antigravity's transcript cuts long texts. The database has most of them
/// whole, and a warning counts the others.
#[test]
fn cli_antigravity_long_texts_are_whole_or_reported() {
    const ID: &str = "7a910000-0000-4000-8000-000000000001";
    const MARKER: &str = "\\n<truncated ";
    // Without casr's own limits.
    let resume = |tmp: &TempDir| {
        let resumed = casr_json(
            tmp,
            &[
                "resume",
                "cc",
                ID,
                "--source",
                "agy",
                "--max-context-tokens",
                "0",
                "--max-tool-output",
                "0",
            ],
        );
        let warnings: Vec<String> = resumed["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|warning| warning.as_str().unwrap().to_string())
            .filter(|warning| warning.contains("incomplete"))
            .collect();
        let written = fs::read_to_string(resumed["written_paths"][0].as_str().unwrap()).unwrap();
        (warnings, written)
    };
    let last_reply = |written: &str| -> String {
        let record: serde_json::Value =
            serde_json::from_str(written.lines().last().unwrap()).unwrap();
        assert_eq!(record["type"], "assistant");
        record["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let tmp = TempDir::new().unwrap();
    setup_agy_fixtures(&tmp);
    let (warnings, written) = resume(&tmp);
    let [warning] = warnings.as_slice() else {
        panic!("{warnings:?}");
    };
    // agy cleared these from its database.
    assert!(
        warning.contains(": 1 tool result(s), 1 step(s) with tool calls."),
        "{warning}"
    );
    assert_eq!(written.matches(MARKER).count(), 2);
    assert!(last_reply(&written).len() > 8192);
    // Arguments are values, not JSON in a string.
    let inputs: Vec<serde_json::Value> = written
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .flat_map(|record| record["message"]["content"].as_array().cloned())
        .flatten()
        .filter(|block| block["type"] == "tool_use")
        .map(|block| block["input"].clone())
        .collect();
    let deploy = inputs
        .iter()
        .find(|input| input["Path"] == "deploy.sh")
        .expect("the write_file call");
    assert_eq!(deploy["Overwrite"], true);
    assert!(deploy["Content"].as_str().unwrap().len() > 8192);

    // Without the database, everything stays as it is in the transcript.
    let tmp = TempDir::new().unwrap();
    let databases = setup_agy_fixtures(&tmp);
    fs::write(databases.join(format!("{ID}.db")), "not a database").unwrap();
    let (warnings, written) = resume(&tmp);
    let [warning] = warnings.as_slice() else {
        panic!("{warnings:?}");
    };
    assert!(
        warning.contains(
            ": 1 of the assistant's replies, 3 tool result(s), 2 step(s) with tool calls."
        ),
        "{warning}"
    );
    assert_eq!(written.matches(MARKER).count(), 6);
    assert!(last_reply(&written).contains("\n<truncated "));
}

/// Check that Claude Code records have valid tool rounds: the API rejects a
/// call that is not answered right after its turn, and a result that answers no
/// call. Returns the ids of the calls and the number of errors.
fn check_claude_tool_rounds(records: &[serde_json::Value]) -> (Vec<String>, usize) {
    let mut open: Vec<String> = Vec::new();
    let mut calls = Vec::new();
    let mut errors = 0;
    for record in records {
        let blocks = record["message"]["content"].as_array();
        let ids = |kind: &str, key: &str| -> Vec<String> {
            blocks
                .into_iter()
                .flatten()
                .filter(|block| block["type"] == kind)
                .map(|block| block[key].as_str().unwrap().to_string())
                .collect()
        };
        let results = ids("tool_result", "tool_use_id");
        if results.is_empty() {
            assert!(open.is_empty(), "{open:?} unanswered before {record}");
        }
        for id in results {
            assert_eq!(record["type"], "user");
            assert_eq!(open.remove(0), id);
        }
        errors += blocks
            .into_iter()
            .flatten()
            .filter(|block| block["is_error"] == true)
            .count();
        let started = ids("tool_use", "id");
        calls.extend(started.clone());
        open.extend(started);
    }
    assert!(open.is_empty(), "{open:?}");
    (calls, errors)
}

/// A Claude Code session with parallel calls without a text, an error, a call
/// with a text, and a result the user added a text to. Returns its id.
fn setup_cc_tool_session(tmp: &TempDir, workspace: &Path) -> String {
    const ID: &str = "11111111-2222-4333-8444-555555555555";
    let call = |id: &str| json!({"type": "tool_use", "id": id, "name": "Read", "input": {"file_path": id}});
    let result = |id: &str, text: &str, is_error: bool| json!({"type": "tool_result", "tool_use_id": id, "content": text, "is_error": is_error});
    let text = |text: &str| json!({"type": "text", "text": text});
    let messages = [
        ("user", json!("Compare the files.")),
        ("assistant", json!([call("t1"), call("t2")])),
        ("user", json!([result("t1", "one", false)])),
        ("user", json!([result("t2", "no such file", true)])),
        ("assistant", json!([text("One more."), call("t3")])),
        (
            "user",
            json!([result("t3", "three", false), text("Stop after this.")]),
        ),
        ("assistant", json!([text("Done.")])),
    ];
    let mut lines = String::new();
    for (n, (role, content)) in messages.into_iter().enumerate() {
        let record = json!({
            "type": role,
            "sessionId": ID,
            "cwd": workspace,
            "message": {"role": role, "content": content},
            "uuid": format!("u{n}"),
            "parentUuid": n.checked_sub(1).map(|n| format!("u{n}")),
            "timestamp": format!("2026-01-01T00:00:0{n}Z"),
        });
        lines.push_str(&format!("{record}\n"));
    }
    let project = tmp.path().join("claude/projects/-work");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join(format!("{ID}.jsonl")), lines).unwrap();
    ID.to_string()
}

#[test]
fn cli_sessions_with_tool_calls_convert_to_every_target() {
    let mut failed = Vec::new();
    for target in WRITABLE_TARGETS.iter().filter(|t| **t != "cc") {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("work");
        fs::create_dir(&workspace).unwrap();
        let id = setup_cc_tool_session(&tmp, &workspace);
        let output = casr_cmd(&tmp)
            .args(["--json", "resume", target, &id])
            .output()
            .unwrap();
        if !output.status.success() {
            eprintln!("{target}: {}", String::from_utf8_lossy(&output.stderr));
            failed.push(*target);
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

#[test]
fn cli_text_only_targets_name_every_call_and_result_once() {
    for target in ["cwb", "fac", "cur", "gpt", "aid"] {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("work");
        fs::create_dir(&workspace).unwrap();
        let id = setup_cc_tool_session(&tmp, &workspace);
        let there = casr_json(&tmp, &["resume", target, &id]);
        let path = PathBuf::from(there["written_paths"][0].as_str().unwrap());
        // Cursor and Aider report a session inside a file.
        let file = if path.is_file() {
            path.as_path()
        } else {
            path.parent().unwrap()
        };
        let written = String::from_utf8_lossy(&fs::read(file).unwrap()).into_owned();
        for expected in [
            "[Tool: Read - t1]",
            "[Tool: Read - t2]",
            "One more.",
            "[Tool: Read - t3]",
            "[Tool Output] one",
            "[Tool Error] no such file",
            "[Tool Output] three",
            "Stop after this.",
        ] {
            assert_eq!(written.matches(expected).count(), 1, "{target}: {expected}");
        }
    }
}

#[test]
fn cli_native_tool_blocks_survive_a_round_trip() {
    for target in [
        "cod", "cln", "amp", "ocl", "gmi", "opc", "kr", "grk", "pi", "vib",
    ] {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("work");
        fs::create_dir(&workspace).unwrap();
        let id = setup_cc_tool_session(&tmp, &workspace);

        let there = casr_json(&tmp, &["resume", target, &id]);
        let path = PathBuf::from(there["written_paths"][0].as_str().unwrap());
        // OpenCode reports a session inside its database.
        let file = if path.is_file() {
            path.as_path()
        } else {
            path.parent().unwrap()
        };
        let written = String::from_utf8_lossy(&fs::read(file).unwrap()).into_owned();
        assert!(!written.contains("[Tool: Read"), "{target}: {written}");

        let id = there["target_session_id"].as_str().unwrap();
        let back = casr_json(&tmp, &["resume", "cc", id, "--source", target]);
        let records: Vec<serde_json::Value> =
            fs::read_to_string(back["written_paths"][0].as_str().unwrap())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        let (calls, errors) = check_claude_tool_rounds(&records);
        assert_eq!(calls, ["t1", "t2", "t3"], "{target}");
        assert_eq!(errors, 1, "{target}");

        let texts: Vec<_> = records
            .iter()
            .flat_map(|record| match &record["message"]["content"] {
                serde_json::Value::Array(blocks) => blocks.clone(),
                text => vec![json!({"text": text})],
            })
            .filter_map(|block| block["text"].as_str().map(String::from))
            .collect();
        assert_eq!(
            texts,
            [
                "Compare the files.",
                "One more.",
                "Stop after this.",
                "Done."
            ],
            "{target}"
        );
    }
}

/// A Gemini and a Grok session with the same conversation: two calls at once,
/// the second of which fails and is answered first, and an answer after them.
/// Returns their provider aliases and ids.
fn setup_attached_result_sessions(tmp: &TempDir) -> [(&'static str, &'static str); 2] {
    const GEMINI_ID: &str = "22222222-2222-4333-8444-555555555555";
    const GROK_ID: &str = "33333333-2222-4333-8444-555555555555";

    let call = |id: &str, status: &str, output: &str| json!({"id": id, "name": "read", "args": {"path": id}, "status": status, "resultDisplay": output});
    let chats = tmp.path().join("gemini/tmp/hash/chats");
    fs::create_dir_all(&chats).unwrap();
    let session = json!({
        "sessionId": GEMINI_ID,
        "startTime": "2026-01-01T00:00:00Z",
        "lastUpdated": "2026-01-01T00:00:03Z",
        "messages": [
            {"type": "user", "timestamp": "2026-01-01T00:00:00Z", "content": "Compare the files."},
            {"type": "gemini", "timestamp": "2026-01-01T00:00:01Z", "content": "Looking.", "toolCalls": [
                call("t1", "success", "one"), call("t2", "error", "no such file"),
            ]},
            {"type": "gemini", "timestamp": "2026-01-01T00:00:03Z", "content": "Done."},
        ],
    });
    fs::write(
        chats.join(format!("session-{GEMINI_ID}.json")),
        session.to_string(),
    )
    .unwrap();

    let text = |kind: &str, text: &str| json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
    let start = |id: &str| json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": "read", "rawInput": {"path": id}});
    let end = |id: &str, status: &str, output: &str| json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status, "rawOutput": output});
    let updates = [
        text("user_message_chunk", "Compare the files."),
        text("agent_message_chunk", "Looking."),
        start("t1"),
        start("t2"),
        end("t2", "failed", "no such file"),
        end("t1", "completed", "one"),
        text("agent_message_chunk", "Done."),
    ];
    let folder = tmp.path().join("grok/sessions/%2Fwork").join(GROK_ID);
    fs::create_dir_all(&folder).unwrap();
    let mut lines = String::new();
    for (n, update) in updates.iter().enumerate() {
        let line = json!({"timestamp": 1_767_225_600 + n, "method": "session/update", "params": {"sessionId": GROK_ID, "update": update}});
        lines.push_str(&format!("{line}\n"));
    }
    fs::write(folder.join("updates.jsonl"), lines).unwrap();

    [("gmi", GEMINI_ID), ("grk", GROK_ID)]
}

#[test]
fn cli_results_kept_with_their_calls_reach_the_anthropic_formats() {
    for target in ["cc", "cln"] {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("work");
        fs::create_dir(&workspace).unwrap();
        for (source, id) in setup_attached_result_sessions(&tmp) {
            let there = casr_json(
                &tmp,
                &[
                    "resume",
                    target,
                    id,
                    "--source",
                    source,
                    "--workspace",
                    workspace.to_str().unwrap(),
                ],
            );
            let written = fs::read_to_string(there["written_paths"][0].as_str().unwrap()).unwrap();
            let records: Vec<serde_json::Value> = if target == "cc" {
                written
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect()
            } else {
                let history: Vec<serde_json::Value> = serde_json::from_str(&written).unwrap();
                history
                    .into_iter()
                    .map(|message| json!({"type": message["role"], "message": message}))
                    .collect()
            };
            let roles: Vec<_> = records
                .iter()
                .map(|record| record["type"].as_str().unwrap())
                .collect();
            assert_eq!(
                roles,
                ["user", "assistant", "user", "assistant"],
                "{source} to {target}"
            );
            let (calls, errors) = check_claude_tool_rounds(&records);
            assert_eq!(calls, ["t1", "t2"], "{source} to {target}");
            assert_eq!(errors, 1, "{source} to {target}");
            assert!(written.contains("no such file"), "{source} to {target}");
        }
    }
}

#[test]
fn cli_results_stay_with_their_calls_between_gemini_and_grok() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("work");
    fs::create_dir(&workspace).unwrap();
    let [(gemini, gemini_id), (grok, grok_id)] = setup_attached_result_sessions(&tmp);
    for (source, id, target) in [(gemini, gemini_id, grok), (grok, grok_id, gemini)] {
        let there = casr_json(
            &tmp,
            &[
                "resume",
                target,
                id,
                "--source",
                source,
                "--workspace",
                workspace.to_str().unwrap(),
            ],
        );
        let id = there["target_session_id"].as_str().unwrap();
        let copy = casr_json(&tmp, &["info", id, "--source", target]);
        assert_eq!(copy["messages"], 3, "{source} to {target}");
    }
}

#[test]
fn cli_antigravity_converts_to_every_target() {
    const ID: &str = "7a910000-0000-4000-8000-000000000001";
    let mut failed = Vec::new();
    for target in WRITABLE_TARGETS {
        let tmp = TempDir::new().unwrap();
        setup_agy_fixtures(&tmp);
        // Aider writes into the workspace, and OpenCode needs one that exists.
        let workspace = tmp.path().join("work");
        fs::create_dir(&workspace).unwrap();
        let output = casr_cmd(&tmp)
            .args(["--json", "resume", target, ID, "--source", "agy"])
            .arg("--workspace")
            .arg(&workspace)
            .output()
            .unwrap();
        if !output.status.success() {
            eprintln!("{target}: {}", String::from_utf8_lossy(&output.stderr));
            failed.push(*target);
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

#[test]
fn cli_antigravity_notes_stay_out_of_the_codex_transcript() {
    let tmp = TempDir::new().unwrap();
    setup_agy_fixtures(&tmp);
    let records = converted_agy_records(&tmp, "cod", "7a910000-0000-4000-8000-000000000001");

    let typed: Vec<_> = records
        .iter()
        .filter(|r| r["payload"]["type"] == "user_message")
        .map(|r| r["payload"]["message"].as_str().unwrap())
        .collect();
    assert_eq!(
        typed,
        [
            "Compare both config files, then run the checks.",
            "Skip the deployment and write the report.",
        ]
    );

    let items: Vec<_> = records
        .iter()
        .filter(|r| r["type"] == "response_item" && r["payload"]["type"] == "message")
        .map(|r| &r["payload"])
        .collect();
    // casr writes calls and results as text and keeps the ids beside it.
    let ids = |role: &str, field: &str, key: &str| -> Vec<&str> {
        items
            .iter()
            .filter(|item| item["role"] == role)
            .flat_map(|item| item["content"].as_array().unwrap())
            .filter_map(|block| block[field][key].as_str())
            .collect()
    };
    let calls = ids("assistant", "casr_tool_call", "id");
    assert_eq!(calls.len(), 7);
    assert_eq!(ids("user", "casr_tool_result", "tool_use_id"), calls);
    // The Responses API rejects a request with any other role.
    for item in items {
        let role = item["role"].as_str().unwrap();
        assert!(["user", "assistant", "developer"].contains(&role), "{role}");
    }
}

#[test]
fn cli_gemini_files_hold_nothing_from_the_sources_raw_records() {
    let tmp = TempDir::new().unwrap();
    let cc_id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");

    for source in WRITABLE_TARGETS.iter().filter(|s| **s != "gmi") {
        let source_id = if *source == "cc" {
            cc_id.clone()
        } else {
            casr_json(&tmp, &["resume", source, &cc_id])["target_session_id"]
                .as_str()
                .expect("source id")
                .to_string()
        };
        let resumed = casr_json(&tmp, &["resume", "gmi", &source_id, "--source", source]);
        let written = resumed["written_paths"][0].as_str().expect("written path");
        let root: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(written).expect("read Gemini file"))
                .expect("Gemini file should be JSON");

        for message in root["messages"].as_array().expect("messages") {
            for key in message.as_object().expect("message object").keys() {
                assert!(
                    ["id", "type", "content", "timestamp", "model"].contains(&key.as_str()),
                    "{source}: '{key}' was copied from the source record: {message}"
                );
            }
            // Gemini CLI loses messages without an id.
            assert!(message["id"].is_string(), "{source}: {message}");
        }
    }
}

/// `casr list | head` closes the pipe before casr has written everything.
#[test]
fn cli_ends_quietly_when_nobody_reads_on() {
    let tmp = TempDir::new().unwrap();
    let id = setup_cc_fixture(&tmp, "cc_simple");
    let closed_pipe = || {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        writer
    };
    let commands: [&[&str]; 9] = [
        &["list", "--all"],
        &["--json", "list", "--all"],
        &["info", &id, "--peek"],
        &["--json", "info", &id],
        &["providers"],
        &["--json", "providers"],
        &["completions", "bash"],
        &["resume", "cod", &id, "--dry-run"],
        &["resume", "cod", &id],
    ];
    for args in commands {
        let run = |stdout: std::process::Stdio| {
            let output = casr_std_cmd(&tmp).args(args).stdout(stdout).output();
            let output = output.unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            (output.status.code(), stderr)
        };
        assert_eq!(
            run(closed_pipe().into()),
            (Some(0), String::new()),
            "{args:?}"
        );
        // Any other problem is reported.
        #[cfg(target_os = "linux")]
        {
            let full = fs::File::options().write(true).open("/dev/full").unwrap();
            let (code, stderr) = run(full.into());
            assert_eq!(code, Some(1), "{args:?}");
            assert!(
                stderr.contains("could not write the output: No space left"),
                "{args:?}: {stderr}"
            );
        }
    }
    // The session was there before casr said so.
    let list = casr_json(&tmp, &["list", "--all", "--provider", "cod"]);
    assert!(!list["items"].as_array().unwrap().is_empty());

    // As with `2>&1 | head`.
    for (args, code) in [
        (&["info", "no-such-session"][..], 1),
        (&["--json", "info", "no-such-session"], 1),
        (&["--trace", "info", &id], 0),
    ] {
        let mut casr = casr_std_cmd(&tmp);
        casr.args(args).stdout(closed_pipe()).stderr(closed_pipe());
        assert_eq!(casr.status().unwrap().code(), Some(code), "{args:?}");
    }
}

/// The tools keep their sessions to themselves, so casr does, too.
#[cfg(unix)]
#[test]
fn cli_nobody_else_can_read_a_converted_session() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");
    let everything = || -> Vec<PathBuf> {
        let entries = walkdir::WalkDir::new(tmp.path()).min_depth(1).into_iter();
        entries.map(|entry| entry.unwrap().into_path()).collect()
    };
    let codex = casr_json(&tmp, &["resume", "cod", &id]);
    let codex_id = codex["target_session_id"].as_str().unwrap();
    // OpenCode, here its stand-in, creates its files itself.
    for target in WRITABLE_TARGETS.iter().filter(|t| **t != "opc") {
        let before = everything();
        // Nothing is written if a session is in the target already.
        let id = if *target == "cc" { codex_id } else { &id };
        casr_json(&tmp, &["resume", target, id]);
        let mut new = everything();
        new.retain(|path| !before.contains(path));
        assert!(!new.is_empty(), "{target}");
        for path in new {
            let mode = path.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{target}: {mode:o} {}", path.display());
        }
    }
}

#[test]
fn cli_same_provider_enrich_force_leaves_the_source_session_alone() {
    let tmp = TempDir::new().unwrap();
    let cc_id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");

    for target in WRITABLE_TARGETS {
        let source_id = if *target == "cc" {
            cc_id.clone()
        } else {
            casr_json(&tmp, &["resume", target, &cc_id])["target_session_id"]
                .as_str()
                .expect("seed id")
                .to_string()
        };
        let source = casr_json(&tmp, &["info", &source_id, "--source", target]);
        // Database and shared-history targets report a virtual path.
        let source_path = PathBuf::from(source["source_path"].as_str().expect("source path"));
        let source_bytes = source_path
            .is_file()
            .then(|| fs::read(&source_path).expect("read source"));

        let enrich = [
            "resume", target, &source_id, "--source", target, "--enrich", "--force",
        ];
        let copy_id = casr_json(&tmp, &enrich)["target_session_id"]
            .as_str()
            .expect("copy id")
            .to_string();
        assert_ne!(
            copy_id, source_id,
            "{target}: the enriched copy must be a new session"
        );
        let copy = casr_json(&tmp, &["info", &copy_id, "--source", target]);
        assert_eq!(
            copy["messages"].as_u64(),
            source["messages"].as_u64().map(|count| count + 2),
            "{target}: the copy must hold the two notices"
        );

        let after = casr_json(&tmp, &["info", &source_id, "--source", target]);
        assert_eq!(
            after["messages"], source["messages"],
            "{target}: the source session's messages changed"
        );
        if let Some(bytes) = source_bytes {
            assert!(
                fs::read(&source_path).expect("source still exists") == bytes,
                "{target}: the source file was rewritten"
            );
            let backup = PathBuf::from(format!("{}.bak", source_path.display()));
            assert!(!backup.exists(), "{target}: the source file was renamed");
        }
    }
}

// ---------------------------------------------------------------------------
// Claude Code's own CLAUDE_CONFIG_DIR
// ---------------------------------------------------------------------------

/// Run `casr --json <args>` the way it runs inside a Claude Code session of a
/// second account: `CLAUDE_CONFIG_DIR` set, `CLAUDE_HOME` not.
fn casr_json_with_config_dir(tmp: &TempDir, args: &[&str]) -> serde_json::Value {
    let output = casr_cmd(tmp)
        .env_remove("CLAUDE_HOME")
        .env("CLAUDE_CONFIG_DIR", tmp.path().join("claude"))
        .arg("--json")
        .args(args)
        .output()
        .expect("casr should run");
    assert!(
        output.status.success(),
        "casr {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("--json output should parse")
}

/// Gemini CLI's and Pi's own variables, without casr's. Each case converts
/// into the tool, finds the session by workspace, and converts it back.
#[test]
fn cli_the_tools_own_variables_are_read_and_written() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");
    let workspace = tmp.path().join("work");
    let workspace = workspace.to_str().unwrap();
    let path = |relative: &str| tmp.path().join(relative).to_str().unwrap().to_string();
    fs::create_dir_all(path("set")).unwrap();
    fs::write(path("set/settings.json"), r#"{"sessionDir": "~/my chats"}"#).unwrap();

    for (target, variables, folder) in [
        ("gmi", vec![("GEMINI_CLI_HOME", path("g"))], "g/.gemini/tmp"),
        ("pi", vec![("PI_CODING_AGENT_DIR", path("a"))], "a/sessions"),
        (
            "pi",
            vec![("PI_CODING_AGENT_DIR", path("set"))],
            "home/my chats",
        ),
        (
            "pi",
            vec![
                ("PI_CODING_AGENT_DIR", path("set")),
                ("PI_CODING_AGENT_SESSION_DIR", path("s")),
            ],
            "s",
        ),
    ] {
        let casr = |args: &[&str]| -> serde_json::Value {
            let output = casr_cmd(&tmp)
                .env_remove("GEMINI_HOME")
                .env_remove("PI_AGENT_HOME")
                .envs(variables.clone())
                .arg("--json")
                .args(args)
                .output()
                .expect("casr should run");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{folder}: {args:?}: {stderr}");
            serde_json::from_slice(&output.stdout).expect("--json output should parse")
        };

        let resumed = casr(&["resume", target, &source_id]);
        let written = resumed["written_paths"][0].as_str().unwrap();
        assert!(
            Path::new(written).starts_with(tmp.path().join(folder)),
            "{folder}: {written}"
        );
        if target == "pi" {
            // Pi has a folder for each working directory only in its own place.
            let in_folder = Path::new(written).parent() == Some(&tmp.path().join(folder));
            assert_eq!(in_folder, folder != "a/sessions", "{written}");
            let word = if written.contains(' ') {
                format!("'{written}'")
            } else {
                written.to_string()
            };
            assert_eq!(resumed["resume_command"], format!("pi --session {word}"));
        }

        let list = casr(&["list", "--workspace", workspace, "--provider", target]);
        let id = resumed["target_session_id"].as_str().unwrap();
        assert_eq!(list["items"].as_array().unwrap().len(), 1, "{folder}");
        assert_eq!(list["items"][0]["session_id"], id, "{folder}");
        casr(&["resume", "cc", id, "--source", target]);
    }
}

/// Current versions of Gemini CLI name a project's folder and say in it whose
/// it is. Older ones use the hash of the path.
#[test]
fn cli_gemini_sessions_are_in_the_folder_gemini_uses() {
    let tmp = TempDir::new().unwrap();
    let cc_id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");
    let workspace = tmp.path().join("work").canonicalize().unwrap();
    let workspace_arg = workspace.to_str().unwrap();
    let folders = tmp.path().join("gemini/tmp");
    let convert = || {
        let resumed = casr_json(&tmp, &["resume", "gmi", &cc_id]);
        let path = PathBuf::from(resumed["written_paths"][0].as_str().unwrap());
        let folder = path.parent().unwrap().parent().unwrap().to_path_buf();
        let id = resumed["target_session_id"].as_str().unwrap().to_string();
        (folder, id)
    };

    // Gemini CLI has not run in the project. It takes this folder over then.
    let (folder, first) = convert();
    let hash = casr::providers::gemini::project_hash(&workspace);
    assert_eq!(folder, folders.join(hash));

    // Now it has. Another project had the name already.
    for (name, root) in [("work", "/other/work"), ("work-1", workspace_arg)] {
        fs::create_dir_all(folders.join(name).join("chats")).unwrap();
        fs::write(folders.join(name).join(".project_root"), root).unwrap();
    }
    let (folder, second) = convert();
    assert_eq!(folder, folders.join("work-1"));

    // A session that Gemini CLI recorded itself, in each of the two.
    let log = fs::read_to_string(fixtures_dir().join("gemini/gmi_log.jsonl")).unwrap();
    let (id, other) = (
        "5b9bdc33-f0f1-4605-aa84-5748ea474267",
        "00000000-f0f1-4605-aa84-5748ea474267",
    );
    for (name, id, log) in [
        ("work-1", id, log.clone()),
        ("work", other, log.replace(id, other)),
    ] {
        let file = format!("session-2026-12-20T10-00-{}.jsonl", &id[..8]);
        fs::write(folders.join(name).join("chats").join(file), log).unwrap();
    }
    let listed = |args: &[&str]| {
        let list = casr_json(&tmp, &[&["list", "--provider", "gmi"], args].concat());
        let items = list["items"].as_array().unwrap().iter();
        let mut ids: Vec<_> = items
            .map(|item| item["session_id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };
    let mut expected = vec![first, second, id.to_string()];
    expected.sort();
    assert_eq!(listed(&["--workspace", workspace_arg]), expected);
    assert_eq!(listed(&["--workspace", "/other/work"]), [other]);
    assert_eq!(listed(&["--workspace", "/elsewhere"]), [""; 0]);
    assert_eq!(listed(&["--all"]).len(), 4);

    let info = casr_json(&tmp, &["info", &id[..8]]);
    assert_eq!(info["session_id"], id);
    assert_eq!(info["workspace"], workspace_arg);
}

/// A native session of Gemini CLI, as Claude Code gets it: without what was
/// rewound, notices, Gemini's own context, and anything twice.
#[test]
fn cli_a_gemini_log_becomes_a_clean_conversation() {
    let tmp = TempDir::new().unwrap();
    let source = fixtures_dir().join("gemini/gmi_log.jsonl");
    let id = "5b9bdc33-f0f1-4605-aa84-5748ea474267";
    let resumed = casr_json(
        &tmp,
        &["resume", "cc", id, "--source", source.to_str().unwrap()],
    );
    let written = fs::read_to_string(resumed["written_paths"][0].as_str().unwrap()).unwrap();
    let blocks: Vec<(String, String)> = written
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|entry| entry["message"].is_object())
        .flat_map(|entry| {
            let kind = entry["type"].as_str().unwrap().to_string();
            match &entry["message"]["content"] {
                serde_json::Value::Array(blocks) => blocks.clone(),
                text => vec![json!({"type": "text", "text": text})],
            }
            .into_iter()
            .map(move |block| {
                let text = ["text", "name", "content"].map(|key| block[key].as_str());
                let text = text.into_iter().flatten().next().unwrap_or_default();
                (kind.clone(), text.to_string())
            })
            .collect::<Vec<_>>()
        })
        .collect();
    let blocks: Vec<_> = blocks
        .iter()
        .map(|(kind, text)| (kind.as_str(), text.as_str()))
        .collect();
    assert_eq!(
        blocks,
        [
            ("user", "Read the note"),
            ("assistant", "I will read it."),
            ("assistant", "read_file"),
            ("user", "a note\n"),
            ("assistant", "It says: a note."),
        ]
    );
}

/// Antigravity CLI keeps its data beside Gemini CLI's.
#[test]
fn cli_antigravitys_folder_is_not_taken_for_gemini_cli() {
    let tmp = TempDir::new().unwrap();
    let evidence = || {
        let providers = casr_json(&tmp, &["providers"]);
        let mut providers = providers.as_array().unwrap().iter();
        let gemini = providers.find(|provider| provider["slug"] == "gemini");
        gemini.unwrap()["evidence"].to_string()
    };
    fs::create_dir_all(tmp.path().join("gemini/antigravity-cli")).unwrap();
    assert!(!evidence().contains("exists"), "{}", evidence());
    fs::create_dir_all(tmp.path().join("gemini/tmp")).unwrap();
    assert!(evidence().contains("exists"), "{}", evidence());
}

/// Gemini CLI's variable moves its own sessions, not Antigravity's beside them.
#[test]
fn cli_gemini_cli_home_leaves_antigravity_where_it_is() {
    const ID: &str = "7a910000-0000-4000-8000-000000000001";
    let tmp = TempDir::new().unwrap();
    setup_agy_fixtures(&tmp);
    fs::create_dir_all(tmp.path().join("home")).unwrap();
    fs::rename(tmp.path().join("gemini"), tmp.path().join("home/.gemini")).unwrap();

    casr_cmd(&tmp)
        .env_remove("GEMINI_HOME")
        .env("GEMINI_CLI_HOME", tmp.path().join("elsewhere"))
        .args(["info", ID, "--source", "agy"])
        .assert()
        .success();
}

#[test]
fn cli_claude_config_dir_is_read_and_written() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");
    let projects = tmp.path().join("claude/projects");

    let info = casr_json_with_config_dir(&tmp, &["info", &source_id]);
    let source_path = PathBuf::from(info["source_path"].as_str().expect("source path"));
    assert!(source_path.starts_with(&projects), "{source_path:?}");
    let workspace = info["workspace"].as_str().expect("workspace");

    // With a workspace, `list` looks the project folder up directly.
    for scope in [vec!["--all"], vec!["--workspace", workspace]] {
        let args = [vec!["list", "--provider", "cc"], scope].concat();
        let list = casr_json_with_config_dir(&tmp, &args);
        assert_eq!(
            list["items"][0]["session_id"].as_str(),
            Some(source_id.as_str()),
            "{args:?}"
        );
    }

    let codex = casr_json_with_config_dir(&tmp, &["resume", "cod", &source_id]);
    let codex_id = codex["target_session_id"].as_str().expect("codex id");
    let back = casr_json_with_config_dir(&tmp, &["resume", "cc", codex_id]);
    let written = PathBuf::from(back["written_paths"][0].as_str().expect("written path"));
    assert!(written.starts_with(&projects), "{written:?}");
    assert!(!tmp.path().join("home/.claude").exists());

    let providers = casr_json_with_config_dir(&tmp, &["providers"]).to_string();
    let evidence = format!(
        "{} exists (CLAUDE_CONFIG_DIR)",
        tmp.path().join("claude").display()
    );
    assert!(providers.contains(&evidence), "{providers}");
}

#[test]
fn cli_claude_home_wins_over_claude_config_dir() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture(&tmp, "cc_simple");
    let filled = tmp.path().join("claude");
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).expect("create empty dir");

    let info = |claude_home: &PathBuf, config_dir: &PathBuf| {
        casr_cmd(&tmp)
            .env("CLAUDE_HOME", claude_home)
            .env("CLAUDE_CONFIG_DIR", config_dir)
            .args(["info", &source_id])
            .assert()
    };
    info(&filled, &empty).success();
    info(&empty, &filled).failure();
}

// ---------------------------------------------------------------------------
// Part of a session id
// ---------------------------------------------------------------------------

/// Stderr has colors if it is a terminal or they are asked for.
#[test]
fn cli_colors_on_stderr_can_be_forced() {
    let tmp = TempDir::new().unwrap();
    let info = |force: &str| {
        let output = casr_cmd(&tmp)
            .env("CLICOLOR_FORCE", force)
            .args(["--verbose", "info", "nope-123"])
            .output()
            .expect("info should run");
        String::from_utf8(output.stderr).unwrap()
    };
    let colored = info("1");
    assert!(colored.contains("\x1b[1;31mError:"), "{colored}");
    assert!(colored.starts_with('\x1b'), "the log, too: {colored}");
    assert!(!info("0").contains('\x1b'));
}

/// Run a casr command that has to fail, and return its error envelope.
fn casr_json_error(tmp: &TempDir, args: &[&str]) -> serde_json::Value {
    let output = casr_cmd(tmp)
        .arg("--json")
        .args(args)
        .output()
        .expect("casr should run");
    let context = format!("casr --json {args:?}: {output:#?}");
    assert_eq!(output.status.code(), Some(1), "{context}");
    serde_json::from_slice(&output.stderr).unwrap_or_else(|e| panic!("{e}: {context}"))
}

/// With `--json`, log lines are left out, so the result has to say it.
#[test]
fn cli_json_names_the_databases_casr_cannot_read() {
    let tmp = TempDir::new().unwrap();
    let id = setup_cc_fixture(&tmp, "cc_simple");
    let foreign_db = |path: &Path| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch("CREATE TABLE recipes (name TEXT)")
            .unwrap();
    };
    let opencode = tmp.path().join("opencode/opencode.db");
    foreign_db(&opencode);
    // Cursor keeps databases without chats as well.
    foreign_db(
        &tmp.path()
            .join("cursor/User/workspaceStorage/1/state.vscdb"),
    );
    let cursor = tmp.path().join("cursor/User/globalStorage/state.vscdb");
    fs::create_dir_all(cursor.parent().unwrap()).unwrap();
    fs::write(
        &cursor,
        "this is no database, but it is as long as a header of one".repeat(3),
    )
    .unwrap();

    let check = |warnings: &str| {
        for part in [
            "Some OpenCode sessions may be missing: ",
            opencode.to_str().unwrap(),
            "tables present: recipes",
            "Some Cursor sessions may be missing: ",
            cursor.to_str().unwrap(),
            "file is not a database",
        ] {
            assert!(warnings.contains(part), "no {part:?} in {warnings}");
        }
        assert!(!warnings.contains("workspaceStorage"), "{warnings}");
    };
    let list = casr_json(&tmp, &["list", "--all"]);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["warnings"].as_array().unwrap().len(), 2);
    check(&list["warnings"].to_string());

    let error = casr_json_error(&tmp, &["info", "no-such-session"]);
    assert_eq!(error["error_type"], "SessionNotFound");
    check(error["message"].as_str().unwrap());

    let providers = casr_json(&tmp, &["providers"]);
    let providers = providers.as_array().unwrap();
    let warned = providers.iter().filter(|p| p.get("warnings").is_some());
    let warned: Vec<_> = warned.map(|p| p["warnings"].to_string()).collect();
    assert_eq!(warned.len(), 2);
    check(&warned.concat());
    let text = casr_cmd(&tmp).arg("providers").output().unwrap();
    check(&String::from_utf8(text.stdout).unwrap());

    // Nothing is missing where casr didn't have to look.
    let list = casr_json(&tmp, &["list", "--all", "--provider", "cc"]);
    assert!(list.get("warnings").is_none(), "{list:#}");
    let info = casr_json(&tmp, &["info", &id]);
    assert!(info.get("warnings").is_none(), "{info:#}");

    // The database of a project is only read when listing that project.
    let project = tmp.path().join("project");
    foreign_db(&project.join(".opencode/opencode.db"));
    let output = casr_cmd(&tmp)
        .env_remove("OPENCODE_HOME")
        .args(["--json", "list", "--provider", "opc", "--workspace"])
        .arg(&project)
        .output()
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let warnings = list["warnings"].as_array().expect("warnings");
    assert_eq!(warnings.len(), 1, "{list:#}");
    assert!(warnings[0].as_str().unwrap().contains("project/.opencode"));
}

#[test]
fn cli_copies_of_a_codex_session_are_reported() {
    let tmp = TempDir::new().unwrap();
    let id = setup_codex_fixture(&tmp, "codex_modern", "jsonl");
    let info = casr_json(&tmp, &["info", &id]);
    assert!(info.get("warnings").is_none(), "{info:#}");

    let sessions = tmp.path().join("codex/sessions/2026/01");
    let name = format!("rollout-2026-01-01T00-00-00-{id}.jsonl");
    fs::create_dir_all(sessions.join("02")).unwrap();
    fs::copy(
        sessions.join("01").join(&name),
        sessions.join("02").join(&name),
    )
    .unwrap();

    let start = &id[..id.len() - 1];
    for args in [
        &["info", &id][..],
        &["info", &id, "--source", "cod"],
        &["info", start],
        &["resume", "cc", &id, "--dry-run"],
        &["resume", "cc", &id],
    ] {
        let warnings = casr_json(&tmp, args)["warnings"].to_string();
        assert!(
            warnings.contains("There are 2 copies of this Codex session"),
            "{args:?}: {warnings}"
        );
    }
}

#[test]
fn cli_the_start_of_an_id_finds_its_session() {
    const ONE: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const TWO: &str = "aaaaaaaa-0000-4000-8000-000000000002";
    const OTHER: &str = "bbbbbbbb-0000-4000-8000-000000000003";
    let tmp = TempDir::new().unwrap();
    for id in [ONE, TWO, OTHER] {
        setup_cc_fixture_custom(&tmp, "cc_simple", None, Some(id));
    }
    let warning = format!("Resolved 'bbbbbbbb' to {OTHER} (claude-code).");

    let preview = casr_json(&tmp, &["resume", "cod", "bbbbbbbb", "--dry-run"]);
    assert_eq!(preview["source_session_id"], OTHER);
    assert_eq!(preview["warnings"], json!([warning]));

    let resumed = casr_json(&tmp, &["resume", "cod", "bbbbbbbb"]);
    assert_eq!(resumed["source_session_id"], OTHER);
    assert_eq!(resumed["warnings"][0], warning.as_str());
    assert!(Path::new(resumed["written_paths"][0].as_str().unwrap()).is_file());

    let info = casr_json(&tmp, &["info", "BBBBBBBB"]);
    assert_eq!(info["session_id"], OTHER);
    assert_eq!(info["warnings"].as_array().unwrap().len(), 1);
    casr_cmd(&tmp)
        .args(["info", "bbbbbbbb"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&warning));
    // A whole id needs no warning.
    let info = casr_json(&tmp, &["info", OTHER]);
    assert!(info.get("warnings").is_none(), "{info:#}");

    for args in [
        &["resume", "cod", "aaaaaaaa", "--dry-run"][..],
        &["resume", "cod", "aaaaaaaa"],
        &["info", "aaaaaaaa"],
        &["info", "aaaaaaaa", "--source", "cc"],
    ] {
        let error = casr_json_error(&tmp, args);
        assert_eq!(
            error["error_type"], "AmbiguousSessionId",
            "{args:?}: {error:#}"
        );
        let message = error["message"].as_str().unwrap();
        let mut ids: Vec<&str> = Vec::new();
        for candidate in error["candidates"].as_array().unwrap() {
            let id = candidate["session_id"].as_str().unwrap();
            assert!(message.contains(id), "{args:?}: {message}");
            assert_eq!(candidate["provider"], "claude-code", "{args:?}");
            let path = candidate["path"].as_str().unwrap();
            assert!(path.ends_with(&format!("{id}.jsonl")), "{args:?}: {path}");
            ids.push(id);
        }
        ids.sort_unstable();
        assert_eq!(ids, [ONE, TWO], "{args:?}");
    }

    for args in [
        &["resume", "cod", "cccccccc", "--dry-run"][..],
        &["resume", "cod", "cccccccc"],
        &["info", "cccccccc"],
        &["info", "bbbbbbbb", "--source", "cod"],
        // Seven characters are only good for a suggestion.
        &["info", "bbbbbbb"],
    ] {
        let error = casr_json_error(&tmp, args);
        assert_eq!(
            error["error_type"], "SessionNotFound",
            "{args:?}: {error:#}"
        );
    }
}

/// Most providers have no list of their sessions, so this covers the search
/// for ids in each layout.
#[test]
fn cli_the_start_of_an_id_works_for_every_provider() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_cc_fixture_in_workspace(&tmp, "cc_simple");
    let workspace = tmp.path().join("work");

    for target in WRITABLE_TARGETS {
        let id = match *target {
            "cc" => source_id.clone(),
            _ => {
                let resumed = casr_json(&tmp, &["resume", target, &source_id]);
                resumed["target_session_id"].as_str().unwrap().to_string()
            }
        };
        let error = casr_json_error(&tmp, &["info", &id[..7], "--source", target]);
        assert_eq!(error["error_type"], "SessionNotFound", "{target}");
        let candidates = error["candidates"].as_array().expect(target);
        assert_eq!(candidates.len(), 1, "{target}: {error:#}");
        assert_eq!(candidates[0]["session_id"], id, "{target}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(&id), "{target}: {message}");

        let start = &id[..id.len() - 1];
        let info = casr_json(&tmp, &["info", start, "--source", target]);
        assert_eq!(info["session_id"], id, "{target}");

        // Not every tool records the folder.
        if *target == "cc" {
            let folder = workspace.to_str().unwrap();
            assert_eq!(candidates[0]["workspace"], folder);
            assert!(message.contains(folder), "{message}");
        }
    }

    let error = casr_json_error(&tmp, &["resume", "cod", "nope-123"]);
    let message = error["message"].as_str().unwrap();
    assert!(error.get("candidates").is_none(), "{error:#}");
    assert!(message.contains("Checked: Claude Code, "), "{message}");
    assert!(message.contains("casr list --all"), "{message}");
}

// ---------------------------------------------------------------------------
// Codex lookup: whole ids only, and rewound threads
// ---------------------------------------------------------------------------

#[test]
fn cli_part_of_a_codex_id_is_not_a_session() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_codex_fixture(&tmp, "codex_modern", "jsonl");
    let suffix = &source_id[source_id.len() - 2..];
    let file = tmp.path().join(format!(
        "codex/sessions/2026/01/01/rollout-2026-01-01T00-00-00-{source_id}.jsonl"
    ));
    let absolute = file.to_str().expect("utf-8 path");

    for id in [suffix, absolute, "../sessions"] {
        for args in [
            vec!["info", id],
            vec!["info", id, "--source", "cod"],
            vec!["resume", "cc", id, "--dry-run"],
        ] {
            casr_cmd(&tmp)
                .arg("--json")
                .args(&args)
                .assert()
                .failure()
                .stderr(predicate::str::contains("SessionNotFound"));
        }
    }

    let info = casr_json(&tmp, &["info", &source_id]);
    assert_eq!(info["source_path"].as_str(), Some(absolute));
    // A file is named with --source.
    let info = casr_json(&tmp, &["info", &source_id, "--source", absolute]);
    assert_eq!(info["session_id"].as_str(), Some(source_id.as_str()));
}

const REWOUND_THREAD: &str = "4d566b2c-0000-4000-8000-00000000000a";

/// A Codex thread that was rewound to its second prompt: the first file with
/// the abandoned turn, and the segment that continues it.
fn setup_rewound_codex_thread(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let message = |ordinal: u64, role: &str, text: &str| {
        let kind = if role == "user" {
            "input_text"
        } else {
            "output_text"
        };
        serde_json::json!({
            "timestamp": format!("2026-01-01T00:{ordinal:02}:00.000Z"),
            "type": "response_item", "ordinal": ordinal,
            "payload": {"type": "message", "role": role,
                        "content": [{"type": kind, "text": text}]},
        })
        .to_string()
    };
    let meta = |ordinal: u64, base: serde_json::Value| {
        serde_json::json!({
            "timestamp": format!("2026-01-01T00:{ordinal:02}:30.000Z"),
            "type": "session_meta", "ordinal": ordinal,
            "payload": {"id": REWOUND_THREAD, "cwd": "/data/projects/webapp",
                        "history_base": base},
        })
        .to_string()
    };

    let dir = tmp.path().join("codex/sessions/2026/01/01");
    fs::create_dir_all(&dir).expect("create sessions dir");
    let first = dir.join(format!(
        "rollout-2026-01-01T09-00-00-{REWOUND_THREAD}.jsonl"
    ));
    let segment = dir.join(format!(
        "rollout-2026-01-01T03-05-00-{REWOUND_THREAD}_01a2516d-0000-7000-8000-000000000001.jsonl"
    ));
    fs::write(
        &first,
        [
            meta(0, serde_json::Value::Null),
            message(1, "user", "kept question"),
            message(2, "assistant", "kept answer"),
            message(3, "user", "abandoned question"),
            message(4, "assistant", "abandoned answer"),
        ]
        .join("\n"),
    )
    .expect("write first file");
    fs::write(
        &segment,
        [
            meta(
                3,
                serde_json::json!({"thread_id": REWOUND_THREAD, "end_ordinal_exclusive": 3}),
            ),
            message(4, "user", "new question"),
            message(5, "assistant", "new answer"),
        ]
        .join("\n"),
    )
    .expect("write segment");
    (first, segment)
}

#[test]
fn cli_rewound_codex_thread_converts_as_the_live_conversation() {
    let tmp = TempDir::new().unwrap();
    let (_, segment) = setup_rewound_codex_thread(&tmp);

    let info = casr_json(&tmp, &["info", REWOUND_THREAD]);
    assert_eq!(info["messages"], 4);
    assert_eq!(info["source_path"].as_str(), segment.to_str());

    let list = casr_json(&tmp, &["list", "--all", "--provider", "codex"]);
    assert_eq!(list["items"].as_array().map(Vec::len), Some(1), "{list}");

    let resumed = casr_json(&tmp, &["resume", "cc", REWOUND_THREAD]);
    let written = fs::read_to_string(resumed["written_paths"][0].as_str().expect("written path"))
        .expect("read Claude Code session");
    let positions: Vec<usize> = ["kept question", "kept answer", "new question", "new answer"]
        .iter()
        .map(|text| {
            written
                .find(text)
                .unwrap_or_else(|| panic!("{text} missing"))
        })
        .collect();
    assert!(positions.is_sorted(), "turns out of order: {positions:?}");
    assert!(!written.contains("abandoned"), "abandoned turns converted");
}

#[test]
fn cli_compressed_codex_rollout_gives_the_same_session() {
    let tmp = TempDir::new().unwrap();
    let source_id = setup_codex_fixture(&tmp, "codex_modern", "jsonl");
    let views = |tmp: &TempDir| {
        let mut info = casr_json(tmp, &["info", &source_id]);
        let mut list = casr_json(tmp, &["list", "--all", "--provider", "codex"]);
        // What compression changes: the file's name and size.
        for view in [&mut info, &mut list["items"][0]] {
            let view = view.as_object_mut().expect("object");
            for key in [
                "source_path",
                "path",
                "file_size_bytes",
                "file_size_kb",
                "last_active_at",
            ] {
                view.remove(key);
            }
        }
        let plan = casr_json(tmp, &["resume", "cc", &source_id, "--dry-run"]);
        (info, list["items"].clone(), plan["warnings"].clone())
    };
    let before = views(&tmp);

    let plain = tmp.path().join(format!(
        "codex/sessions/2026/01/01/rollout-2026-01-01T00-00-00-{source_id}.jsonl"
    ));
    let content = fs::read(&plain).expect("read rollout");
    let compressed = PathBuf::from(format!("{}.zst", plain.display()));
    let bytes = zstd::encode_all(content.as_slice(), 3).expect("compress");
    fs::write(&compressed, &bytes).expect("write compressed");
    fs::remove_file(&plain).expect("remove plain");
    assert_eq!(views(&tmp), before);

    let by_path = compressed.to_str().expect("utf-8 path");
    let info = casr_json(&tmp, &["info", &source_id, "--source", by_path]);
    assert_eq!(info["session_id"].as_str(), Some(source_id.as_str()));

    casr_json(&tmp, &["resume", "cc", &source_id]);
    assert!(!plain.exists(), "the source must stay compressed");
    assert!(
        fs::read(&compressed).expect("read") == bytes,
        "source changed"
    );

    // A damaged file costs its own session, not the whole list.
    fs::write(&compressed, &bytes[..bytes.len() / 2]).expect("truncate");
    casr_json(&tmp, &["list", "--all", "--provider", "codex"]);
}

#[test]
fn cli_codex_thread_without_its_first_file_warns() {
    let tmp = TempDir::new().unwrap();
    let (first, _) = setup_rewound_codex_thread(&tmp);
    fs::remove_file(first).expect("remove first file");

    let resumed = casr_json(&tmp, &["resume", "cc", REWOUND_THREAD]);
    let warnings = resumed["warnings"].to_string();
    assert!(
        warnings.contains("start of this Codex session is missing"),
        "{warnings}"
    );
}

// ---------------------------------------------------------------------------
// Completions command
// ---------------------------------------------------------------------------

#[test]
fn cli_completions_bash() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .args(["completions", "bash"])
        .assert()
        .success()
        .stdout(predicate::str::contains("casr"));
}

#[test]
fn cli_completions_invalid_shell() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .args(["completions", "ksh"])
        .assert()
        .failure();
}

// ---------------------------------------------------------------------------
// Verbose / trace flags
// ---------------------------------------------------------------------------

#[test]
fn cli_verbose_flag_accepted() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .args(["--verbose", "providers"])
        .assert()
        .success();
}

#[test]
fn cli_trace_flag_accepted() {
    let tmp = TempDir::new().unwrap();
    casr_cmd(&tmp)
        .args(["--trace", "providers"])
        .assert()
        .success();
}

#[test]
fn cli_verbose_emits_debug_logs() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");
    casr_cmd(&tmp)
        .args(["--verbose", "resume", "cod", &session_id, "--dry-run"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains("DEBUG")
                .and(predicate::str::contains("source session resolved")),
        );
}

#[test]
fn cli_trace_emits_trace_logs() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_cc_fixture(&tmp, "cc_simple");
    casr_cmd(&tmp)
        .args(["--trace", "resume", "cod", &session_id, "--dry-run"])
        .assert()
        .success()
        .stderr(predicate::str::contains("TRACE").and(predicate::str::contains("searching")));
}

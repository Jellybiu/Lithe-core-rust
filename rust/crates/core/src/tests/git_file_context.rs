//! `git.resolveFileContext` routes a path to the innermost repository that owns it.

use super::{git_commit_files::git, support::temporary_root};
use crate::execute_json;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let workspace = Self(temporary_root("file-context"));
        for child in ["first", "first/nested"] {
            let directory = workspace.0.join(child);
            fs::create_dir_all(&directory).unwrap();
            git(&directory, &["init", "-q"], None);
        }
        workspace
    }

    fn root(&self, name: &str) -> String {
        lithe_git::simplified_canonical_path(self.0.join(name).canonicalize().unwrap())
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn routes_a_nested_path_to_the_nested_repository() {
    let workspace = Workspace::new();
    let response: Value = serde_json::from_str(&execute_json(
        &json!({
            "id": "resolve", "command": "git.resolveFileContext",
            "payload": {"root": workspace.root("first"), "path": "nested/file.txt"}
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["data"]["root"], workspace.root("first/nested"));
    assert_eq!(response["data"]["path"], "file.txt");
    assert_eq!(response["data"]["ownership"], "git");
}

#[test]
fn git_file_context_history_ignores_git_config_trace() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    // Scope the trace environment to one test executable. The regular history
    // fixtures run against real Git under the same request dispatch as usual.
    let mut test = Command::new(std::env::current_exe().unwrap());
    test.env("GIT_TRACE", "1").args([
        "--exact",
        "tests::git_file_context::git_file_context_history_resolves_index_paths_in_the_selected_repository",
    ]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let result = lithe_git_host::run(
        &mut test,
        None,
        || Instant::now() >= deadline,
        || {},
        |_, _| {},
    );
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.failure.is_none()
            && result.status.is_some_and(|status| status.success())
            && stdout.contains("test result: ok. 1 passed;"),
        "traced Git history fixture failed ({:?}):\n{stdout}\n{}",
        result.failure,
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn git_file_context_history_resolves_index_paths_in_the_selected_repository() {
    let workspace = Workspace::new();
    let root = workspace.root("first");
    let repository = Path::new(&root);
    git(
        repository,
        &["config", "core.precomposeUnicode", "false"],
        None,
    );
    let blob = String::from_utf8(git(
        repository,
        &["hash-object", "-w", "--stdin"],
        Some(b"fixture\n"),
    ))
    .unwrap();
    let blob = blob.trim();
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../fixtures/git/file-history-path-v1.json"
    ))
    .unwrap();

    let mut mismatches = Vec::new();
    for case in fixture["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let ignore_case = if case["ignoreCase"] == true {
            "true"
        } else {
            "false"
        };
        git(
            repository,
            &["config", "core.ignorecase", ignore_case],
            None,
        );
        git(repository, &["read-tree", "--empty"], None);
        let mut entries = Vec::new();
        for entry in case["index"].as_array().unwrap() {
            let stage = entry["stage"].as_u64().unwrap_or(0);
            write!(&mut entries, "100644 {blob} {stage}\t").unwrap();
            if let Some(path) = entry.as_str().or_else(|| entry["path"].as_str()) {
                entries.extend_from_slice(path.as_bytes());
            } else {
                entries.extend(
                    entry["bytes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|byte| u8::try_from(byte.as_u64().unwrap()).unwrap()),
                );
            }
            entries.push(0);
        }
        git(
            repository,
            &["update-index", "-z", "--index-info"],
            Some(&entries),
        );
        let response: Value = serde_json::from_str(&execute_json(
            &json!({
                "id": name, "command": "git.resolveFileContext",
                "payload": {"root":root,"path":case["path"],"forHistory":true},
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(response["ok"], true, "{name}: {response}");
        assert_eq!(response["data"]["path"], case["path"], "{name}");
        assert_eq!(response["data"]["root"], root, "{name}");
        assert_eq!(response["data"]["ownership"], "git", "{name}");
        if response["data"]["historyPath"] != case["historyPath"] {
            mismatches.push(format!(
                "{name}: returned {}, expected {}",
                response["data"]["historyPath"], case["historyPath"]
            ));
        }
    }

    let response: Value = serde_json::from_str(&execute_json(
        &json!({
            "id":"different checkout", "command":"git.resolveFileContext",
            "payload":{"root":root,"path":"nested/file.go","forHistory":true},
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(response["ok"], false, "{response}");
    assert_eq!(response["error"]["code"], "invalid_request", "{response}");
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

pub(super) fn large_history_index(repository: &Path) -> &'static str {
    git(repository, &["config", "core.ignorecase", "true"], None);
    let blob = git(
        repository,
        &["hash-object", "-w", "--stdin"],
        Some(b"fixture\n"),
    );
    let entry = format!("100644 {}\t", std::str::from_utf8(&blob).unwrap().trim());
    let padding = "x".repeat(231);
    // Each unrelated path takes 240 bytes including its NUL. The sole match
    // follows 33,600,000 bytes in Git's byte-sorted index output.
    let mut input = Vec::with_capacity(140_001 * (entry.len() + 240));
    for number in 0..140_000 {
        write!(input, "{entry}f{number:06}-{padding}\0").unwrap();
    }
    write!(input, "{entry}école.go\0").unwrap();
    git(
        repository,
        &["update-index", "-z", "--index-info"],
        Some(&input),
    );
    "école.go"
}

#[test]
fn git_file_context_history_reads_the_match_after_the_capture_limit() {
    let workspace = Workspace::new();
    let root = workspace.root("first");
    let expected = large_history_index(Path::new(&root));
    let response: Value = serde_json::from_str(&execute_json(
        &json!({
            "id": "large-history-index", "command": "git.resolveFileContext",
            "timeoutMilliseconds": 10_000,
            "payload": {"root":root,"path":"ÉCOLE.go","forHistory":true},
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["data"]["root"], root);
    assert_eq!(response["data"]["path"], "ÉCOLE.go");
    assert_eq!(response["data"]["historyPath"], expected);
}

#[test]
fn git_file_context_history_preserves_the_ordinary_git_capture_limit() {
    let workspace = Workspace::new();
    let root = workspace.root("first");
    large_history_index(Path::new(&root));
    let response: Value = serde_json::from_str(&execute_json(
        &json!({
            "id": "ordinary-index-capture", "command": "git.command",
            "timeoutMilliseconds": 12_000,
            "payload": {"root":root,"arguments":["ls-files", "-z"]},
        })
        .to_string(),
    ))
    .unwrap();
    assert_index_capture_limit(&response);
}

pub(super) fn assert_index_capture_limit(response: &Value) {
    assert_eq!(response["error"]["code"], "process_failed");
    assert_eq!(
        response["error"]["message"],
        "Git output exceeded the capture limit"
    );
}

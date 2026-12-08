//! `git.resolveFileContext` routes a path to the innermost repository that owns it.

use super::support::temporary_root;
use crate::execute_json;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let workspace = Self(temporary_root("file-context"));
        for child in ["first", "first/nested"] {
            let directory = workspace.0.join(child);
            fs::create_dir_all(&directory).unwrap();
            assert!(Command::new("git")
                .args(["init", "-q"])
                .current_dir(directory)
                .status()
                .unwrap()
                .success());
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
fn git_file_context_history_resolves_index_paths_in_the_selected_repository() {
    use super::git_commit_files::git;
    use std::path::Path;

    let workspace = Workspace::new();
    let root = workspace.root("first");
    let repository = Path::new(&root);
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
        for path in case["index"].as_array().unwrap() {
            entries.extend_from_slice(
                format!("100644 {blob}\t{}\0", path.as_str().unwrap()).as_bytes(),
            );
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
        assert_eq!(
            response["data"]["historyPath"], case["historyPath"],
            "{name}: {response}"
        );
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
}

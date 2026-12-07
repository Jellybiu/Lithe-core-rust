//! Git's compatibility display and the raw identities of committed paths.

use super::support::{temporary_root, Cleanup};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LEADING_QUOTE: &[u8] = b"\"lead.txt";
const TRAILING_BACKSLASH: &[u8] = b"tail\\";
const LEGACY_SHOW: &[&str] = &[
    "-c",
    "core.quotepath=false",
    "show",
    "--pretty=format:",
    "--name-status",
    "--find-renames",
];

fn git(root: &Path, arguments: &[&str], input: Option<&[u8]>) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let output = lithe_git_host::run(
        Command::new("git").current_dir(root).args(arguments),
        input,
        || Instant::now() >= deadline,
        || {},
        |_, _| {},
    );
    assert!(
        output.failure.is_none() && output.status.is_some_and(|status| status.success()),
        "{arguments:?}: {:?}: {}",
        output.failure,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_text(root: &Path, arguments: &[&str], input: Option<&[u8]>) -> String {
    String::from_utf8(git(root, arguments, input))
        .unwrap()
        .trim_end()
        .to_string()
}

fn repository(root: &Path) {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q", "-b", "main"], None);
    git(root, &["config", "user.name", "Lithe Tests"], None);
    git(root, &["config", "user.email", "test@example.com"], None);
    git(root, &["config", "commit.gpgsign", "false"], None);
}

fn blob(root: &Path, contents: &[u8]) -> String {
    git_text(root, &["hash-object", "-w", "--stdin"], Some(contents))
}

// Build entries directly with Git so the same test can name files that the
// host filesystem cannot create, such as a path containing invalid UTF-8.
fn tree(root: &Path, entries: &[(&[u8], &str)], subtree: Option<&str>) -> String {
    let mut input = Vec::new();
    if let Some(tree) = subtree {
        input.extend_from_slice(format!("040000 tree {tree}\tsub\0").as_bytes());
    }
    for (path, blob) in entries {
        input.extend_from_slice(format!("100644 blob {blob}\t").as_bytes());
        input.extend_from_slice(path);
        input.push(0);
    }
    git_text(root, &["mktree", "-z"], Some(&input))
}

fn commit(root: &Path, tree: &str, parents: &[&str]) -> String {
    let mut arguments = vec!["commit-tree", tree, "-m", "fixture"];
    for parent in parents {
        arguments.extend(["-p", parent]);
    }
    git_text(root, &arguments, None)
}

pub(super) fn path_fixture(root: &Path) -> String {
    repository(root);
    let blob = blob(root, b"content\n");
    let paths: &[&[u8]] = &[
        LEADING_QUOTE,
        TRAILING_BACKSLASH,
        b"plain.txt",
        "日本語.txt".as_bytes(),
        "replacement-�.txt".as_bytes(),
        b"replacement-\xff.txt",
        b"ctrl-\x01\x07\x08\t\n\x0b\x0c\r\x1f\x7f.txt",
    ];
    let entries: Vec<_> = paths.iter().map(|&name| (name, blob.as_str())).collect();
    commit(root, &tree(root, &entries, None), &[])
}

pub(super) fn legacy_rows(root: &Path, revision: &str) -> Vec<Value> {
    let mut arguments = LEGACY_SHOW.to_vec();
    arguments.push(revision);
    let bytes = git(root, &arguments, None);
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| {
            let (status, paths) = line.split_once('\t')?;
            let path = paths.rsplit('\t').next().unwrap();
            Some(json!({"status": status, "path": path}))
        })
        .collect()
}

pub(super) fn assert_legacy(files: &Value, root: &Path, revision: &str) {
    let legacy: Vec<_> = files
        .as_array()
        .unwrap()
        .iter()
        .cloned()
        .map(|mut file| {
            file.as_object_mut().unwrap().remove("literalPath");
            file
        })
        .collect();
    assert_eq!(legacy, legacy_rows(root, revision));
}

fn query(root: &Path, revision: &str, record: bool) -> (Value, Vec<Value>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let response: Value = serde_json::from_str(&crate::execute_json_with_events(
        &json!({
            "id": format!("commit-files-{revision}"), "command": "git.commitFiles", "payload": {"root": root, "commit": revision},
            "gitExecution": {"consoleQueries": if record {vec!["log"]} else {vec![]}},
        })
        .to_string(),
        Arc::new(move |event| recorded.lock().unwrap().push(serde_json::from_str(event).unwrap())),
    ))
    .unwrap();
    assert_eq!(response["ok"], true, "{response}");
    let files = response["data"]["files"].clone();
    assert_legacy(&files, root, revision);
    let events = events.lock().unwrap().clone();
    (files, events)
}

#[test]
fn git_commit_files_returns_literal_paths_without_changing_legacy_display() {
    let root = temporary_root("git-commit-file-paths");
    let _cleanup = Cleanup(root.clone());
    let first = path_fixture(&root);
    let (files, events) = query(&root, &first, true);
    let starts: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "started")
        .collect();
    assert_eq!(starts.len(), 1, "{events:?}");
    assert_eq!(starts[0]["query"], true);
    assert_eq!(starts[0]["queryCategory"], "log");
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "finished")
            .count(),
        1,
        "{events:?}"
    );

    let display = legacy_rows(&root, &first)[0]["path"]
        .as_str()
        .unwrap()
        .to_string();
    let introduced = blob(&root, b"another file\n");
    let first_tree = git_text(&root, &["rev-parse", &format!("{first}^{{tree}}")], None);
    let mut input = git(&root, &["ls-tree", "-z", &first_tree], None);
    input.extend_from_slice(format!("100644 blob {introduced}\t{display}\0").as_bytes());
    let second_tree = git_text(&root, &["mktree", "-z"], Some(&input));
    let second = commit(&root, &second_tree, &[&first]);
    let (collision, silent_events) = query(&root, &second, false);
    assert!(silent_events.iter().all(|event| event["type"] != "started"));

    assert_eq!(files[0]["literalPath"], "\"lead.txt");
    assert_eq!(collision[0]["literalPath"], display);
    assert_ne!(files[0]["literalPath"], collision[0]["literalPath"]);
    assert_eq!(files[0]["path"], collision[0]["literalPath"]);
    for path in [
        "tail\\",
        "plain.txt",
        "日本語.txt",
        "ctrl-\x01\x07\x08\t\n\x0b\x0c\r\x1f\x7f.txt",
    ] {
        assert!(
            files
                .as_array()
                .unwrap()
                .iter()
                .any(|file| file["literalPath"] == path),
            "{files}"
        );
    }
    let indistinguishable: Vec<_> = files
        .as_array()
        .unwrap()
        .iter()
        .filter(|file| file["path"] == "replacement-�.txt")
        .collect();
    assert_eq!(indistinguishable.len(), 2);
    assert_eq!(indistinguishable[0]["literalPath"], "replacement-�.txt");
    assert!(indistinguishable[1].get("literalPath").is_none());
}

#[test]
fn git_commit_files_preserves_deleted_and_renamed_paths_and_combined_merge() {
    let root = temporary_root("git-commit-file-status");
    let _cleanup = Cleanup(root.clone());
    repository(&root);
    let deleted = blob(&root, b"delete me\n");
    let original = blob(&root, b"same content after rename\n");
    let changed = blob(&root, b"edit from the other parent\n");
    let resolved = blob(&root, b"merge result\n");
    let base_tree = tree(
        &root,
        &[(b"deleted\\", &deleted), (b"source.txt", &original)],
        None,
    );
    let base = commit(&root, &base_tree, &[]);
    let renamed = commit(
        &root,
        &tree(&root, &[(LEADING_QUOTE, &original)], None),
        &[&base],
    );
    let other = commit(
        &root,
        &tree(&root, &[(LEADING_QUOTE, &changed)], None),
        &[&base],
    );
    let (files, _) = query(&root, &renamed, false);
    assert_eq!(files.as_array().unwrap().len(), 2, "{files}");
    let file = |status| {
        files
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["status"] == status)
            .unwrap()
    };
    assert_eq!(file("D")["literalPath"], "deleted\\");
    assert_eq!(file("R100")["literalPath"], "\"lead.txt");

    let merge = commit(
        &root,
        &tree(&root, &[(LEADING_QUOTE, &resolved)], None),
        &[&renamed, &other],
    );
    let (files, _) = query(&root, &merge, false);
    assert_eq!(files.as_array().unwrap().len(), 1, "{files}");
    assert_eq!(files[0]["status"], "MM");
    assert_eq!(files[0]["literalPath"], "\"lead.txt");
}

#[test]
fn git_commit_files_keeps_the_scope_of_a_relative_diff() {
    let root = temporary_root("git-commit-file-scope");
    let _cleanup = Cleanup(root.clone());
    repository(&root);
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    git(&root, &["config", "diff.relative", "true"], None);
    let blob = blob(&root, b"content\n");
    let subtree = tree(&root, &[(LEADING_QUOTE, &blob)], None);
    let rev = commit(
        &root,
        &tree(&root, &[(b"outside.txt", &blob)], Some(&subtree)),
        &[],
    );
    let (files, _) = query(&root, &rev, false);
    assert_eq!(files.as_array().unwrap().len(), 2, "{files}");
    assert!(
        files
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["literalPath"] == "sub/\"lead.txt"),
        "{files}"
    );

    let (files, _) = query(&sub, &rev, false);
    assert_eq!(files.as_array().unwrap().len(), 1, "{files}");
    assert!(files[0].get("literalPath").is_none(), "{files}");
}

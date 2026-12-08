//! Resolve a file to its actual Git checkout, independently of UI selection.

use lithe_platform::paths::slash_separated;
use lithe_platform::Platform;
use lithe_protocol::{CoreError, ErrorCode};
use regex::bytes::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
/// A path, absolute or relative to `root`, to route to its owning checkout.
pub struct Request {
    root: String,
    path: String,
    #[serde(default)]
    for_history: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
/// The checkout that owns a path, and the path relative to that checkout.
pub struct Context {
    root: String,
    path: String,
    ownership: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    history_path: Option<String>,
}

/// Resolve the parent, keeping a missing suffix for deleted files. The final
/// component is never canonicalized: a tracked symlink belongs to the checkout
/// containing the link, not to the repository containing its target.
fn resolved_parent(path: &Path) -> Result<PathBuf, CoreError> {
    let mut candidate = path;
    let mut missing = Vec::new();
    loop {
        match super::canonicalize_simplified(candidate) {
            Ok(mut existing) => {
                if !super::fs::is_dir(&existing).map_err(super::git_path_error)? {
                    return Err(CoreError::new(
                        ErrorCode::InvalidRequest,
                        "Git file parent is not a directory",
                    ));
                }
                for name in missing.into_iter().rev() {
                    existing.push(name);
                }
                return Ok(existing);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = candidate
                    .file_name()
                    .ok_or_else(|| super::git_path_error(error))?;
                missing.push(name.to_os_string());
                candidate = candidate.parent().ok_or_else(|| {
                    CoreError::new(ErrorCode::InvalidRequest, "Invalid Git file path")
                })?;
            }
            Err(error) => return Err(super::git_path_error(error)),
        }
    }
}

/// Resolve the deepest actual Git checkout and the file's path inside it.
/// Missing directories use their nearest existing ancestor; discovery failures
/// never silently fall back to the currently selected repository.
pub fn resolve(request: Request) -> Result<Option<Context>, CoreError> {
    if request.path.is_empty() || request.path.contains('\0') {
        return Err(CoreError::new(
            ErrorCode::InvalidRequest,
            "Invalid Git file path",
        ));
    }
    let requested = Path::new(&request.path);
    let absolute = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        PathBuf::from(super::validate_root(&request.root)?).join(requested)
    };
    super::validate_windows_git_path(&absolute).map_err(super::git_path_error)?;
    // Ambiguous parent segments after a missing directory cannot be resolved
    // correctly against symbolic links; reject rather than guess ownership.
    if absolute
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(CoreError::new(
            ErrorCode::InvalidRequest,
            "Invalid Git file path",
        ));
    }
    let name = absolute
        .file_name()
        .ok_or_else(|| CoreError::new(ErrorCode::InvalidRequest, "Invalid Git file path"))?;
    let parent = absolute
        .parent()
        .ok_or_else(|| CoreError::new(ErrorCode::InvalidRequest, "Invalid Git file path"))?;
    let resolved = resolved_parent(parent)?.join(name);
    let mut existing = resolved.parent().expect("resolved file has a parent");
    loop {
        match super::fs::is_dir(existing) {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(super::git_path_error(error)),
        }
        existing = existing.parent().ok_or_else(|| {
            CoreError::new(ErrorCode::WorkspaceNotFound, "Workspace does not exist")
        })?;
    }
    let Some(root) = super::discover_containing_repository(existing)? else {
        return Ok(None);
    };
    if request.for_history {
        let selected = super::validate_root(&request.root)?;
        let selected =
            super::canonicalize_simplified(Path::new(&selected)).map_err(super::git_path_error)?;
        if root != selected {
            return Err(CoreError::new(
                ErrorCode::InvalidRequest,
                "File history requires the owning Git repository root",
            ));
        }
    }
    let relative = resolved.strip_prefix(&root).map_err(|_| {
        CoreError::new(
            ErrorCode::InvalidRequest,
            "File is outside its Git repository",
        )
    })?;
    let relative = relative
        .to_str()
        .ok_or_else(|| CoreError::new(ErrorCode::InvalidRequest, "Git file path is not UTF-8"))?;
    let relative = slash_separated(relative, Platform::HOST).into_owned();
    if relative.is_empty() {
        return Err(CoreError::new(
            ErrorCode::InvalidRequest,
            "Invalid Git file path",
        ));
    }
    let root = root.to_str().ok_or_else(|| {
        CoreError::new(
            ErrorCode::InvalidRequest,
            "Git repository path is not UTF-8",
        )
    })?;
    let root = slash_separated(root, Platform::HOST).into_owned();
    let history_path = request
        .for_history
        .then(|| indexed_history_path(&root, &relative))
        .transpose()?;
    Ok(Some(Context {
        root,
        path: relative,
        ownership: "git",
        history_path,
    }))
}

fn indexed_history_path(root: &str, path: &str) -> Result<String, CoreError> {
    let narrow = read_index_paths(root, Some(path))?;
    let depth = path.bytes().filter(|&byte| byte == b'/').count();
    let narrow_paths = || {
        index_paths(&narrow).filter(move |candidate| {
            !candidate.is_empty() && candidate.iter().filter(|&&byte| byte == b'/').count() == depth
        })
    };
    let matched = preferred_index_path(path, narrow_paths());
    let ascii = path.is_ascii();
    if matched == Some(path) || (ascii && matched.is_none()) {
        return Ok(path.to_owned());
    }
    if !super::commits::git_bool_config(root, "core.ignorecase")? {
        return Ok(path.to_owned());
    }
    if ascii {
        return Ok(matched.unwrap_or(path).to_owned());
    }

    // Git's narrow pathspec can miss a Unicode spelling even when it found
    // another candidate. Establish uniqueness from one complete index read.
    let same_spelling =
        Regex::new(&format!(r"(?i)\A{}\z", regex::escape(path))).map_err(|error| {
            CoreError::new(ErrorCode::InvalidRequest, "Invalid Git history path")
                .with_details(error.to_string())
        })?;
    let complete = read_index_paths(root, None)?;
    // Preserve matches Git identified if they are still in the latest index.
    let git_matches: HashSet<_> = narrow_paths().collect();
    let matches = index_paths(&complete)
        .filter(|candidate| git_matches.contains(candidate) || same_spelling.is_match(candidate));
    Ok(preferred_index_path(path, matches)
        .unwrap_or(path)
        .to_owned())
}

fn read_index_paths(root: &str, path: Option<&str>) -> Result<Vec<u8>, CoreError> {
    let mut arguments = vec![
        "ls-files".to_string(),
        "--cached".to_string(),
        "--full-name".to_string(),
        "-z".to_string(),
    ];
    if let Some(path) = path {
        arguments.extend([
            "--".to_string(),
            super::commits::format_literal_pathspec(path, true),
        ]);
    }
    let output = super::capture_git_with_options(root, &arguments, None, true)?;
    if output.exit_code != 0 {
        return Err(
            CoreError::new(ErrorCode::ProcessFailed, "Could not read the Git index")
                .with_details(output.into_command_response(&arguments).output),
        );
    }
    Ok(output.stdout)
}

fn index_paths(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split_inclusive(|&byte| byte == 0)
        .filter_map(|field| field.strip_suffix(b"\0"))
}

// Compare raw identities so repeated conflict stages count once and a lossy
// display spelling cannot stand in for the actual Git path.
fn preferred_index_path<'a>(
    path: &'a str,
    matches: impl Iterator<Item = &'a [u8]>,
) -> Option<&'a str> {
    let mut alternative = None;
    let mut ambiguous = false;
    for candidate in matches {
        if candidate == path.as_bytes() {
            return Some(path);
        }
        match alternative {
            None => alternative = Some(candidate),
            Some(previous) if previous != candidate => ambiguous = true,
            Some(_) => {}
        }
    }
    if ambiguous {
        return None;
    }
    alternative.and_then(super::parse::trusted_commit_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Repositories(PathBuf);
    impl Repositories {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "lithe-file-context-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            for child in ["first", "second", "first/nested"] {
                let directory = root.join(child);
                fs::create_dir_all(&directory).unwrap();
                assert!(Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(directory)
                    .status()
                    .unwrap()
                    .success());
            }
            Self(root)
        }
        fn root(&self, name: &str) -> String {
            lithe_platform::paths::slash_separated_path(
                &super::super::canonicalize_simplified(&self.0.join(name)).unwrap(),
                Platform::HOST,
            )
        }
        fn resolve(&self, root: &str, path: &str) -> Option<Context> {
            resolve(Request {
                root: root.into(),
                path: path.into(),
                for_history: false,
            })
            .unwrap()
        }
    }
    impl Drop for Repositories {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn discovers_sibling_nested_and_deleted_files() {
        let repos = Repositories::new();
        let first = repos.root("first");
        let second = repos.root("second");
        let nested = repos.root("first/nested");
        let context = repos
            .resolve(&first, &format!("{second}/deleted/deep/file.txt"))
            .unwrap();
        assert_eq!(
            (
                context.root.as_str(),
                context.path.as_str(),
                context.ownership
            ),
            (second.as_str(), "deleted/deep/file.txt", "git")
        );
        let context = repos.resolve(&first, "nested/missing/file.txt").unwrap();
        assert_eq!(
            (context.root.as_str(), context.path.as_str()),
            (nested.as_str(), "missing/file.txt")
        );
        assert!(repos
            .resolve(&first, &format!("{}/outside.txt", repos.0.display()))
            .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn follows_parent_links_but_not_the_file_symlink() {
        use std::os::unix::fs::symlink;
        let repos = Repositories::new();
        let first = repos.root("first");
        let second = repos.root("second");
        symlink(repos.0.join("second"), repos.0.join("first/linkdir")).unwrap();
        symlink(
            repos.0.join("second/target"),
            repos.0.join("first/linkfile"),
        )
        .unwrap();
        let context = repos.resolve(&first, "linkdir/missing/file.txt").unwrap();
        assert_eq!(
            (context.root.as_str(), context.path.as_str()),
            (second.as_str(), "missing/file.txt")
        );
        let context = repos.resolve(&first, r"literal\name.txt").unwrap();
        assert_eq!(context.path, r"literal\name.txt");
        let context = repos.resolve(&first, "linkfile").unwrap();
        assert_eq!(
            (context.root.as_str(), context.path.as_str()),
            (first.as_str(), "linkfile")
        );
    }

    #[test]
    fn rejects_ambiguous_parent_segments() {
        let repos = Repositories::new();
        let root = repos.root("first");
        assert!(resolve(Request {
            root,
            path: "missing/../file".into(),
            for_history: false,
        })
        .is_err());
    }
}

use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;

#[derive(Debug)]
pub enum Target {
    File(PathBuf),
    Redirect,
    NotFound,
}

/// Maps a raw request path under the canonical `root`.
/// A folder URL without a trailing slash needs a redirect. With one, the first
/// existing name from `index` is served.
pub fn resolve(root: &Path, url_path: &str, index: &[String], case_insensitive: bool) -> Target {
    let Ok(decoded) = percent_decode_str(url_path).decode_utf8() else {
        return Target::NotFound;
    };
    if decoded.contains('\0') || decoded.contains('\\') {
        return Target::NotFound;
    }

    let relative = decoded.trim_start_matches('/');
    if relative.split('/').any(|segment| segment.starts_with('.')) {
        return Target::NotFound;
    }

    let Some(target) =
        locate(root, relative, case_insensitive).and_then(|path| path.canonicalize().ok())
    else {
        return Target::NotFound;
    };
    if !target.starts_with(root) {
        return Target::NotFound;
    }

    if target.is_dir() {
        if !url_path.ends_with('/') {
            return Target::Redirect;
        }
        for name in index {
            let Some(candidate) = locate(&target, name, case_insensitive) else {
                continue;
            };
            if let Some(file) = canonical_file(&candidate, root) {
                return Target::File(file);
            }
        }
        return Target::NotFound;
    }

    if target.is_file() {
        Target::File(target)
    } else {
        Target::NotFound
    }
}

/// Joins `relative` under `dir`. With `case_insensitive`, each segment falls
/// back to a directory entry that matches ignoring ASCII case.
fn locate(dir: &Path, relative: &str, case_insensitive: bool) -> Option<PathBuf> {
    if !case_insensitive {
        return Some(dir.join(relative));
    }

    let mut current = dir.to_path_buf();
    for segment in relative.split('/').filter(|segment| !segment.is_empty()) {
        let exact = current.join(segment);
        current = if exact.exists() {
            exact
        } else {
            find_entry_ignoring_ascii_case(&current, segment)?
        };
    }
    Some(current)
}

fn find_entry_ignoring_ascii_case(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut matches: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|entry_name| entry_name.eq_ignore_ascii_case(name))
        })
        .map(|entry| entry.path())
        .collect();
    matches.sort();
    matches.into_iter().next()
}

fn canonical_file(path: &Path, root: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    (path.starts_with(root) && path.is_file()).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn index() -> Vec<String> {
        ["index.md", "index.html"].map(String::from).to_vec()
    }

    #[test]
    fn resolves_files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a b.txt"), b"hi").unwrap();
        fs::write(dir.path().join("café.txt"), b"unicode").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/file.md"), b"md").unwrap();
        fs::write(dir.path().join("sub/index.html"), b"index").unwrap();
        fs::create_dir(dir.path().join("no-index")).unwrap();
        let root = dir.path().canonicalize().unwrap();

        assert!(matches!(
            resolve(&root, "/a%20b.txt", &[], false),
            Target::File(_)
        ));
        assert!(matches!(
            resolve(&root, "/caf%C3%A9.txt", &[], false),
            Target::File(_)
        ));
        assert!(matches!(
            resolve(&root, "/sub/file.md", &[], false),
            Target::File(_)
        ));
        assert!(matches!(
            resolve(&root, "/sub", &[], false),
            Target::Redirect
        ));
        assert!(matches!(
            resolve(&root, "/sub/", &index(), false),
            Target::File(_)
        ));
        assert!(matches!(
            resolve(&root, "/no-index/", &index(), false),
            Target::NotFound
        ));
        assert!(matches!(resolve(&root, "/", &[], false), Target::NotFound));
        assert!(matches!(
            resolve(&root, "/missing", &[], false),
            Target::NotFound
        ));
    }

    #[test]
    fn picks_index_names_in_order() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.html"), b"html").unwrap();
        fs::write(dir.path().join("index.md"), b"md").unwrap();
        let root = dir.path().canonicalize().unwrap();

        match resolve(&root, "/", &index(), false) {
            Target::File(path) => {
                assert_eq!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("index.md")
                );
            }
            other => panic!("expected index.md, got {other:?}"),
        }
        match resolve(&root, "/", &["index.html".into(), "index.md".into()], false) {
            Target::File(path) => {
                assert_eq!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("index.html")
                );
            }
            other => panic!("expected index.html, got {other:?}"),
        }
    }

    #[test]
    fn matches_names_ignoring_ascii_case_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("Folder")).unwrap();
        fs::write(dir.path().join("Folder/POKEDEX.md"), b"dex").unwrap();
        fs::write(dir.path().join("Folder/INDEX.MD"), b"index").unwrap();
        fs::write(dir.path().join("Top.MD"), b"top").unwrap();
        let root = dir.path().canonicalize().unwrap();

        assert!(matches!(
            resolve(&root, "/Top.MD", &[], false),
            Target::File(_)
        ));
        assert!(matches!(
            resolve(&root, "/top.md", &[], false),
            Target::NotFound
        ));
        assert!(matches!(
            resolve(&root, "/top.md", &[], true),
            Target::File(_)
        ));
        assert!(matches!(
            resolve(&root, "/folder/pokedex.md", &[], true),
            Target::File(_)
        ));
        assert!(matches!(
            resolve(&root, "/Folder/", &["index.md".into()], false),
            Target::NotFound
        ));
        assert!(matches!(
            resolve(&root, "/Folder/", &["index.md".into()], true),
            Target::File(_)
        ));
        assert!(matches!(
            resolve(&root, "/.TOP.MD", &[], true),
            Target::NotFound
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_escaping_symlink_ignoring_case() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"outside").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            dir.path().join("Secret.txt"),
        )
        .unwrap();
        let root = dir.path().canonicalize().unwrap();

        assert!(matches!(
            resolve(&root, "/secret.txt", &[], true),
            Target::NotFound
        ));
    }

    #[test]
    fn rejects_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".env"), b"secret").unwrap();
        let root = dir.path().canonicalize().unwrap();

        for path in [
            "/../etc/passwd",
            "/%2e%2e/etc/passwd",
            "/%252e%252e/etc/passwd",
            "/.env",
            "/a/.hidden",
            "/a%5Cb",
            "/%00",
            "/%ff",
        ] {
            assert!(
                matches!(resolve(&root, path, &index(), false), Target::NotFound),
                "{path}"
            );
            assert!(
                matches!(resolve(&root, path, &index(), true), Target::NotFound),
                "{path} (case-insensitive)"
            );
        }
    }
}

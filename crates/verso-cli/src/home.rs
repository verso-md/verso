use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Resolve the user-level verso state directory.
///
/// Honors `VERSO_HOME` when set and non-empty; otherwise defaults to
/// `$HOME/.verso` (or `%USERPROFILE%\.verso` on Windows).
#[cfg(not(test))]
pub fn verso_home_dir() -> Option<PathBuf> {
    resolve_home_dir(|key| std::env::var_os(key))
}

/// Unit tests never use the developer's state directory, whatever the
/// environment says: they share a temporary one per test process.
#[cfg(test)]
pub fn verso_home_dir() -> Option<PathBuf> {
    Some(test_home::dir().to_path_buf())
}

/// The user's home directory: `$HOME`, or `%USERPROFILE%` on Windows.
#[cfg(not(test))]
pub fn user_home_dir() -> Option<PathBuf> {
    resolve_user_home_dir(|key| std::env::var_os(key))
}

/// Like the test version of [`verso_home_dir`], never the developer's own.
#[cfg(test)]
pub fn user_home_dir() -> Option<PathBuf> {
    Some(test_home::dir().join("user-home"))
}

/// `path` for people to read: starting with `~` if it is in the user's home
/// directory. `path` must be canonical, as paths in the index are.
pub fn display_path(path: &str) -> String {
    static HOME: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| {
        let home = user_home_dir()?;
        Some(std::fs::canonicalize(&home).unwrap_or(home))
    });
    abbreviate_home(path, home.as_deref())
}

/// `path` with a leading `~/` replaced by the user's home directory. On Windows
/// also `~\\`, which [`display_path`] gives there.
pub fn expand_tilde(path: &str) -> PathBuf {
    expand_home(path, user_home_dir(), cfg!(windows))
}

fn expand_home(path: &str, home: Option<PathBuf>, windows: bool) -> PathBuf {
    let rest = path.strip_prefix('~').and_then(|rest| {
        rest.strip_prefix('/')
            .or_else(|| rest.strip_prefix('\\').filter(|_| windows))
    });
    match (rest, home) {
        // Joining what starts with a separator would replace the home directory.
        (Some(rest), Some(home)) => {
            home.join(rest.trim_start_matches(|c| c == '/' || (windows && c == '\\')))
        }
        _ => PathBuf::from(path),
    }
}

fn abbreviate_home(path: &str, home: Option<&Path>) -> String {
    match home.and_then(|home| Path::new(path).strip_prefix(home).ok()) {
        Some(rest) => Path::new("~").join(rest).to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

fn resolve_home_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(override_dir) = var("VERSO_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(override_dir));
    }
    resolve_user_home_dir(var).map(|h| h.join(".verso"))
}

fn resolve_user_home_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |key| var(key).filter(|v| !v.is_empty());
    var("HOME")
        .or_else(|| var("USERPROFILE"))
        .map(PathBuf::from)
}

/// The name of the global user config in the state directory.
pub const CONFIG_FILE: &str = "config.toml";

/// Path to the global user config (`$VERSO_HOME/config.toml` or `~/.verso/config.toml`).
pub fn config_path() -> Option<PathBuf> {
    verso_home_dir().map(|d| d.join(CONFIG_FILE))
}

/// The path of `file` in the state directory for people to read, such as
/// `~/.verso/config.toml`.
pub fn state_display(file: &str) -> String {
    let path = verso_home_dir().unwrap_or_default().join(file);
    // `display_path` needs a canonical path. Only the directory, so that a
    // symlinked file is still shown where verso looks for it.
    let path = match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => dir
            .canonicalize()
            .map_or_else(|_| path.clone(), |dir| dir.join(name)),
        _ => path,
    };
    display_path(&path.to_string_lossy())
}

/// Create the state directory, if it isn't there, for the user alone. Parents
/// that are missing too get the usual permissions.
pub fn create_state_dir(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        // Another process just created it.
        Err(_) if dir.is_dir() => Ok(()),
        result => result,
    }
}

/// Give `file`, just created in the state directory `dir`, to whoever owns that:
/// root running verso on a user's state directory must not lock the user out.
#[cfg_attr(not(unix), allow(unused_variables))]
pub fn give_to_owner_of(dir: &Path, file: &std::fs::File) {
    #[cfg(unix)]
    if let (Ok(dir), Ok(meta)) = (std::fs::metadata(dir), file.metadata()) {
        use std::os::unix::fs::{fchown, MetadataExt};
        if dir.uid() != meta.uid() {
            let _ = fchown(file, Some(dir.uid()), Some(dir.gid()));
        }
    }
}

/// Directory of the `verso search` index (`$VERSO_HOME/search` or `~/.verso/search`).
pub fn search_dir() -> Option<PathBuf> {
    verso_home_dir().map(|d| d.join("search"))
}

#[cfg(test)]
mod test_home {
    use std::path::Path;
    use std::sync::OnceLock;

    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();

    pub(super) fn dir() -> &'static Path {
        DIR.get_or_init(|| {
            // Statics are never dropped, and nextest runs each test in its own
            // process, so without this every run would leave many directories.
            // SAFETY: `atexit` is in the C runtime std links, and `remove` is
            // an `extern "C"` function that doesn't unwind.
            unsafe { atexit(remove) };
            tempfile::Builder::new()
                .prefix("verso-cli-test-home-")
                .tempdir()
                .expect("failed to create a temporary verso home")
        })
        .path()
    }

    extern "C" {
        fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
    }

    extern "C" fn remove() {
        if let Some(dir) = DIR.get() {
            let _ = std::fs::remove_dir_all(dir.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(vars: &[(&str, &str)]) -> Option<PathBuf> {
        resolve_home_dir(|key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(v))
        })
    }

    #[test]
    fn test_verso_home_overrides_home() {
        assert_eq!(
            resolve(&[("HOME", "/h"), ("VERSO_HOME", "/custom")]),
            Some(PathBuf::from("/custom"))
        );
    }

    #[test]
    fn test_empty_verso_home_falls_back_to_home() {
        assert_eq!(
            resolve(&[("HOME", "/h"), ("USERPROFILE", "/u"), ("VERSO_HOME", "")]),
            Some(PathBuf::from("/h/.verso"))
        );
    }

    #[test]
    fn test_empty_home_falls_back_to_userprofile() {
        assert_eq!(
            resolve(&[("HOME", ""), ("USERPROFILE", "/u")]),
            Some(PathBuf::from("/u/.verso"))
        );
        assert_eq!(resolve(&[]), None);
    }

    #[test]
    fn test_paths_in_the_home_directory_are_abbreviated() {
        let home = Some(Path::new("/Users/ann"));
        assert_eq!(abbreviate_home("/Users/ann/a/b.md", home), "~/a/b.md");
        assert_eq!(
            abbreviate_home("/Users/anna/b.md", home),
            "/Users/anna/b.md"
        );
        assert_eq!(abbreviate_home("/srv/b.md", home), "/srv/b.md");
        assert_eq!(abbreviate_home("/srv/b.md", None), "/srv/b.md");
    }

    #[test]
    fn test_a_leading_tilde_is_the_home_directory() {
        let expand = |path: &str, windows: bool| {
            expand_home(path, Some(PathBuf::from("/Users/ann")), windows)
        };
        for windows in [false, true] {
            assert_eq!(expand("~/a/b.md", windows), Path::new("/Users/ann/a/b.md"));
            assert_eq!(expand("~//a.md", windows), Path::new("/Users/ann/a.md"));
            assert_eq!(expand("~bob/b.md", windows), Path::new("~bob/b.md"));
            assert_eq!(expand("/srv/~/b.md", windows), Path::new("/srv/~/b.md"));
        }
        let home = Path::new("/Users/ann");
        assert_eq!(expand(r"~\a.md", true), home.join("a.md"));
        assert_eq!(
            expand(r"~\a.md", false),
            Path::new(r"~\a.md"),
            "a file name"
        );
        // What is shown for a path leads back to it.
        let path = home.join("notes").join("doc.md");
        let shown = abbreviate_home(path.to_str().unwrap(), Some(home));
        assert_eq!(expand(&shown, cfg!(windows)), path);
        assert_eq!(expand_home("~/a.md", None, true), Path::new("~/a.md"));
    }

    #[test]
    fn test_unit_tests_use_a_temporary_home_for_all_state_paths() {
        let dir = verso_home_dir().unwrap();
        assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
        assert_ne!(
            Some(&dir),
            resolve_home_dir(|k| std::env::var_os(k)).as_ref()
        );
        assert_eq!(config_path(), Some(dir.join("config.toml")));
        assert_eq!(search_dir(), Some(dir.join("search")));
        assert_eq!(user_home_dir(), Some(dir.join("user-home")));
    }

    #[cfg(unix)]
    #[test]
    fn test_only_a_state_dir_that_verso_creates_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tmp.path().join("parent/state");
        create_state_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        // Whatever the umask makes usual.
        let usual = tmp.path().join("usual");
        std::fs::create_dir(&usual).unwrap();
        assert_eq!(mode(dir.parent().unwrap()), mode(&usual));

        std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o750)).unwrap();
        create_state_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o750);
    }
}

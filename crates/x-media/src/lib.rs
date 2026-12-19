pub mod media;
pub mod site;

/// Prefix every temp file and temp dir this project creates, so a startup
/// sweep can recognise its own leftovers: a killed process leaves them behind
/// (`TempDir`/`NamedTempFile` clean up on drop, and a killed process runs no
/// destructors), and without a marker the only safe assumption about the OS
/// temp directory is "not mine".
pub const TEMP_FILE_PREFIX: &str = "tgxmb-";

/// Canonicalized OS temp root, resolved once: [`is_own_temp_file`] only needs
/// to canonicalize the candidate parent directory rather than hitting the VFS
/// for `std::env::temp_dir()` on every call.
static CANONICAL_TEMP_ROOT: std::sync::LazyLock<Option<std::path::PathBuf>> =
    std::sync::LazyLock::new(|| std::env::temp_dir().canonicalize().ok());

/// True when `path` is a file inside a temp directory this project created: the
/// directory's name carries [`TEMP_FILE_PREFIX`] and it sits directly under the
/// OS temp directory (`tempfile`'s default location). The prefix lives on the
/// directory, not the file, so checking the file name is not enough; requiring
/// the parent to be the temp root stops an upstream-supplied bare path that
/// merely contains a `tgxmb-` component from passing.
pub fn is_own_temp_file(path: &std::path::Path) -> bool {
    let Some(root) = CANONICAL_TEMP_ROOT.as_deref() else {
        return false;
    };
    let Some(dir) = path.parent().and_then(|dir| dir.canonicalize().ok()) else {
        return false;
    };
    dir.parent() == Some(root)
        && dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(TEMP_FILE_PREFIX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_own_temp_file_accepts_only_prefixed_direct_temp_children() {
        let own_dir = tempfile::Builder::new()
            .prefix(TEMP_FILE_PREFIX)
            .tempdir()
            .unwrap();
        let own_file = own_dir.path().join("media.mp4");
        assert!(is_own_temp_file(&own_file));

        let other_dir = tempfile::tempdir().unwrap();
        let other_file = other_dir.path().join("media.mp4");
        assert!(!is_own_temp_file(&other_file));

        let nested = other_dir.path().join(format!("{TEMP_FILE_PREFIX}nested"));
        std::fs::create_dir(&nested).unwrap();
        assert!(!is_own_temp_file(&nested.join("media.mp4")));

        assert!(!is_own_temp_file(std::path::Path::new(
            "https://pbs.twimg.com/media/1.jpg"
        )));
    }
}

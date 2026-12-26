//! Settings files in `%APPDATA%\Viewfinder`.

use std::path::PathBuf;

pub(crate) fn path(name: &str) -> Option<PathBuf> {
    // The real settings aren't for tests to read or change.
    let dir = std::env::var_os("APPDATA").filter(|_| !cfg!(test));
    dir.map(|d| PathBuf::from(d).join("Viewfinder").join(name))
}

pub(crate) fn read(name: &str) -> Option<String> {
    std::fs::read_to_string(path(name)?).ok()
}

pub(crate) fn write(name: &str, text: &str) -> bool {
    path(name).is_some_and(|path| write_at(&path, text))
}

/// Writes beside the file and swaps it in, so a crash mid-write can't leave half a file.
pub(crate) fn write_at(path: &std::path::Path, text: impl AsRef<[u8]>) -> bool {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    let part = part(path);
    let done = std::fs::write(&part, text).is_ok() && std::fs::rename(&part, path).is_ok();
    if !done {
        std::fs::remove_file(&part).ok();
    }
    done
}

/// Where a file is written before it's swapped in.
pub(crate) fn part(path: &std::path::Path) -> PathBuf {
    path.with_extension("part")
}

pub(crate) fn numbers(text: &str) -> impl Iterator<Item = (&str, f32)> {
    text.lines().filter_map(|line| {
        let (key, value) = line.split_once('=')?;
        let value: f32 = value.trim().parse().ok()?;
        value.is_finite().then_some((key.trim(), value))
    })
}

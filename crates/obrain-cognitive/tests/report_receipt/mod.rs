//! Shared receipt destination for the five historical cognitive benches.
//! Explicit CI directories are exclusively written; the historical default is
//! retained for scripts which consume the files from /tmp.
use std::{
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

const REPORT_DIR: &str = "OBRAIN_TEST_REPORT_DIR";

pub fn path_in(dir: Option<&OsStr>, name: &str) -> io::Result<PathBuf> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid report name",
        ));
    }
    let dir = match dir {
        Some(dir) if dir.is_empty() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty OBRAIN_TEST_REPORT_DIR",
            ));
        }
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from("/tmp"),
    };
    Ok(dir.join(name))
}

pub fn write_in(
    dir: Option<&OsStr>,
    name: &str,
    report: &serde_json::Value,
) -> io::Result<PathBuf> {
    let path = path_in(dir, name)?;
    let bytes = serde_json::to_string_pretty(report).map_err(io::Error::other)?;
    if dir.is_some() {
        // A job (and each profile) owns a newly allocated report directory.
        // Never overwrite an earlier receipt and pretend it is fresh.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.write_all(bytes.as_bytes())?;
        drop(file);
    } else {
        // Preserve the historical local bench behaviour exactly.
        fs::write(&path, bytes.as_bytes())?;
    }
    if fs::read(&path)?.as_slice() != bytes.as_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "report readback differs",
        ));
    }
    Ok(path)
}

pub fn write_report(name: &str, report: &serde_json::Value) -> PathBuf {
    let dir = env::var_os(REPORT_DIR);
    write_in(dir.as_deref(), name, report)
        .unwrap_or_else(|e| panic!("write {name}: {e}; report directory {dir:?}"))
}

use std::{env, fs, io, os::unix::fs::DirBuilderExt, path::PathBuf};

fn home() -> PathBuf {
    env::var_os("HOME").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

fn tgk_home() -> Option<PathBuf> {
    env::var_os("TGK_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn state_dir() -> PathBuf {
    if let Some(h) = tgk_home() {
        return h;
    }
    if cfg!(target_os = "macos") {
        return home().join("Library/Application Support/tgk");
    }
    env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(|| home().join(".local/state"), PathBuf::from)
        .join("tgk")
}

pub fn db_path() -> PathBuf {
    state_dir().join("state.db")
}

pub fn socket_path() -> PathBuf {
    if tgk_home().is_none()
        && cfg!(target_os = "linux")
        && let Some(rt) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty())
    {
        return PathBuf::from(rt).join("tgk/tgk.sock");
    }
    state_dir().join("tgk.sock")
}
pub fn ensure_private_dir(dir: &std::path::Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

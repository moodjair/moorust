//! The clipboard the desktop's applications share: a file in the runtime directory.

use std::path::PathBuf;

const LIMIT: usize = 1 << 20;

fn path() -> PathBuf {
    PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run".into())).join("desk-clipboard")
}

pub fn copy(text: &str) {
    if !text.is_empty() && text.len() <= LIMIT {
        let _ = std::fs::write(path(), text);
    }
}

pub fn paste() -> String {
    std::fs::read_to_string(path()).unwrap_or_default()
}

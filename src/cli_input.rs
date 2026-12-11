use std::{
    fs::File,
    io::{self, IsTerminal, Read},
    path::Path,
};

use anyhow::{Context, Result, ensure};

fn bounded(reader: impl Read, limit: usize, label: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read {label}"))?;
    ensure!(bytes.len() <= limit, "{label} exceeds {limit} bytes");
    Ok(bytes)
}

fn stdin(limit: usize, label: &str) -> Result<Vec<u8>> {
    let stdin = io::stdin();
    ensure!(
        !stdin.is_terminal(),
        "reading {label} from stdin requires a pipe or input redirection"
    );
    bounded(stdin.lock(), limit, label)
}

pub(crate) fn file_or_stdin(path: &Path, limit: usize, label: &str) -> Result<Vec<u8>> {
    if path.as_os_str() == "-" {
        stdin(limit, label)
    } else {
        bounded(
            File::open(path).with_context(|| format!("could not open {label}"))?,
            limit,
            label,
        )
    }
}

pub(crate) fn text_or_stdin(text: String, limit: usize, label: &str) -> Result<String> {
    if text == "-" {
        String::from_utf8(stdin(limit, label)?)
            .with_context(|| format!("{label} stdin must be valid UTF-8"))
    } else {
        ensure!(text.len() <= limit, "{label} exceeds {limit} bytes");
        Ok(text)
    }
}

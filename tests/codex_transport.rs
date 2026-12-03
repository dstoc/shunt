// The same test executable is the trusted command for the real executor.
#[path = "fixtures/codex_transport/stdio.rs"]
mod codex_stdio;

use anyhow::{Context, Result, ensure};
use codex_stdio::{Outcome, Status};
use shunt::protocol::Launch;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};
use tokio::sync::oneshot;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codex_transport")
        .join(name)
}

async fn drive(case: &str, ready: &Path) -> Result<u8> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 64 * 1024, "launch size");
    let launch: Launch = serde_json::from_slice(&bytes)?;
    ensure!(
        launch.model == "local-command" && launch.effort == "fixed",
        "unexpected assignment"
    );
    ensure!(
        std::env::current_dir()? != launch.repository.path
            && std::fs::read("sentinel.txt")? == b"committed fixture\n",
        "unexpected checkout"
    );
    let mut peer = tokio::process::Command::new("/usr/bin/python3");
    peer.env_clear().arg("-I").arg(fixture("peer.py")).arg(case);
    if case == "early-assertion" {
        peer.arg(ready);
    }
    let (send, interrupt) = oneshot::channel();
    if case == "interrupted" {
        let _ = send.send(());
    }
    let prompt = format!("{}\n\n{}", launch.guidance, launch.task);
    let outcome =
        codex_stdio::exchange(peer, "fixture-model", "medium", &prompt, interrupt).await?;
    let (message, code) = match outcome {
        Outcome::Unsupported => ("unsupported model/effort", 2),
        Outcome::Terminal {
            status,
            usage,
            diagnostic,
        } => {
            if let Some(usage) = usage {
                let report = PathBuf::from(
                    std::env::var_os("SHUNT_USAGE_FILE").context("usage capture path")?,
                );
                let mut tmp =
                    tempfile::NamedTempFile::new_in(report.parent().context("usage directory")?)?;
                tmp.write_all(&serde_json::to_vec(&usage)?)?;
                tmp.persist_noclobber(report)?;
            }
            if let Some(message) = diagnostic {
                eprintln!("fixture diagnostic: {message}");
            }
            match status {
                Status::Completed => ("completed", 0),
                Status::Failed => ("failed", 1),
                Status::Interrupted => ("interrupted", 130),
            }
        }
    };
    println!("fixture: {message}");
    Ok(code)
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_some_and(|a| a == "--fixture-command") {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(drive(args[2].to_str().unwrap(), Path::new(&args[3])));
        return match result {
            Ok(code) => ExitCode::from(code),
            Err(e) => {
                eprintln!("fixture: transport failure ({e})");
                ExitCode::from(70)
            }
        };
    }
    let ok = std::process::Command::new("/usr/bin/python3")
        .env_clear()
        .arg("-I")
        .arg(fixture("rehearse.py"))
        .arg(env!("CARGO_BIN_EXE_shunt"))
        .arg(std::env::current_exe().unwrap())
        .status()
        .unwrap()
        .success();
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

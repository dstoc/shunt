// The same test executable is the trusted command for the real executor.
#[path = "fixtures/codex_transport/stdio.rs"]
mod codex_stdio;

use anyhow::{Context, Result, ensure};
use codex_stdio::{Outcome, Status};
use serde_json::Value;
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

async fn drive(case: &str, ready: &Path, issue: &str) -> Result<u8> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 64 * 1024, "launch size");
    let input: Value = serde_json::from_slice(&bytes)?;
    let launch = &input["launch"];
    ensure!(
        launch["model"] == "local-command" && launch["effort"] == "fixed",
        "unexpected assignment"
    );
    ensure!(
        std::env::current_dir()?
            != Path::new(
                launch["repositories"][0]["repository"]["path"]
                    .as_str()
                    .context("repository path")?
            )
            && std::fs::read("source/sentinel.txt")? == b"committed fixture\n",
        "unexpected checkout"
    );
    let agent = |args: &[&str]| -> Result<Value> {
        let output = std::process::Command::new(
            std::env::var_os("SHUNT_AGENT_CLI").context("agent executable")?,
        )
        .arg("issue")
        .args(args)
        .output()?;
        ensure!(output.status.success(), "fixture agent command failed");
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let queue = agent(&["queue"])?;
    let candidate = queue
        .as_array()
        .context("issue queue")?
        .iter()
        .find(|candidate| candidate["issue"] == issue)
        .context("fixture issue missing from queue")?;
    let claim = agent(&["claim", "--candidate", &candidate.to_string()])?;
    ensure!(claim.is_string(), "missing claim receipt");
    let tmp = ready.with_extension("tmp");
    std::fs::write(&tmp, std::env::var("SHUNT_AGENT_RUN")?)?;
    std::fs::rename(&tmp, ready.with_extension("agent"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let go = ready.with_extension("go");
    while !go.exists() {
        ensure!(
            std::time::Instant::now() < deadline,
            "fixture start deadline"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut peer = tokio::process::Command::new("/usr/bin/python3");
    peer.env_clear().arg("-I").arg(fixture("peer.py")).arg(case);
    if case == "early-assertion" {
        peer.arg(ready);
    }
    let (send, interrupt) = oneshot::channel();
    if case == "interrupted" {
        let _ = send.send(());
    }
    let instructions = input["context"]["instructions"]
        .as_str()
        .context("fixture instructions")?;
    let prompt = format!("{instructions}\n\nNo-op protocol rehearsal.");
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
            .block_on(drive(
                args[2].to_str().unwrap(),
                Path::new(&args[3]),
                args[4].to_str().unwrap(),
            ));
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

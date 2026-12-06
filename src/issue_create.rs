use std::io::{self, IsTerminal, Read};

use anyhow::{Context, Result, ensure};
use shunt::protocol::ISSUE_DESCRIPTION_LIMIT;

pub(crate) fn description(input: Option<String>) -> Result<Option<String>> {
    let Some(mut value) = input else {
        return Ok(None);
    };
    if value == "-" {
        let stdin = io::stdin();
        ensure!(
            !stdin.is_terminal(),
            "--description - requires piped or redirected stdin"
        );
        let mut bytes = Vec::new();
        stdin
            .lock()
            .take((ISSUE_DESCRIPTION_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .context("read issue description")?;
        check_size(bytes.len())?;
        value = String::from_utf8(bytes).context("issue description must be UTF-8")?;
    } else {
        check_size(value.len())?;
    }
    Ok(Some(value))
}

fn check_size(bytes: usize) -> Result<()> {
    ensure!(
        bytes <= ISSUE_DESCRIPTION_LIMIT,
        "issue description exceeds {ISSUE_DESCRIPTION_LIMIT} bytes"
    );
    Ok(())
}

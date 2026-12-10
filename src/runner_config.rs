//! Local runner configuration. Only the declaration, not commands or credentials,
//! is sent to the deployment.
use crate::{
    executor::{CommandConfig, ExecutorConfig},
    runner_registration,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use shunt::runner_declaration::{Declaration, Group, Pair, PickupScope};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    server: Server,
    runner: Runner,
    profiles: BTreeMap<String, Profile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Server {
    url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Runner {
    key_file: PathBuf,
    slots: u16,
    workspace_parent: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    slots: u16,
    harness: String,
    enabled_agents: Vec<String>,
    models: Vec<Model>,
    executor: Option<Vec<String>>,
    command: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Model {
    model: String,
    effort: String,
}

pub(crate) struct Config {
    pub(crate) url: String,
    pub(crate) key: String,
    pub(crate) declaration: Declaration,
    pub(crate) profiles: BTreeMap<String, ExecutorConfig>,
}

fn argv(value: Vec<String>, label: &str) -> Result<Vec<OsString>> {
    ensure!(
        value
            .first()
            .is_some_and(|path| Path::new(path).is_absolute())
            && value.iter().all(|arg| !arg.contains('\0')),
        "{label} requires an absolute executable path and arguments without NUL"
    );
    Ok(value.into_iter().map(Into::into).collect())
}

fn workspace_parent(config: &Path, configured: &Path, home: Option<&Path>) -> Result<PathBuf> {
    ensure!(
        !configured.as_os_str().is_empty(),
        "runner workspace_parent is empty"
    );
    let path = if let Ok(relative) = configured.strip_prefix("~") {
        home.filter(|path| path.is_absolute())
            .context("runner workspace_parent starts with ~ but HOME is not an absolute path")?
            .join(relative)
    } else if configured.is_absolute() {
        configured.to_owned()
    } else {
        config
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(configured)
    };
    ensure!(
        !path.as_os_str().as_encoded_bytes().contains(&0),
        "runner workspace_parent contains NUL"
    );
    // The executor may see a different filesystem. Resolve the path without
    // probing it here; the executor checks it when creating the run workspace.
    std::path::absolute(path).context("resolve runner workspace_parent path")
}

fn parse(path: &Path, input: &str) -> Result<Config> {
    let config: FileConfig = toml::from_str(input).map_err(|error| {
        // The TOML source could contain an accidentally pasted credential.
        // Do not render diagnostics that include the source text.
        let line = error.span().map_or(1, |span| {
            input.as_bytes()[..span.start.min(input.len())]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count()
                + 1
        });
        anyhow::anyhow!("invalid runner TOML configuration at line {line}")
    })?;
    let home = std::env::var_os("HOME");
    let workspace_parent = config
        .runner
        .workspace_parent
        .as_deref()
        .map(|value| workspace_parent(path, value, home.as_deref().map(Path::new)))
        .transpose()?;
    let mut groups = Vec::with_capacity(config.profiles.len());
    let mut profiles = BTreeMap::new();
    for (name, profile) in config.profiles {
        let scopes = profile
            .enabled_agents
            .iter()
            .map(|scope| scope.parse::<PickupScope>().map_err(anyhow::Error::msg))
            .collect::<Result<_>>()?;
        let pairs = profile
            .models
            .into_iter()
            .map(|m| Pair {
                model: m.model,
                effort: m.effort,
                harness: profile.harness.clone(),
            })
            .collect();
        groups.push(Group::profile(name.clone(), profile.slots, pairs, scopes));
        let command = CommandConfig {
            command: argv(profile.command, "profile command")?,
        };
        let wrapper = profile
            .executor
            .map(|value| argv(value, "profile executor"))
            .transpose()?;
        let executor = ExecutorConfig {
            command,
            wrapper,
            workspace_parent: workspace_parent.clone(),
        };
        executor.validate()?;
        profiles.insert(name, executor);
    }
    let declaration = Declaration::profiles(config.runner.slots, groups)
        .map_err(|error| anyhow::anyhow!("invalid runner profile declaration: {error:?}"))?;
    ensure!(
        serde_json::to_vec(&declaration)?.len() <= 4096,
        "runner declaration exceeds 4 KiB"
    );
    // Validate every profile and the content bounds before reading the key.
    ensure!(
        !config.runner.key_file.as_os_str().is_empty(),
        "runner key path is empty"
    );
    let url = crate::client::canonical_origin(&config.server.url)?;
    let key_path = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(config.runner.key_file);
    let key = runner_registration::read_registered_key(&key_path)?;
    Ok(Config {
        url,
        key,
        declaration,
        profiles,
    })
}

pub(crate) fn read(path: &Path) -> Result<Config> {
    let mut input = Vec::new();
    File::open(path)
        .context("open runner TOML configuration")?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut input)?;
    ensure!(
        input.len() <= MAX_BYTES,
        "runner TOML configuration exceeds 64 KiB"
    );
    parse(
        path,
        std::str::from_utf8(&input).context("runner TOML configuration must be UTF-8")?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    const CONFIG: &str = r#"
[server]
url = "http://127.0.0.1:3000"
[runner]
key_file = "runner.key"
slots = 2
[profiles.fixture]
slots = 1
harness = "local-command"
enabled_agents = ["work/default"]
models = [{ model = "local-command", effort = "fixed" }]
executor = ["/bin/env", "test=one argument", "/container/shunt", "execute", "--"]
command = ["/bin/echo", "read stdin"]
"#;

    #[test]
    fn reads_a_private_key_relative_to_config_and_keeps_argv_local() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.toml");
        let key = format!("sk-shn-{}", "ef".repeat(32));
        writeln!(
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.path().join("runner.key"))
                .unwrap(),
            "{key}"
        )
        .unwrap();
        let config = parse(&path, CONFIG).unwrap();
        assert_eq!(config.key, key);
        assert_eq!(config.url, "http://127.0.0.1:3000");
        assert_eq!(config.declaration.total_slots(), 2);
        assert_eq!(config.profiles["fixture"].command.command[1], "read stdin");
        assert_eq!(
            config.profiles["fixture"].wrapper.as_ref().unwrap()[1],
            "test=one argument"
        );
        let wire = serde_json::to_string(&config.declaration).unwrap();
        for local_only in [&key[..], "test=one argument", "read stdin", "runner.key"] {
            assert!(!wire.contains(local_only));
        }
    }

    #[test]
    fn workspace_parent_resolves_home_and_config_relative_paths() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("runner.toml");
        let parent = root.path().join("run workspaces");
        assert!(!parent.exists());
        for path in [
            &parent,
            Path::new("run workspaces"),
            Path::new("~/run workspaces"),
        ] {
            assert_eq!(
                workspace_parent(&config, path, Some(root.path())).unwrap(),
                parent
            );
        }
        assert!(workspace_parent(&config, Path::new("~/run workspaces"), None).is_err());
        assert_eq!(
            workspace_parent(Path::new("configs/runner.toml"), Path::new("missing"), None).unwrap(),
            std::env::current_dir().unwrap().join("configs/missing")
        );
        assert!(workspace_parent(&config, Path::new(""), Some(root.path())).is_err());
        assert!(workspace_parent(&config, Path::new("bad\0path"), None).is_err());
        assert!(
            workspace_parent(
                &config,
                Path::new("~/workspace"),
                Some(Path::new("/bad\0home"))
            )
            .is_err()
        );
        std::fs::write(&config, "not a directory").unwrap();
        assert_eq!(
            workspace_parent(&config, &config, Some(root.path())).unwrap(),
            config
        );
    }

    #[test]
    fn oversized_encoded_argv_is_rejected_before_loading_the_key() {
        let root = tempfile::tempdir().unwrap();
        let config = CONFIG.replace("read stdin", &"z".repeat(12_000));
        assert!(config.len() < MAX_BYTES);
        let error = parse(&root.path().join("runner.toml"), &config)
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, "encoded executor configuration exceeds 32 KiB");
    }

    #[test]
    fn reports_malformed_or_unknown_config_without_echoing_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.toml");
        let secret = "fixture-accidentally-pasted-secret";
        let invalid = format!("{CONFIG}unexpected = {secret:?}\n");
        let error = parse(&path, &invalid).err().unwrap().to_string();
        assert!(error.contains("invalid runner TOML configuration at line"));
        assert!(!error.contains(secret));
    }
}

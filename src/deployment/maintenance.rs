//! A deployment backup is one inventory, not a set of attachable snapshots.
use super::{Boundary, DB, INSTANCES, Registry};
use crate::backup;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, fs::File, io::Read, path::Path};
use uuid::Uuid;

const MANIFEST: &str = "manifest.json";
const MANIFEST_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Fingerprint {
    bytes: u64,
    sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    deployment: Uuid,
    registry: Fingerprint,
    instances: BTreeMap<Uuid, Fingerprint>,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct Report {
    deployment: Uuid,
    instances: BTreeMap<String, backup::Report>,
}

fn copy(input: &Path, output: &Path) -> Result<Fingerprint> {
    super::require_clean(input)?;
    let mut source = backup::regular(input)?;
    let mut target = backup::private_file(output)?;
    std::io::copy(&mut source, &mut target)?;
    target.sync_all()?;
    let (bytes, sha256) = backup::fingerprint(backup::regular(output)?)?;
    Ok(Fingerprint { bytes, sha256 })
}

fn file(root: &Path, id: Uuid) -> std::path::PathBuf {
    root.join(INSTANCES).join(format!("{id}.sqlite3"))
}

fn validate(
    registry: &Registry,
    manifest: &Manifest,
    reference: &rusqlite::Connection,
) -> Result<Report> {
    ensure!(
        registry.deployment_id()? == manifest.deployment,
        "deployment identity mismatch"
    );
    let inventory = registry.instances()?;
    ensure!(
        manifest.instances.len() == inventory.len()
            && inventory
                .iter()
                .all(|instance| manifest.instances.contains_key(&instance.file_id)),
        "backup inventory does not match registry"
    );
    let mut instances = BTreeMap::new();
    let registry_path = registry.database_path();
    for instance in inventory {
        let path = registry.instance_file(&instance);
        let db = Registry::database(&path)?;
        Boundary {
            registry: &registry_path,
            deployment: manifest.deployment,
            instance: &instance,
        }
        .attach(&db)?;
        instances.insert(instance.id.to_string(), backup::validate(&db, reference)?);
    }
    Ok(Report {
        deployment: manifest.deployment,
        instances,
    })
}

pub(super) fn backup(source: &Path, target: &Path, seed_id: &str) -> Result<Report> {
    let source = backup::path(source)?;
    let target = backup::path(target)?;
    ensure!(
        !target.starts_with(&source),
        "backup destination overlaps deployment"
    );
    let registry = Registry::open_offline(&source, seed_id)?;
    let staging = backup::stage(&target)?;
    super::create_private_directory(&staging.path().join(INSTANCES))?;
    let mut instances = BTreeMap::new();
    for instance in registry.instances()? {
        let hash = copy(
            &registry.instance_file(&instance),
            &file(staging.path(), instance.file_id),
        )?;
        instances.insert(instance.file_id, hash);
    }
    let manifest = Manifest {
        format: 1,
        deployment: registry.deployment_id()?,
        registry: copy(&registry.database_path(), &staging.path().join(DB))?,
        instances,
    };
    let data = serde_json::to_vec(&manifest)?;
    ensure!(
        data.len() <= MANIFEST_LIMIT,
        "oversized deployment manifest"
    );
    let mut output = backup::private_file(&staging.path().join(MANIFEST))?;
    std::io::Write::write_all(&mut output, &data)?;
    output.sync_all()?;
    let staged = Registry::open_offline(staging.path(), seed_id)?;
    let report = validate(&staged, &manifest, &crate::store::schema_reference()?)?;
    drop(staged);
    fs::remove_file(staging.path().join(super::LOCK))?;
    File::open(staging.path().join(INSTANCES))?.sync_all()?;
    backup::publish(staging, &target)?;
    Ok(report)
}

fn copy_bundle(source: &Path, staged: &Path) -> Result<Manifest> {
    let mut data = Vec::new();
    backup::regular(&source.join(MANIFEST))?
        .take((MANIFEST_LIMIT + 1) as u64)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() <= MANIFEST_LIMIT,
        "oversized deployment manifest"
    );
    let m: Manifest = serde_json::from_slice(&data)?;
    ensure!(m.format == 1, "unknown deployment bundle format");
    super::directory(&source.join(INSTANCES))?;
    ensure!(
        fs::read_dir(source)?.count() == 3
            && fs::read_dir(source.join(INSTANCES))?.count() == m.instances.len(),
        "unexpected deployment bundle contents"
    );
    ensure!(
        copy(&source.join(DB), &staged.join(DB))? == m.registry,
        "registry fingerprint mismatch"
    );
    super::create_private_directory(&staged.join(INSTANCES))?;
    for (id, hash) in &m.instances {
        ensure!(
            copy(&file(source, *id), &file(staged, *id))? == *hash,
            "instance fingerprint mismatch"
        );
    }
    Ok(m)
}

pub(super) fn verify(bundle: &Path, seed_id: &str) -> Result<Report> {
    let scratch = super::private_tempdir()?;
    let manifest = copy_bundle(&backup::path(bundle)?, scratch.path())?;
    let registry = Registry::open_offline(scratch.path(), seed_id)?;
    validate(&registry, &manifest, &crate::store::schema_reference()?)
}

pub(super) fn restore(bundle: &Path, target: &Path, seed_id: &str) -> Result<Report> {
    let bundle = backup::path(bundle)?;
    let target = backup::path(target)?;
    ensure!(
        !target.starts_with(&bundle),
        "restore destination overlaps bundle"
    );
    let staging = backup::stage(&target)?;
    let manifest = copy_bundle(&bundle, staging.path())?;
    let registry = Registry::open_offline(staging.path(), seed_id)?;
    let reference = crate::store::schema_reference()?;
    let original = validate(&registry, &manifest, &reference)?;
    let mut instances = BTreeMap::new();
    let inventory = registry.instances()?;
    for instance in &inventory {
        let verified = original
            .instances
            .get(instance.id.as_str())
            .context("missing verified instance")?;
        let image = registry.instance_file(instance);
        let duplicate = backup::validate(&backup::readonly(&image)?, &reference)?;
        ensure!(duplicate == *verified, "snapshot changed after validation");
        let restored = backup::prepare_restore(&image, &reference, duplicate)?;
        instances.insert(instance.id.to_string(), restored);
    }
    let tx = registry.db.unchecked_transaction()?;
    tx.execute("DELETE FROM deployment_runner_backoff", [])?;
    tx.execute(
        "UPDATE deployment_meta SET restore_epoch=? WHERE singleton=1",
        [Uuid::new_v4().to_string()],
    )?;
    tx.commit()?;
    validate(&registry, &manifest, &reference)?;
    File::open(registry.database_path())?.sync_all()?;
    let report = Report {
        deployment: manifest.deployment,
        instances,
    };
    let mut output = backup::private_file(&staging.path().join("restore-manifest.json"))?;
    serde_json::to_writer(&mut output, &report)?;
    output.sync_all()?;
    drop(registry);
    File::open(staging.path().join(INSTANCES))?.sync_all()?;
    backup::publish(staging, &target)?;
    Ok(report)
}

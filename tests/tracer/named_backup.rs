//! Audit corrupted deployment bundles without weakening checksum or startup checks.
use super::deployment::{NamedInstance, maintenance, serve_command, success};
use super::*;
use anyhow::Result;

pub(super) struct Snapshot {
    bundle: PathBuf,
    image: PathBuf,
    source: PathBuf,
    original_image: Vec<u8>,
    original_manifest: Value,
}

impl Snapshot {
    pub(super) fn new(root: &Path, instance: &NamedInstance) -> Result<Self> {
        let bundle = root.join("bundle");
        let source = instance.database();
        let image = bundle.join("instances").join(source.file_name().unwrap());
        success(&mut instance.backup(&bundle));
        let original_image = fs::read(&image)?;
        assert_eq!(original_image, fs::read(&source)?);
        let original_manifest = serde_json::from_slice(&fs::read(bundle.join("manifest.json"))?)?;
        Ok(Self {
            bundle,
            image,
            source,
            original_image,
            original_manifest,
        })
    }

    fn change_with(&self, sql: &str, parameters: impl rusqlite::Params) -> Result<()> {
        self.change_image(
            |db| {
                assert_eq!(db.execute(sql, parameters)?, 1);
                Ok(())
            },
            false,
        )
    }

    fn change_image(
        &self,
        edit: impl FnOnce(&Connection) -> Result<()>,
        allow_broken_references: bool,
    ) -> Result<()> {
        fs::write(&self.image, &self.original_image)?;
        {
            let db = Connection::open(&self.image)?;
            edit(&db)?;
            let integrity: String = db.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
            assert_eq!(integrity, "ok");
            if !allow_broken_references {
                assert!(
                    db.prepare("PRAGMA foreign_key_check")?
                        .query([])?
                        .next()?
                        .is_none()
                );
            }
        }
        let bytes = fs::read(&self.image)?;
        let mut manifest = self.original_manifest.clone();
        let id = self.image.file_stem().unwrap().to_str().unwrap();
        manifest["instances"][id]["bytes"] = json!(bytes.len());
        manifest["instances"][id]["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &bytes
        )));
        fs::write(
            self.bundle.join("manifest.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        Ok(())
    }

    pub(super) fn reject_with(
        &self,
        sql: &str,
        parameters: impl rusqlite::Params,
        error: &str,
        destination: &Path,
    ) -> Result<()> {
        self.change_with(sql, parameters)?;
        self.require_offline_rejection(sql, error, destination)
    }

    pub(super) fn reject_corruption(
        &self,
        case: &str,
        edit: impl FnOnce(&Connection) -> Result<()>,
        allow_broken_references: bool,
        error: &str,
        destination: &Path,
    ) -> Result<()> {
        self.change_image(edit, allow_broken_references)?;
        self.require_offline_rejection(case, error, destination)
    }

    fn require_offline_rejection(&self, case: &str, error: &str, destination: &Path) -> Result<()> {
        let manifest = self.bundle.join("manifest.json");
        let before = fs::read(&self.image)?;
        let manifest_before = fs::read(&manifest)?;
        let verify = maintenance("verify").arg(&self.bundle).output()?;
        let restore = maintenance("restore")
            .arg(&self.bundle)
            .arg(destination)
            .output()?;
        for (verb, result) in [("verify", verify), ("restore", restore)] {
            assert!(
                !result.status.success() && result.stdout.is_empty(),
                "{verb} for {case}: {result:?}"
            );
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(stderr.contains(error), "{verb} for {case}: {stderr}");
        }
        assert!(!destination.exists());
        assert_eq!(fs::read(&self.image)?, before);
        assert_eq!(fs::read(manifest)?, manifest_before);
        assert_eq!(fs::read(&self.source)?, self.original_image);
        Ok(())
    }

    pub(super) fn require_startup_rejection(
        &self,
        root: &Path,
        restored: &Path,
        error: &str,
    ) -> Result<()> {
        fs::copy(&self.image, restored)?;
        let before = fs::read(restored)?;
        let result = serve_command(root, "127.0.0.1:0").output()?;
        assert!(!result.status.success() && result.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(error), "{stderr}");
        assert_eq!(fs::read(restored)?, before);
        Ok(())
    }

    pub(super) fn verify_and_restore(&self, destination: &Path) -> PathBuf {
        let verification = success(maintenance("verify").arg(&self.bundle));
        assert!(verification["instances"]["work"]["schema"].is_number());
        let receipt = success(maintenance("restore").arg(&self.bundle).arg(destination));
        assert!(receipt["instances"]["work"]["restore"]["restore_id"].is_string());
        destination
            .join("instances")
            .join(self.image.file_name().unwrap())
    }
}

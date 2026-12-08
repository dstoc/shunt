//! Operator-owned files and deployment inventory for local Shunt hosting.
//!
//! The registry's durable IDs name instance database files. Request input
//! is never interpreted as a filename. Every daemon/maintenance operation
//! holds the same deployment lock, separately from SQLite's journal locks.
use std::{
    fmt, fs,
    fs::{File, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use rustix::{
    fs::{FlockOperation, OFlags, flock},
    io::Errno,
};
use uuid::Uuid;

mod maintenance;
pub(crate) use maintenance::Report as MaintenanceReport;
mod member_keys;
pub(crate) mod runner;

const LOCK: &str = ".shunt.lock";
pub(crate) const DB: &str = "registry.sqlite3";
pub(crate) const EXPECT_RUN_INSTANCE: &str = "shunt-expect-instance";
pub(crate) const INSTANCES_PATH: &str = "/v1/instances";
const INSTANCES: &str = "instances";
const SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct Id(String);

impl FromStr for Id {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        ensure!(
            (1..=64).contains(&input.len())
                && input.as_bytes()[0].is_ascii_alphanumeric()
                && input
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "identifier must contain 1–64 lowercase ASCII letters, digits or hyphens"
        );
        Ok(Self(input.to_owned()))
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Id {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Deployment account IDs can be used as member IDs in any instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UserId(Id);

impl FromStr for UserId {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let id = raw.parse::<Id>()?;
        ensure!(
            !matches!(raw, "user" | "server" | "tracer") && Uuid::parse_str(raw).is_err(),
            "reserved deployment user ID"
        );
        Ok(Self(id))
    }
}

impl fmt::Display for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl UserId {
    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Instance {
    pub(crate) id: Id,
    pub(crate) file_id: Uuid,
    pub(crate) owner: UserId,
}

impl Instance {
    fn parse(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String, String)> {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    }

    fn from_row((id, file_id, owner): (String, String, String)) -> Result<Self> {
        let uuid = Uuid::parse_str(&file_id).context("invalid deployment file ID")?;
        ensure!(
            uuid.to_string() == file_id,
            "noncanonical deployment file ID"
        );
        Ok(Self {
            id: id.parse()?,
            file_id: uuid,
            owner: owner.parse()?,
        })
    }
}

pub(crate) struct Registry {
    root: PathBuf,
    db: Connection,
    _lock: File,
}

fn regular_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_file(),
        "deployment file is not a regular file"
    );
    ensure!(
        metadata.permissions().mode() & 0o777 == 0o600,
        "deployment data files must have mode 0600"
    );
    Ok(())
}

fn require_clean(path: &Path) -> Result<()> {
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut companion = path.as_os_str().to_owned();
        companion.push(suffix);
        match fs::symlink_metadata(companion) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
            // A crash can leave a zero-byte rollback journal, which SQLite
            // need not remove on a later read-only restart. It holds no pages.
            Ok(metadata)
                if suffix == "-journal"
                    && metadata.file_type().is_file()
                    && metadata.len() == 0 => {}
            Ok(_) => anyhow::bail!("database sidecar present; cleanly stop the deployment"),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn directory(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.file_type().is_dir(),
        "deployment directory is not a directory"
    );
    Ok(())
}

fn private_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_dir(),
        "deployment directory is not a directory"
    );
    ensure!(
        metadata.permissions().mode() & 0o777 == 0o700,
        "deployment directories must have mode 0700"
    );
    Ok(())
}

fn create_private_directory(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

fn private_tempdir() -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

impl Registry {
    fn lock(root: &Path) -> Result<File> {
        private_directory(root)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(root.join(LOCK))
            .context("open deployment lock")?;
        let metadata = lock.metadata()?;
        ensure!(metadata.is_file(), "deployment lock is not a file");
        ensure!(
            metadata.permissions().mode() & 0o777 == 0o600,
            "deployment lock must have mode 0600"
        );
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(lock),
            Err(Errno::WOULDBLOCK) => anyhow::bail!("Shunt deployment is in use"),
            Err(error) => Err(error).context("lock Shunt deployment"),
        }
    }

    fn database(path: &Path) -> Result<Connection> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        configure_journal(&db, "main")?;
        Ok(db)
    }

    #[cfg(test)]
    pub(crate) fn initialize(
        root: &Path,
        seed_id: &str,
        first_user: &UserId,
        locator: &[u8],
    ) -> Result<Self> {
        Self::initialize_with(root, seed_id, first_user, locator, |_| Ok(()))
    }

    fn initialize_with(
        root: &Path,
        seed_id: &str,
        first_user: &UserId,
        locator: &[u8],
        provision: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<Self> {
        let lock = Self::lock(root)?;
        // Publish the initialized database only after the file is durable.
        let path = root.join(DB);
        match fs::symlink_metadata(&path) {
            Ok(_) => anyhow::bail!("deployment already initialized"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error).context("inspect deployment registry"),
        }
        let instances = root.join(INSTANCES);
        if let Err(error) = create_private_directory(&instances)
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error).context("create instance directory");
        }
        private_directory(&instances)?;
        let temp = tempfile::Builder::new()
            .prefix(".registry-")
            .tempfile_in(root)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        let mut db = Self::database(temp.path())?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("deployment.sql"))?;
        tx.execute(
            "INSERT INTO deployment_meta(singleton,deployment_id,seed_id) VALUES (1,?,?)",
            params![Uuid::new_v4().to_string(), seed_id],
        )?;
        insert_user(&tx, first_user, locator)?;
        tx.commit()?;
        let mut staged = Self {
            root: root.to_owned(),
            db,
            _lock: lock,
        };
        provision(&mut staged)?;
        let Self { db, _lock, .. } = staged;
        drop(db);
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&path)
            .context("publish deployment registry")?;
        File::open(root)?.sync_all()?;
        let db = Self::database(&path)?;
        Ok(Self {
            root: root.to_owned(),
            db,
            _lock,
        })
    }

    pub(crate) fn open(root: &Path, seed_id: &str) -> Result<Self> {
        Self::open_with(root, seed_id, false)
    }

    fn open_offline(root: &Path, seed_id: &str) -> Result<Self> {
        Self::open_with(root, seed_id, true)
    }

    fn open_with(root: &Path, seed_id: &str, clean: bool) -> Result<Self> {
        let lock = Self::lock(root)?;
        private_directory(&root.join(INSTANCES))?;
        let path = root.join(DB);
        regular_file(&path)?;
        if clean {
            require_clean(&path)?;
        }
        let db = Self::database(&path)?;
        let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            version == SCHEMA_VERSION,
            "unrecognized Shunt deployment schema"
        );
        let actual: String = db.query_row(
            "SELECT seed_id FROM deployment_meta WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        ensure!(actual == seed_id, "deployment uses a different Shunt seed");
        let registry = Self {
            root: root.to_owned(),
            db,
            _lock: lock,
        };
        registry.verify_inventory(clean)?;
        Ok(registry)
    }

    pub(crate) fn check_readiness(&self) -> rusqlite::Result<()> {
        self.db.query_row(
            "SELECT deployment_id FROM deployment_meta WHERE singleton=1",
            [],
            |_| Ok(()),
        )
    }

    pub(crate) fn database_path(&self) -> PathBuf {
        self.root.join(DB)
    }

    #[cfg(test)]
    pub(crate) fn first_locator(&self, id: &UserId) -> Result<Option<[u8; 32]>> {
        let locator: Option<Vec<u8>> = self.db.query_row(
            "SELECT locator FROM deployment_user_credentials WHERE user_id=? AND name='default' AND retired=0",
            [id.as_str()],
            |row| row.get(0),
        ).optional()?;
        locator
            .map(|raw| {
                raw.try_into()
                    .map_err(|_| anyhow::anyhow!("invalid deployment key locator"))
            })
            .transpose()
    }

    pub(crate) fn deployment_id(&self) -> Result<Uuid> {
        let id: String = self.db.query_row(
            "SELECT deployment_id FROM deployment_meta WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let uuid = Uuid::parse_str(&id).context("invalid deployment ID")?;
        ensure!(uuid.to_string() == id, "noncanonical deployment ID");
        Ok(uuid)
    }

    pub(crate) fn instances(&self) -> Result<Vec<Instance>> {
        let mut stmt = self
            .db
            .prepare("SELECT id,file_id,owner FROM deployment_instances ORDER BY id")?;
        let rows = stmt.query_map([], Instance::parse)?;
        rows.map(|row| Instance::from_row(row?)).collect()
    }

    pub(crate) fn accessible_instances(
        &mut self,
        keys: &crate::auth::Keys,
        bearer: &str,
    ) -> std::result::Result<Vec<String>, crate::store::Error> {
        // Read the active key and authorization in one registry snapshot.
        // Boundary::attach checks the membership projection against each
        // Store; membership changes update both copies in one transaction.
        let tx = self.db.transaction()?;
        let (user, _) = member_keys::direct(&tx, keys, bearer)?;
        let instances = tx
            .prepare(
                "SELECT i.id FROM deployment_instances i WHERE i.owner=?1 OR EXISTS(
                     SELECT 1 FROM deployment_memberships m
                     WHERE m.instance=i.id AND m.user_id=?1 AND m.active=1
                 ) ORDER BY i.id",
            )?
            .query_map([user], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        tx.commit()?;
        Ok(instances)
    }

    pub(crate) fn instance(&self, id: &Id) -> Result<Option<Instance>> {
        let row = self
            .db
            .query_row(
                "SELECT id,file_id,owner FROM deployment_instances WHERE id=?",
                [id.as_str()],
                Instance::parse,
            )
            .optional()?;
        row.map(Instance::from_row).transpose()
    }

    pub(crate) fn instance_file(&self, instance: &Instance) -> PathBuf {
        self.root
            .join(INSTANCES)
            .join(format!("{}.sqlite3", instance.file_id))
    }

    // The instance initializer runs with an absent local filename under the
    // deployment lock. An incomplete initialization never becomes routable.
    pub(crate) fn provision(
        &mut self,
        id: Id,
        owner: UserId,
        initialize: impl FnOnce(&Path, &Instance) -> Result<()>,
    ) -> Result<Instance> {
        ensure!(self.instance(&id)?.is_none(), "instance ID already in use");
        let known: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM deployment_users WHERE id=?)",
            [owner.as_str()],
            |row| row.get(0),
        )?;
        ensure!(known, "instance owner is not a deployment user");
        let instance = Instance {
            id,
            file_id: Uuid::new_v4(),
            owner,
        };
        let files = self.root.join(INSTANCES);
        let staging = tempfile::Builder::new()
            .prefix(".provision-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&files)?;
        let pending = staging.path().join("instance.sqlite3");
        initialize(&pending, &instance)?;
        // SQLite creates this inode in a private staging directory. Keep its
        // contents private after publishing the same inode via hard link.
        let staged = OpenOptions::new()
            .read(true)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&pending)?;
        ensure!(
            staged.metadata()?.is_file(),
            "staged instance database is not a regular file"
        );
        staged.set_permissions(fs::Permissions::from_mode(0o600))?;
        let db = Self::database(&pending)?;
        db.execute(
            "INSERT INTO deployment_instance_binding(singleton,deployment_id,file_id,instance_id,owner_id)
             VALUES(1,?,?,?,?)",
            params![self.deployment_id()?.to_string(), instance.file_id.to_string(), instance.id.as_str(), instance.owner.as_str()],
        )?;
        drop(db);
        staged.sync_all()?;
        let installed = self.instance_file(&instance);
        fs::hard_link(&pending, &installed).context("publish instance database")?;
        // If the process is stopped here, the unregistered file is never an
        // instance. Avoid deleting it after an ambiguous SQLite commit error.
        File::open(&files)?.sync_all()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO deployment_instances(id,file_id,owner) VALUES (?,?,?)",
            params![
                instance.id.as_str(),
                instance.file_id.to_string(),
                instance.owner.as_str()
            ],
        )?;
        tx.commit()?;
        Ok(instance)
    }

    fn verify_inventory(&self, clean: bool) -> Result<()> {
        let reference = Connection::open_in_memory()?;
        reference.execute_batch(include_str!("deployment.sql"))?;
        let objects = |db: &Connection| -> Result<Vec<(String, String, String)>> {
            Ok(db.prepare("SELECT type,name,sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type,name")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?)
        };
        ensure!(
            objects(&self.db)? == objects(&reference)?,
            "unrecognized deployment schema"
        );
        let integrity = self
            .db
            .prepare("PRAGMA integrity_check")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(integrity == ["ok"], "registry integrity check failed");
        let foreign_key_violation = self
            .db
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_some();
        ensure!(!foreign_key_violation, "inconsistent deployment registry");
        let mut users = self.db.prepare("SELECT id FROM deployment_users")?;
        let mut rows = users.query([])?;
        while let Some(row) = rows.next()? {
            row.get::<_, String>(0)?
                .parse::<UserId>()
                .context("invalid deployment user ID")?;
        }
        crate::store::runner_backoff::verify_registry(&self.db)?;
        crate::store::runner_activity::verify_deployment(&self.db)?;
        crate::store::member_keys::verify_deployment(&self.db)?;
        self.verify_runner_inventory()?;
        let deployment_id = self.deployment_id()?;
        for instance in self.instances()? {
            let path = self.instance_file(&instance);
            regular_file(&path)
                .context("registered instance database is missing or not a regular file")?;
            // Open read/write to allow SQLite to recover a hot journal.
            // Do not publish readiness until every recorded file is present.
            if clean {
                require_clean(&path)?;
            }
            let db = Self::database(&path)?;
            verify_binding(&db, deployment_id, &instance)?;
        }
        Ok(())
    }
}

fn insert_user(tx: &Transaction<'_>, id: &UserId, locator: &[u8]) -> Result<()> {
    tx.execute("INSERT INTO deployment_users(id) VALUES (?)", [id.as_str()])?;
    tx.execute(
        "INSERT INTO deployment_user_credentials(locator,user_id,name,generation,retired)
         VALUES (?,?,'default',1,0)",
        params![locator, id.as_str()],
    )?;
    Ok(())
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct Initialized {
    deployment_id: Uuid,
    user: String,
    instance: Option<String>,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct Provisioned {
    instance: String,
    owner: String,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// List the named instances you can access.
    List,
    /// Initialize a local deployment registry.
    Init {
        /// Existing directory managed by the local operator.
        #[arg(long)]
        deployment: PathBuf,
        /// ID of the first deployment user.
        #[arg(long)]
        user: UserId,
        /// Fingerprint reported when the user's direct key was generated.
        #[arg(long)]
        fingerprint: String,
        /// ID of the first instance, owned by the first user.
        #[arg(long)]
        initial_instance: Option<Id>,
    },
    /// Back up a stopped deployment.
    Backup {
        /// Local deployment directory.
        #[arg(long)]
        deployment: PathBuf,
        /// New bundle directory.
        bundle: PathBuf,
    },
    /// Verify an offline deployment bundle.
    Verify {
        /// Backup bundle directory.
        bundle: PathBuf,
    },
    /// Restore a whole deployment into a new directory.
    Restore {
        /// Backup bundle directory.
        bundle: PathBuf,
        /// New deployment directory.
        destination: PathBuf,
    },
    /// Create an instance owned by an existing deployment user.
    Create {
        /// Local deployment directory.
        #[arg(long)]
        deployment: PathBuf,
        /// Instance ID.
        id: Id,
        /// Existing deployment user ID.
        #[arg(long)]
        owner: UserId,
    },
}

fn provision_instance(
    registry: &mut Registry,
    id: Id,
    owner: UserId,
    seed: &str,
) -> Result<Instance> {
    registry.provision(id, owner, |path, _| {
        let keys = crate::auth::Keys::deployment(seed)?;
        crate::store::Store::open(path, keys, String::new(), None)?;
        Ok(())
    })
}

impl Command {
    pub(crate) fn run<'a>(self, server: impl FnOnce() -> Result<&'a str>) -> Result<()> {
        let local_keys = || -> Result<_> {
            let seed = crate::secret("SHUNT_SERVER_SEED")?;
            let keys = crate::auth::Keys::deployment(&seed)?;
            Ok((seed, keys))
        };
        let info = match self {
            Self::List => {
                let api = crate::client::Api::new(server()?)?;
                return crate::print_json(&api.list_instances(&crate::api_key::read()?)?);
            }
            Self::Init {
                deployment,
                user,
                fingerprint,
                initial_instance,
            } => {
                let (seed, keys) = local_keys()?;
                let fingerprint: [u8; 32] = hex::decode(&fingerprint)
                    .ok()
                    .and_then(|raw| raw.try_into().ok())
                    .context("invalid direct-key fingerprint")?;
                let locator = keys.member_locator(&fingerprint);
                let registry = Registry::initialize_with(
                    &deployment,
                    keys.fingerprint(),
                    &user,
                    locator.as_ref(),
                    |registry| {
                        if let Some(id) = &initial_instance {
                            provision_instance(registry, id.clone(), user.clone(), &seed)?;
                        }
                        Ok(())
                    },
                )?;
                serde_json::to_value(Initialized {
                    deployment_id: registry.deployment_id()?,
                    user: user.to_string(),
                    instance: initial_instance.map(|id| id.to_string()),
                })?
            }
            Self::Backup { deployment, bundle } => {
                let (_, keys) = local_keys()?;
                serde_json::to_value(maintenance::backup(
                    &deployment,
                    &bundle,
                    keys.fingerprint(),
                )?)?
            }
            Self::Verify { bundle } => {
                let (_, keys) = local_keys()?;
                serde_json::to_value(maintenance::verify(&bundle, keys.fingerprint())?)?
            }
            Self::Restore {
                bundle,
                destination,
            } => {
                let (_, keys) = local_keys()?;
                serde_json::to_value(maintenance::restore(
                    &bundle,
                    &destination,
                    keys.fingerprint(),
                )?)?
            }
            Self::Create {
                deployment,
                id,
                owner,
            } => {
                let (seed, keys) = local_keys()?;
                let mut registry = Registry::open(&deployment, keys.fingerprint())?;
                let instance = provision_instance(&mut registry, id, owner, &seed)?;
                serde_json::to_value(Provisioned {
                    instance: instance.id.to_string(),
                    owner: instance.owner.to_string(),
                })?
            }
        };
        println!("{info}");
        Ok(())
    }
}

pub(crate) fn verify_binding(db: &Connection, deployment: Uuid, instance: &Instance) -> Result<()> {
    let matching: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM deployment_instance_binding
                       WHERE singleton=1 AND (deployment_id,file_id,instance_id,owner_id)=(?,?,?,?))",
        params![deployment.to_string(), instance.file_id.to_string(), instance.id.as_str(), instance.owner.as_str()],
        |row| row.get(0),
    )?;
    ensure!(
        matching,
        "instance file does not match its deployment registration"
    );
    Ok(())
}

pub(crate) struct Boundary<'a> {
    pub(crate) registry: &'a Path,
    pub(crate) deployment: Uuid,
    pub(crate) instance: &'a Instance,
}

impl Boundary<'_> {
    pub(crate) fn attach(&self, db: &Connection) -> Result<()> {
        verify_binding(db, self.deployment, self.instance)?;
        regular_file(self.registry)?;
        configure_journal(db, "main")?;
        let registry = self
            .registry
            .to_str()
            .context("registry path must be UTF-8")?;
        db.execute("ATTACH DATABASE ? AS registry", [registry])?;
        // The Store keeps its own file exclusively locked. The registry is
        // shared by the other selected instance connections in this process.
        db.query_row("PRAGMA registry.locking_mode=NORMAL", [], |_| Ok(()))?;
        configure_journal(db, "registry")?;
        let registered: bool = db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM registry.deployment_meta m
                CROSS JOIN registry.deployment_instances i
                WHERE m.deployment_id=? AND (i.file_id,i.id,i.owner)=(?,?,?)
             )",
            params![
                self.deployment.to_string(),
                self.instance.file_id.to_string(),
                self.instance.id.as_str(),
                self.instance.owner.as_str()
            ],
            |row| row.get(0),
        )?;
        ensure!(
            registered,
            "instance opening does not match registry identity"
        );
        let consistent: bool = db.query_row(
            "SELECT NOT EXISTS(
                SELECT r.id,b.instance_id,r.runner,r.runner_credential,r.agent_launch_request,
                       r.capacity_group,json_extract(r.launch,'$.model'),json_extract(r.launch,'$.effort'),
                       r.execution_id,r.stop_pending,((r.finish IS NULL AND r.recovery IS NULL) OR r.stop_pending)
                FROM main.runs r CROSS JOIN main.deployment_instance_binding b
                WHERE r.agent_launch_request IS NOT NULL
                EXCEPT SELECT run_id,instance,runner_id,credential_generation,request_id,
                              group_id,model,effort,execution_id,stop_pending,charged
                       FROM registry.deployment_runner_charges WHERE instance=?1
             ) AND NOT EXISTS(
                SELECT run_id FROM registry.deployment_runner_charges WHERE instance=?1
                EXCEPT SELECT id FROM main.runs WHERE agent_launch_request IS NOT NULL
             )",
            [self.instance.id.as_str()],
            |row| row.get(0),
        )?;
        ensure!(
            consistent,
            "instance reservations do not match the deployment registry"
        );
        let membership_consistent: bool = db.query_row(
            "SELECT NOT EXISTS(
               SELECT id,active FROM main.instance_users WHERE id<>'user'
               EXCEPT SELECT user_id,active FROM registry.deployment_memberships WHERE instance=?1
             ) AND NOT EXISTS(
               SELECT user_id,active FROM registry.deployment_memberships WHERE instance=?1
               EXCEPT SELECT id,active FROM main.instance_users WHERE id<>'user'
             )",
            [self.instance.id.as_str()],
            |row| row.get(0),
        )?;
        ensure!(
            membership_consistent,
            "instance membership does not match the deployment registry"
        );
        member_keys::verify_move_history(db, &self.instance.owner)?;
        db.execute_batch(include_str!("deployment_charges.sql"))?;
        Ok(())
    }
}

pub(crate) fn attached(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_database_list WHERE name='registry')",
        [],
        |row| row.get(0),
    )
}

// SQLite's multi-file commit mechanism applies to disk-backed main and
// attached databases only when the participant files use rollback journals.
fn configure_journal(db: &Connection, schema: &str) -> Result<()> {
    ensure!(
        matches!(schema, "main" | "registry"),
        "invalid SQLite attachment"
    );
    let mode: String =
        db.query_row(&format!("PRAGMA {schema}.journal_mode=DELETE"), [], |row| {
            row.get(0)
        })?;
    ensure!(
        mode.eq_ignore_ascii_case("delete"),
        "deployment databases require DELETE rollback journals"
    );
    db.execute_batch(&format!(
        "PRAGMA foreign_keys=ON; PRAGMA {schema}.synchronous=FULL;"
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::Keys, store::Store};

    const SEED: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";

    fn user() -> (UserId, String, [u8; 32], Keys) {
        let bearer = format!("sk-shu-{}", "01".repeat(32));
        let registry_keys = Keys::deployment(SEED).unwrap();
        let locator = registry_keys
            .member_locator(&crate::auth::member_fingerprint(&bearer).unwrap())
            .as_ref()
            .try_into()
            .unwrap();
        ("alice".parse().unwrap(), bearer, locator, registry_keys)
    }

    #[test]
    fn failed_first_instance_does_not_publish_registry() -> Result<()> {
        let root = private_tempdir()?;
        let (owner, _, locator, keys) = user();
        let result = Registry::initialize_with(
            root.path(),
            keys.fingerprint(),
            &owner,
            &locator,
            |registry| {
                registry.provision("work".parse()?, owner.clone(), |_, _| {
                    anyhow::bail!("fixture provisioning failed");
                })?;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(!root.path().join(DB).exists());
        let registry = Registry::initialize_with(
            root.path(),
            keys.fingerprint(),
            &owner,
            &locator,
            |registry| {
                provision_instance(registry, "work".parse()?, owner.clone(), SEED)?;
                Ok(())
            },
        )?;
        assert_eq!(registry.instances()?.len(), 1);
        assert!(registry.instance(&"work".parse()?)?.is_some());
        Ok(())
    }

    fn provision(registry: &mut Registry, id: &str, owner: &str) -> Result<Instance> {
        let owner = owner.parse()?;
        let locator = registry.first_locator(&owner)?.context("missing owner")?;
        registry.provision(id.parse()?, owner, |path, _| {
            Store::open(
                path,
                Keys::for_instance(SEED, locator)?,
                String::new(),
                None,
            )?;
            Ok(())
        })
    }

    #[test]
    fn registered_runner_backoff_is_global_and_not_inherited_by_a_restored_deployment()
    -> anyhow::Result<()> {
        use crate::runner_registration::Register;
        let dir = private_tempdir()?;
        let source = dir.path().join("source");
        create_private_directory(&source)?;
        let (owner, owner_bearer, locator, keys) = user();
        let mut registry = Registry::initialize(&source, keys.fingerprint(), &owner, &locator)?;
        provision(&mut registry, "alpha", "alice")?;
        provision(&mut registry, "beta", "alice")?;
        let key = format!("sk-shn-{}", "ef".repeat(32));
        let runner = registry
            .register_runner(
                &keys,
                &owner_bearer,
                Register {
                    name: "fixture".into(),
                    bearer: key.clone(),
                },
            )?
            .id;
        let credential = registry.authenticate_runner(&keys, &key)?;
        registry.note_runner_connected(credential, false, Some(20), 1000)?;
        registry.note_runner_connected(credential, false, None, 1011)?;
        assert_eq!(
            registry
                .runner_pickup(&keys, &owner_bearer, runner, 1019)?
                .backoff_until,
            Some(1020)
        );
        assert_eq!(
            registry
                .runner_pickup(&keys, &owner_bearer, runner, 1020)?
                .backoff_until,
            None
        );
        assert_eq!(
            registry
                .runner_pickup(&keys, &owner_bearer, runner, 1019)?
                .backoff_until,
            Some(1020)
        );
        drop(registry);

        let bundle = dir.path().join("bundle");
        maintenance::backup(&source, &bundle, keys.fingerprint())?;
        let restored = dir.path().join("restored");
        maintenance::restore(&bundle, &restored, keys.fingerprint())?;
        let mut copy = Registry::open(&restored, keys.fingerprint())?;
        assert!(!copy.observe_runner_backoff(runner, 1006)?);
        assert_eq!(
            copy.runner_pickup(&keys, &owner_bearer, runner, 1006)?
                .backoff_until,
            None
        );
        for instance in copy.instances()? {
            let connection = Registry::database(&copy.instance_file(&instance))?;
            Boundary {
                registry: &copy.database_path(),
                deployment: copy.deployment_id()?,
                instance: &instance,
            }
            .attach(&connection)?;
            assert!(crate::store::restore::identity(&connection)?.is_some());
            assert!(!crate::store::runner_backoff::active(
                &connection,
                runner,
                1006
            )?);
        }

        let registry = Registry::open(&source, keys.fingerprint())?;
        for instance in registry.instances()? {
            let connection = Registry::database(&registry.instance_file(&instance))?;
            Boundary {
                registry: &registry.database_path(),
                deployment: registry.deployment_id()?,
                instance: &instance,
            }
            .attach(&connection)?;
            assert!(crate::store::runner_backoff::active(
                &connection,
                runner,
                1006
            )?);
            assert!(!crate::store::runner_backoff::active(
                &connection,
                runner,
                1020
            )?);
        }
        // A stale offer or an admission can arrive without an availability
        // stream polling. Its fresh write may be the first to observe expiry.
        let instance = registry.instances()?.remove(0);
        let mut connection = Registry::database(&registry.instance_file(&instance))?;
        Boundary {
            registry: &registry.database_path(),
            deployment: registry.deployment_id()?,
            instance: &instance,
        }
        .attach(&connection)?;
        {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            assert!(matches!(
                crate::store::runner_backoff::allow_fresh_launch(&tx, runner, 1019),
                Err(crate::store::Error::Conflict("runner is backing off"))
            ));
            crate::store::runner_backoff::allow_fresh_launch(&tx, runner, 1020)?;
            // If the launch fails later, its expiry observation rolls back too.
            tx.rollback()?;
        }
        assert!(crate::store::runner_backoff::active(
            &connection,
            runner,
            1002
        )?);
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::store::runner_backoff::allow_fresh_launch(&tx, runner, 1020)?;
        tx.commit()?;
        drop(connection);
        drop(registry);

        // Restart with an earlier clock in a sibling instance too. No SSE
        // expiry poll took place in the source deployment.
        let mut reopened = Registry::open(&source, keys.fingerprint())?;
        let clock: i64 = reopened.db.query_row(
            "SELECT observed FROM deployment_backoff_clock WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(clock, 1020);
        for instance in reopened.instances()? {
            let connection = Registry::database(&reopened.instance_file(&instance))?;
            Boundary {
                registry: &reopened.database_path(),
                deployment: reopened.deployment_id()?,
                instance: &instance,
            }
            .attach(&connection)?;
            assert!(!crate::store::runner_backoff::active(
                &connection,
                runner,
                1002
            )?);
        }

        // Exercise ordinary polling separately; this cannot account for the
        // expiry already committed by the fresh-launch transaction above.
        let credential = reopened.authenticate_runner(&keys, &key)?;
        reopened.note_runner_connected(credential, false, Some(10), 1030)?;
        assert!(reopened.observe_runner_backoff(runner, 1031)?);
        assert!(!reopened.observe_runner_backoff(runner, 1040)?);
        assert!(!reopened.observe_runner_backoff(runner, 1031)?);
        reopened.note_runner_connected(credential, false, Some(10), 1050)?;
        assert_eq!(
            reopened
                .runner_pickup(&keys, &owner_bearer, runner, 1051)?
                .backoff_until,
            Some(1060)
        );
        let replacement = format!("sk-shn-{}", "be".repeat(32));
        reopened.change_runner_key(&keys, &owner_bearer, runner, 1, Some(&replacement))?;
        assert_eq!(
            reopened
                .runner_pickup(&keys, &owner_bearer, runner, 1051)?
                .backoff_until,
            None
        );
        Ok(())
    }

    fn bound(registry: &Registry, instance: &Instance) -> Result<Store> {
        let locator = registry
            .first_locator(&instance.owner)?
            .context("missing owner")?;
        Store::open_bound(
            &registry.instance_file(instance),
            Keys::for_instance(SEED, locator)?,
            Boundary {
                registry: &registry.database_path(),
                deployment: registry.deployment_id()?,
                instance,
            },
        )
    }

    #[test]
    fn named_human_route_uses_the_deployed_owners_enrolled_id() -> Result<()> {
        use shunt::protocol::{CreateIssue, LifecycleAction, ReplacePolicy};

        let root = private_tempdir()?;
        let (alice, owner, locator, keys) = user();
        let mut registry = Registry::initialize(root.path(), keys.fingerprint(), &alice, &locator)?;
        let instance = provision(&mut registry, "work", "alice")?;
        let mut store = bound(&registry, &instance)?;
        let issue = store
            .create(
                &owner,
                None,
                CreateIssue {
                    request_id: Uuid::new_v4(),
                    title: "Deployment human work".into(),
                    description: None,
                    workflow_id: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )?
            .issue_id
            .to_string();
        for (base_revision, target, expected) in [(1, "user", false), (2, "alice", true)] {
            store.install_destination(
                &owner,
                ReplacePolicy {
                    base_revision,
                    source: format!(
                        "package shunt.routing\ndestination := {{\"kind\":\"user\",\"user_id\":\"{target}\"}}"
                    ),
                },
            )?;
            let (project, work) = store
                .observe_direct_issue_route(&issue, &owner, "default")?
                .context("missing direct route observation")?;
            store.publish_destination(&project, work.evaluate().unwrap())?;
            let view = store.owner_actions(&issue, &owner, Some("default"))?.view;
            assert_eq!(view.available_actions == ["complete"], expected);
            let result = store.direct_workflow_action(
                &issue,
                &owner,
                "default",
                "complete",
                LifecycleAction {
                    base_version: view.version,
                    workflow_revision: view.workflow_revision,
                    evidence_versions: vec![],
                },
            );
            assert_eq!(result.is_ok(), expected);
        }
        Ok(())
    }

    #[test]
    fn two_instance_membership_is_scoped_and_restore_holds_are_independent() -> Result<()> {
        let source = private_tempdir()?;
        let destination = private_tempdir()?;
        let bundle = destination.path().join("bundle");
        let restore = destination.path().join("restored");
        let (alice, alice_key, locator, keys) = user();
        let mut registry =
            Registry::initialize(source.path(), keys.fingerprint(), &alice, &locator)?;
        let a = provision(&mut registry, "work", "alice")?;
        let bob_key = format!("sk-shu-{}", "02".repeat(32));
        let bob_proof =
            hex::encode(crate::auth::member_fingerprint(&bob_key).context("test member key")?);
        {
            let mut db = bound(&registry, &a)?;
            assert!(db.restore_status(&alice_key).is_ok());
            assert!(db.restore_status(&bob_key).is_err());
            db.grant_member(&alice_key, "bob".into(), &bob_proof)?;
        }
        let b = provision(&mut registry, "home", "bob")?;
        {
            let db_a = bound(&registry, &a)?;
            let db_b = bound(&registry, &b)?;
            assert!(db_a.restore_status(&alice_key).is_ok());
            assert!(db_b.restore_status(&bob_key).is_ok());
            assert!(db_a.restore_status(&bob_key).is_err());
            assert!(db_b.restore_status(&alice_key).is_err());
            assert!(maintenance::backup(source.path(), &bundle, keys.fingerprint()).is_err());
        }
        drop(registry);
        maintenance::backup(source.path(), &bundle, keys.fingerprint())?;
        maintenance::verify(&bundle, keys.fingerprint())?;
        maintenance::restore(&bundle, &restore, keys.fingerprint())?;
        let registry = Registry::open(&restore, keys.fingerprint())?;
        let mut db_a = bound(&registry, &a)?;
        let mut db_b = bound(&registry, &b)?;
        let a_hold = db_a
            .restore_status(&alice_key)?
            .restore_id
            .context("work should be held")?
            .parse()?;
        let b_hold = db_b
            .restore_status(&bob_key)?
            .restore_id
            .context("home should be held")?
            .parse()?;
        assert_ne!(a_hold, b_hold);
        assert!(db_b.activate_restored(&bob_key, a_hold, true).is_err());
        assert!(db_a.activate_restored(&bob_key, a_hold, true).is_err());
        assert!(db_b.activate_restored(&bob_key, b_hold, false).is_err());
        assert!(
            db_b.activate_restored(&bob_key, b_hold, true)?
                .restore_id
                .is_none()
        );
        assert_eq!(
            db_a.restore_status(&alice_key)?.restore_id,
            Some(a_hold.to_string())
        );
        let invalid = bundle.join("unexpected");
        File::create(invalid)?;
        assert!(maintenance::verify(&bundle, keys.fingerprint()).is_err());
        Ok(())
    }

    #[test]
    fn a_retired_owner_key_loses_its_existing_issue_subscription() -> Result<()> {
        use crate::{member_enrollment::KeyName, store::member_keys::Mutation};
        use shunt::{activity::IssueQuery, protocol::CreateIssue};

        let root = private_tempdir()?;
        let (alice, original, locator, keys) = user();
        let mut registry = Registry::initialize(root.path(), keys.fingerprint(), &alice, &locator)?;
        let a = provision(&mut registry, "work", "alice")?;
        let mut store = bound(&registry, &a)?;
        let issue = store
            .create(
                &original,
                None,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),
                    title: "watch authorization".into(),
                    description: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )?
            .issue_id;
        let query = || IssueQuery {
            issue_id: issue,
            state: None,
            kind: None,
        };
        let old = store.open_activity(&original, query())?;
        let extra = format!("sk-shu-{}", "91".repeat(32));
        let proof =
            hex::encode(crate::auth::member_fingerprint(&extra).context("new fingerprint")?);
        let name = |name: &str| KeyName::new(name.to_owned()).unwrap();
        registry.change_member_key(&keys, &original, name("second"), Mutation::Add(&proof))?;
        assert!(store.check_issue_subscription(&old).is_ok());
        let added = store.open_activity(&extra, query())?;
        registry.change_member_key(
            &keys,
            &extra,
            name("default"),
            Mutation::Revoke { generation: 1 },
        )?;
        assert!(store.check_issue_subscription(&old).is_err());
        assert!(store.check_issue_subscription(&added).is_ok());
        assert!(store.restore_status(&original).is_err());
        assert!(store.restore_status(&extra).is_ok());
        assert!(
            registry
                .change_member_key(
                    &keys,
                    &extra,
                    name("second"),
                    Mutation::Revoke { generation: 1 }
                )
                .is_err()
        );
        crate::store::member_keys::verify_deployment(&registry.db)?;
        Ok(())
    }

    #[test]
    fn reported_stop_settles_the_named_retired_run_beyond_the_sweep_batch() -> Result<()> {
        use crate::{runner_registration::Register as RegisterRunner, store::agent_work::Register};
        use serde_json::json;
        use shunt::{
            protocol::{CreateIssue, Directive, Ownership, OwnershipReport, ReplacePolicy},
            runner_declaration::{Declaration, RunnerConnection},
        };

        let (alice, owner, locator, keys) = user();
        let root = private_tempdir()?;
        let mut registry = Registry::initialize(root.path(), keys.fingerprint(), &alice, &locator)?;
        let a = provision(&mut registry, "work", "alice")?;
        let mut store = bound(&registry, &a)?;
        let bearer = format!("sk-shn-{}", "91".repeat(32));
        let runner = registry
            .register_runner(
                &keys,
                &owner,
                RegisterRunner {
                    name: "parallel runner".into(),
                    bearer: bearer.clone(),
                },
            )?
            .id;
        store.create(
            &owner,
            None,
            CreateIssue {
                workflow_id: None,
                request_id: Uuid::new_v4(),
                title: "shared ready work".into(),
                description: None,
                blocked_by: Default::default(),
                blocks: Default::default(),
                duplicate_of: None,
            },
        )?;
        let mut declaration = serde_json::to_value(Declaration::local_command())?;
        declaration["total_slots"] = json!(33);
        declaration["groups"][0]["slots"] = json!(33);
        declaration["groups"][0]["pairs"] = json!((0..33).map(|index| {
            json!({"model":format!("fixture-{index}"),"effort":"fixed","harness":"local-command"})
        }).collect::<Vec<_>>());
        let mut connection = RunnerConnection::default();
        let generation = connection
            .open(serde_json::from_value(declaration)?, &[])
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        store.prepare_deployment_runner(
            registry.authenticate_runner(&keys, &bearer)?,
            &connection,
        )?;
        store.project_deployment_runner(runner, Some(connection));
        let mut known = Vec::new();
        // Build 33 genuinely live runs. Each newly selected pair is uncovered
        // by the preceding runs, so no artificial delay or bypass is necessary.
        for index in 0..33 {
            let model = format!("fixture-{index}");
            let route = json!({"kind":"agent","pairs":[{"model":model,"effort":"fixed"}]});
            store.set_agent_pairs(
                &owner,
                "default",
                shunt::workflow::WorkflowStateId::IMPLEMENT
                    .as_str()
                    .parse()?,
                crate::store::agent_settings::SetPairs {
                    base_revision: index + 1,
                    pairs: vec![crate::store::agent_settings::Pair {
                        model,
                        effort: "fixed".into(),
                    }],
                },
            )?;
            store.install_destination(
                &owner,
                ReplacePolicy {
                    base_revision: index + 1,
                    source: format!("package shunt.routing\ndestination := {route}"),
                },
            )?;
            let work = store
                .next_destination("default")?
                .context("missing test route")?;
            store.publish_destination("default", work.evaluate().unwrap())?;
            let available = store
                .availability_for(runner, generation)?
                .context("missing test offer")?;
            let assignment = store.register_available(
                &bearer,
                Register {
                    request: Uuid::new_v4(),
                    available,
                },
            )?;
            let execution = Uuid::new_v4();
            store.admit_registered(assignment.run_id, &assignment.run_key, execution)?;
            known.push((assignment.run_id, execution));
        }

        // Retire without running the per-store background sweep. The reported
        // run sorts after the 32 attempts an ordinary sweep would have chosen.
        registry.change_runner_key(&keys, &owner, runner, 1, None)?;
        let (run, execution) = *known.iter().max_by_key(|(run, _)| *run).unwrap();
        assert_eq!(registry.stop_holds(&keys, &bearer)?.len(), 33);
        let (directive, changed) = store.ownership(
            run,
            &bearer,
            OwnershipReport {
                execution_id: execution,
                observation: Ownership::Stopped,
            },
        )?;
        assert!(matches!(directive, Directive::Stop) && changed);
        let remaining = registry.stop_holds(&keys, &bearer)?;
        assert_eq!(remaining.len(), 32);
        assert!(!remaining.contains(&run));
        assert_eq!(registry.runner_reservations(runner)?.len(), 32);
        Ok(())
    }

    #[test]
    fn runner_pickup_flag_and_revision_cannot_disagree() -> Result<()> {
        use crate::runner_registration::Register;

        let root = private_tempdir()?;
        let (alice, owner, locator, keys) = user();
        let mut registry = Registry::initialize(root.path(), keys.fingerprint(), &alice, &locator)?;
        let runner = registry
            .register_runner(
                &keys,
                &owner,
                Register {
                    name: "registered runner".into(),
                    bearer: format!("sk-shn-{}", "90".repeat(32)),
                },
            )?
            .id;
        assert!(
            registry
                .db
                .execute(
                    "UPDATE deployment_runners SET paused=1 WHERE id=?",
                    [runner.to_string()]
                )
                .is_err()
        );
        assert!(!registry.runner_pickup(&keys, &owner, runner, 0)?.paused);
        Ok(())
    }

    #[test]
    fn instance_ids_are_not_paths() {
        assert!("team-42".parse::<UserId>().is_ok());
        for reserved in [
            "user",
            "server",
            "tracer",
            "b27b9e16-41d0-486a-90cf-b0681f9a0056",
            "b27b9e1641d0486a90cfb0681f9a0056",
        ] {
            assert!(reserved.parse::<UserId>().is_err(), "{reserved:?}");
        }
        assert!("team-42".parse::<Id>().is_ok());
        for invalid in ["", "..", "a/b", "a\\b", "%2e", "-a", "A", "π"] {
            assert!(invalid.parse::<Id>().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn provision_only_existing_users_and_reject_swapped_files() {
        let root = private_tempdir().unwrap();
        let (alice, bearer, locator, keys) = user();
        let mut registry =
            Registry::initialize(root.path(), keys.fingerprint(), &alice, &locator).unwrap();
        assert!(Registry::open(root.path(), keys.fingerprint()).is_err());

        let initialize = |path: &Path, _: &Instance| {
            let keys = Keys::for_instance(SEED, locator)?;
            assert!(keys.user(&bearer));
            assert!(!keys.user(&format!("sk-shu-{}", "02".repeat(32))));
            Store::open(path, keys, String::new(), None)?;
            Ok(())
        };
        assert!(
            registry
                .provision(
                    "unknown".parse().unwrap(),
                    "bob".parse().unwrap(),
                    initialize
                )
                .is_err()
        );
        let a = registry
            .provision("work".parse().unwrap(), alice.clone(), initialize)
            .unwrap();
        let b = registry
            .provision("home".parse().unwrap(), alice, initialize)
            .unwrap();
        let path_a = registry.instance_file(&a);
        let path_b = registry.instance_file(&b);
        drop(registry);
        assert!(Registry::open(root.path(), keys.fingerprint()).is_ok());
        fs::copy(path_a, path_b).unwrap();
        let err = Registry::open(root.path(), keys.fingerprint())
            .err()
            .unwrap();
        assert!(err.to_string().contains("does not match"));
    }
}

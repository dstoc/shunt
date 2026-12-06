-- Deployment-owned records use distinct names so Store can attach the registry
-- without accidentally resolving an unqualified instance-local table here.
CREATE TABLE deployment_meta (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    deployment_id TEXT NOT NULL UNIQUE,
    seed_id TEXT NOT NULL CHECK(length(seed_id)=64),
    restore_epoch TEXT
) STRICT;

CREATE TABLE deployment_users (
    id TEXT PRIMARY KEY
) STRICT;

CREATE TABLE deployment_user_credentials (
    locator BLOB PRIMARY KEY CHECK(length(locator)=32),
    user_id TEXT NOT NULL REFERENCES deployment_users(id),
    name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 64),
    generation INTEGER NOT NULL CHECK(generation>0),
    retired INTEGER NOT NULL CHECK(retired IN (0,1)),
    UNIQUE(user_id,name,generation)
) STRICT;
CREATE UNIQUE INDEX deployment_active_user_key
    ON deployment_user_credentials(user_id,name) WHERE retired=0;

CREATE TABLE deployment_user_key_events (
    sequence INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('add','rotate','revoke')),
    actor BLOB NOT NULL REFERENCES deployment_user_credentials(locator),
    target BLOB NOT NULL REFERENCES deployment_user_credentials(locator),
    previous BLOB REFERENCES deployment_user_credentials(locator),
    CHECK((kind='rotate')=(previous IS NOT NULL))
) STRICT;
CREATE UNIQUE INDEX deployment_member_key_issuance ON deployment_user_key_events(target) WHERE kind IN ('add','rotate');
CREATE UNIQUE INDEX deployment_member_key_revocation ON deployment_user_key_events(target) WHERE kind='revoke';
CREATE UNIQUE INDEX deployment_member_key_replacement ON deployment_user_key_events(previous) WHERE kind='rotate';

CREATE TABLE deployment_instances (
    id TEXT PRIMARY KEY,
    file_id TEXT NOT NULL UNIQUE,
    owner TEXT NOT NULL REFERENCES deployment_users(id)
) STRICT;

CREATE TABLE deployment_memberships (
    instance TEXT NOT NULL REFERENCES deployment_instances(id),
    user_id TEXT NOT NULL REFERENCES deployment_users(id),
    active INTEGER NOT NULL CHECK(active IN (0,1)),
    PRIMARY KEY(instance,user_id)
) STRICT;

CREATE TABLE deployment_runners (
    id TEXT PRIMARY KEY,
    owner TEXT NOT NULL REFERENCES deployment_users(id),
    name TEXT NOT NULL,
    paused INTEGER NOT NULL DEFAULT 0 CHECK(paused IN (0,1)),
    revision INTEGER NOT NULL DEFAULT 1 CHECK(revision>0),
    CHECK(paused=(revision%2=0)),
    UNIQUE(owner,name)
) STRICT;

CREATE TABLE deployment_runner_credentials (
    runner TEXT NOT NULL REFERENCES deployment_runners(id),
    generation INTEGER NOT NULL CHECK(generation>0),
    locator BLOB NOT NULL UNIQUE CHECK(length(locator)=32),
    verifier BLOB NOT NULL CHECK(length(verifier)=32),
    retired INTEGER NOT NULL DEFAULT 0 CHECK(retired IN (0,1)),
    PRIMARY KEY(runner,generation)
) STRICT;
CREATE UNIQUE INDEX deployment_active_runner_key
    ON deployment_runner_credentials(runner) WHERE retired=0;

CREATE TABLE deployment_runner_backoff (
    runner TEXT PRIMARY KEY,
    generation INTEGER NOT NULL,
    reported_at INTEGER NOT NULL CHECK(reported_at>=0),
    until INTEGER NOT NULL CHECK(until-reported_at BETWEEN 1 AND 3600),
    FOREIGN KEY(runner,generation) REFERENCES deployment_runner_credentials(runner,generation)
) STRICT;
CREATE INDEX deployment_runner_backoff_expiry ON deployment_runner_backoff(until);

CREATE TABLE deployment_backoff_clock (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    observed INTEGER NOT NULL CHECK(observed>=0)
) STRICT;
INSERT INTO deployment_backoff_clock VALUES (1,0);

-- Runner changes are not instance activity; one stream belongs to each user.
CREATE TABLE deployment_runner_activity (
    user_id TEXT NOT NULL REFERENCES deployment_users(id),
    sequence INTEGER NOT NULL CHECK(sequence>0),
    timestamp INTEGER NOT NULL CHECK(timestamp>=0),
    runner_id TEXT NOT NULL REFERENCES deployment_runners(id),
    kind TEXT NOT NULL CHECK(kind IN ('connected','disconnected','pickup_paused','pickup_resumed','capabilities_changed')),
    PRIMARY KEY(user_id,sequence)
) STRICT;

-- A successful registration reserves capacity until an exact stop proof or
-- proof the assignment was never admitted. Historical receipts stay local.
CREATE TABLE deployment_runner_charges (
    run_id TEXT PRIMARY KEY,
    instance TEXT NOT NULL REFERENCES deployment_instances(id),
    runner_id TEXT NOT NULL,
    credential_generation INTEGER NOT NULL CHECK(credential_generation>0),
    request_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    model TEXT NOT NULL,
    effort TEXT NOT NULL,
    execution_id TEXT,
    stop_pending INTEGER NOT NULL CHECK(stop_pending IN (0,1)),
    charged INTEGER NOT NULL CHECK(charged IN (0,1)),
    UNIQUE(runner_id,request_id),
    FOREIGN KEY(runner_id,credential_generation) REFERENCES deployment_runner_credentials(runner,generation)
) STRICT;
CREATE INDEX deployment_charged_runner
    ON deployment_runner_charges(runner_id,group_id) WHERE charged=1;

PRAGMA user_version=2;

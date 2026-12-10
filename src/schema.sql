-- Workflow definitions and issue relationships.

CREATE TABLE workflow_states (
    revision INTEGER NOT NULL CHECK (revision BETWEEN 1 AND 4294967295),
    id TEXT NOT NULL CHECK (length(id) BETWEEN 1 AND 64 AND id NOT GLOB '*[^a-z0-9_-]*'),
    kind TEXT NOT NULL CHECK (kind IN ('backlog','active','terminal')),
    name TEXT NOT NULL, position INTEGER NOT NULL CHECK(position>=0),
    PRIMARY KEY(revision,id),
    FOREIGN KEY(revision) REFERENCES workflow_definitions(revision)
        DEFERRABLE INITIALLY DEFERRED
) STRICT;

CREATE INDEX workflow_state_history ON workflow_states(id,revision);

CREATE TABLE workflow_heads (
    id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL UNIQUE,
    retired_sequence INTEGER UNIQUE REFERENCES activity(sequence),
    FOREIGN KEY(id,revision) REFERENCES workflow_definitions(workflow_id,revision)
        DEFERRABLE INITIALLY DEFERRED
) STRICT;

CREATE TABLE workflow_definitions (
    revision INTEGER PRIMARY KEY,
    initial TEXT NOT NULL,
    workflow_id TEXT NOT NULL REFERENCES workflow_heads(id),
    name TEXT NOT NULL, description TEXT,
    UNIQUE(workflow_id,revision),
    FOREIGN KEY(revision,initial) REFERENCES workflow_states(revision,id)
) STRICT;

CREATE TABLE workflow_edges (
    revision INTEGER NOT NULL REFERENCES workflow_definitions(revision),
    source TEXT NOT NULL,
    action TEXT NOT NULL CHECK(length(action) BETWEEN 1 AND 64 AND action NOT GLOB '*[^a-z0-9_-]*'),
    destination TEXT NOT NULL,
    id TEXT NOT NULL,
    actors_unrestricted INTEGER NOT NULL CHECK(actors_unrestricted IN (0,1)),
    run INTEGER NOT NULL CHECK(run IN (0,1)),
    external INTEGER NOT NULL CHECK(external IN (0,1)),
    user_action INTEGER NOT NULL CHECK(user_action IN (0,1)),
    CHECK(run OR external OR user_action),
    PRIMARY KEY(revision,source,action), UNIQUE(revision,id),
    FOREIGN KEY(revision,source) REFERENCES workflow_states(revision,id),
    FOREIGN KEY(revision,destination) REFERENCES workflow_states(revision,id)
) STRICT;

CREATE INDEX workflow_edge_history ON workflow_edges(id,revision);

-- Exact external workflow roles, separate from the issue's live route.
CREATE TABLE workflow_edge_external_actors (
    revision INTEGER NOT NULL,
    edge_id TEXT NOT NULL,
    name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 64 AND name NOT GLOB '*[^a-z0-9_-]*'),
    PRIMARY KEY(revision,edge_id,name),
    FOREIGN KEY(revision,edge_id) REFERENCES workflow_edges(revision,id)
) STRICT;

CREATE TABLE workflow_edge_gates (
    revision INTEGER NOT NULL,
    edge_id TEXT NOT NULL,
    position INTEGER NOT NULL CHECK(position BETWEEN 0 AND 15),
    name TEXT NOT NULL,
    kind TEXT CHECK(kind IN ('text','link','pull_request','file','folder')),
    content_type_prefix TEXT CHECK(length(content_type_prefix) BETWEEN 1 AND 128),
    CHECK(content_type_prefix IS NULL OR kind IS NULL OR kind IN ('text','file')),
    PRIMARY KEY(revision,edge_id,position),
    UNIQUE(revision,edge_id,name),
    FOREIGN KEY(revision,edge_id) REFERENCES workflow_edges(revision,id)
) STRICT;

CREATE TABLE projects (
    id TEXT PRIMARY KEY CHECK(length(id) BETWEEN 1 AND 64 AND id NOT GLOB '*[^a-z0-9_-]*'),
    name TEXT NOT NULL UNIQUE CHECK(name <> ''),
    default_workflow_id TEXT NOT NULL REFERENCES workflow_heads(id),
    default_workflow_revision INTEGER NOT NULL DEFAULT 1 CHECK(default_workflow_revision>=1),
    pickup_paused INTEGER NOT NULL DEFAULT 0 CHECK(pickup_paused IN (0,1)),
    pickup_revision INTEGER NOT NULL DEFAULT 1 CHECK(pickup_revision>=1),
    archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1)),
    archive_revision INTEGER NOT NULL DEFAULT 1 CHECK(archive_revision>=1),
    CHECK (archived=0 OR pickup_paused=1)
) STRICT;

CREATE TABLE configured_project (
    id TEXT PRIMARY KEY CHECK(id='default') REFERENCES projects(id)
) STRICT;

CREATE TABLE instance_users (
    id TEXT PRIMARY KEY,
    active INTEGER NOT NULL CHECK(active IN (0,1)),
    grant_sequence INTEGER UNIQUE REFERENCES activity(sequence),
    revoke_sequence INTEGER UNIQUE REFERENCES activity(sequence),
    CHECK ((id='user' AND active=1 AND grant_sequence IS NULL AND revoke_sequence IS NULL)
      OR (id<>'user' AND grant_sequence IS NOT NULL AND active=(revoke_sequence IS NULL)
          AND (revoke_sequence IS NULL OR revoke_sequence>grant_sequence)))
) STRICT;

-- A credential belongs to a named slot within an account. Keep retired
-- generations so historical identity does not change when a key is replaced.
-- The locator is server-keyed. Neither the bearer nor its fingerprint is stored.
CREATE TABLE member_credentials (
    locator BLOB PRIMARY KEY CHECK(length(locator)=32),
    seed_id TEXT NOT NULL CHECK(length(seed_id)=64),
    user_id TEXT NOT NULL REFERENCES instance_users(id) CHECK(user_id!='user'),
    name TEXT NOT NULL DEFAULT 'default' CHECK(length(name) BETWEEN 1 AND 64),
    generation INTEGER NOT NULL DEFAULT 1 CHECK(generation>0),
    retired INTEGER NOT NULL DEFAULT 0 CHECK(retired IN (0,1)),
    UNIQUE(user_id,name,generation)
) STRICT;
CREATE UNIQUE INDEX active_member_credential_slot ON member_credentials(user_id,name) WHERE retired=0;

-- Immutable key lifecycle provenance. The initial default key is attributed
-- to the account grant; later changes identify the member credential used.
CREATE TABLE member_key_events (
    sequence INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('add','rotate','revoke')),
    actor BLOB NOT NULL REFERENCES member_credentials(locator),
    target BLOB NOT NULL REFERENCES member_credentials(locator),
    previous BLOB REFERENCES member_credentials(locator),
    CHECK ((kind='rotate')=(previous IS NOT NULL))
) STRICT;
CREATE UNIQUE INDEX member_key_issuance ON member_key_events(target) WHERE kind IN ('add','rotate');
CREATE UNIQUE INDEX member_key_revocation ON member_key_events(target) WHERE kind='revoke';
CREATE UNIQUE INDEX member_key_replacement ON member_key_events(previous) WHERE kind='rotate';


CREATE TABLE issues (
    number INTEGER NOT NULL CHECK(number>0),
    id TEXT PRIMARY KEY,
    request_id TEXT,
    -- The title remains the task input to the routing policy.
    task TEXT NOT NULL,
    description TEXT CHECK (description IS NULL OR length(CAST(description AS BLOB))<=8192),
    version INTEGER NOT NULL DEFAULT 1,
    strikes INTEGER NOT NULL DEFAULT 0,
    pickup_since INTEGER NOT NULL DEFAULT 0 CHECK(pickup_since>=0),
    manually_parked INTEGER NOT NULL DEFAULT 0 CHECK (manually_parked IN (0,1)),
    workflow_state TEXT DEFAULT 'b27b9e16-41d0-486a-90cf-b0681f9a0056',
    state_entry_version INTEGER DEFAULT 1 CHECK(state_entry_version BETWEEN 1 AND version),
    create_actor TEXT DEFAULT 'user' REFERENCES instance_users(id),
    create_integration TEXT REFERENCES integration_key(id),
    initial_runner_user TEXT REFERENCES instance_users(id),
    create_task TEXT,
    create_description TEXT CHECK (create_description IS NULL OR (request_id IS NOT NULL AND length(CAST(create_description AS BLOB))<=8192)),
    initial_links TEXT NOT NULL DEFAULT '[[],[],null]',
    duplicate_of TEXT REFERENCES issues(id) CHECK(duplicate_of != id),
    workflow_id TEXT NOT NULL DEFAULT '66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d' REFERENCES workflow_heads(id),
    project_id TEXT NOT NULL DEFAULT 'default' REFERENCES projects(id),
    UNIQUE(project_id,number),
    UNIQUE(project_id,request_id),
    CHECK((request_id IS NULL) = (create_task IS NULL)),
    CHECK((create_actor IS NULL) = (create_integration IS NOT NULL)),
    CHECK(create_integration IS NULL OR request_id IS NOT NULL),
    CHECK((workflow_state IS NULL) = (state_entry_version IS NULL))
) STRICT;

CREATE TABLE issue_labels (
    issue_id TEXT NOT NULL REFERENCES issues(id),
    label TEXT COLLATE BINARY NOT NULL CHECK(octet_length(label) BETWEEN 1 AND 64),
    added_sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    PRIMARY KEY(issue_id,label)
) STRICT;

CREATE TABLE issue_runner_opt_ins (
    issue_id TEXT NOT NULL REFERENCES issues(id),
    user_id TEXT NOT NULL REFERENCES instance_users(id),
    project_id TEXT NOT NULL,
    workflow_id TEXT NOT NULL,
    state_id TEXT,
    issue_number INTEGER NOT NULL,
    pickup_since INTEGER NOT NULL DEFAULT 0 CHECK(pickup_since>=0),
    PRIMARY KEY(issue_id,user_id)
) STRICT;

CREATE INDEX issue_runner_pickup ON issue_runner_opt_ins
    (user_id,project_id,workflow_id,state_id,issue_number);

CREATE INDEX personal_launch_candidates ON issue_runner_opt_ins
    (user_id,project_id,workflow_id,state_id,pickup_since,issue_id);

CREATE TRIGGER consent_wait_insert AFTER INSERT ON issue_runner_opt_ins
BEGIN
    UPDATE issue_runner_opt_ins SET pickup_since=(SELECT pickup_since FROM issues WHERE id=NEW.issue_id)
    WHERE (issue_id,user_id)=(NEW.issue_id,NEW.user_id);
END;

CREATE TRIGGER consent_wait_update AFTER UPDATE OF pickup_since ON issues
WHEN OLD.pickup_since IS NOT NEW.pickup_since
BEGIN
    UPDATE issue_runner_opt_ins SET pickup_since=NEW.pickup_since WHERE issue_id=NEW.id;
END;

CREATE TRIGGER consent_issue_projection
AFTER UPDATE OF project_id,workflow_id,workflow_state,number ON issues
WHEN NEW.project_id IS NOT OLD.project_id OR NEW.workflow_id IS NOT OLD.workflow_id
  OR NEW.workflow_state IS NOT OLD.workflow_state OR NEW.number IS NOT OLD.number
BEGIN
    UPDATE issue_runner_opt_ins SET project_id=NEW.project_id,workflow_id=NEW.workflow_id,
        state_id=NEW.workflow_state,issue_number=NEW.number WHERE issue_id=NEW.id;
END;

CREATE TABLE issue_blockers (
    dependent TEXT NOT NULL REFERENCES issues(id),
    prerequisite TEXT NOT NULL REFERENCES issues(id),
    PRIMARY KEY (dependent, prerequisite),
    CHECK (dependent != prerequisite)
) STRICT;

-- A fresh state entry or a pickup hold ends the current continuous wait.
CREATE TRIGGER end_issue_pickup_wait
AFTER UPDATE OF project_id,workflow_id,workflow_state,state_entry_version,version,manually_parked,strikes,duplicate_of ON issues
WHEN NEW.pickup_since>0 AND (
    (NEW.project_id,NEW.workflow_id,NEW.workflow_state,NEW.state_entry_version)
        IS NOT (OLD.project_id,OLD.workflow_id,OLD.workflow_state,OLD.state_entry_version)
    OR NEW.manually_parked<>0 OR NEW.strikes>=3 OR NEW.duplicate_of IS NOT NULL
    OR EXISTS(SELECT 1 FROM direct_blockers b WHERE b.dependent=NEW.id AND NOT b.complete AND NOT b.withdrawn)
)
BEGIN
    UPDATE issues SET pickup_since=0 WHERE id=NEW.id;
END;

CREATE INDEX issue_dependents ON issue_blockers(prerequisite, dependent);

CREATE INDEX duplicate_targets ON issues(duplicate_of);

CREATE VIEW issue_roots AS
    SELECT origin.id, CASE WHEN origin.duplicate_of IS NULL THEN origin.id ELSE (
        WITH RECURSIVE chain(id) AS (
            SELECT origin.duplicate_of UNION ALL
            SELECT i.duplicate_of FROM issues i JOIN chain ON chain.id=i.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT i.id FROM issues i JOIN chain ON chain.id=i.id WHERE i.duplicate_of IS NULL
    ) END AS canonical FROM issues origin;

CREATE VIEW active_workflow_heads AS
    SELECT id,revision FROM workflow_heads WHERE retired_sequence IS NULL;

CREATE VIEW current_workflow_states AS
    SELECT h.id AS workflow_id,s.revision,s.id,s.kind
    FROM active_workflow_heads h JOIN workflow_states s ON s.revision=h.revision;

CREATE VIEW direct_blockers AS
    SELECT b.dependent,b.prerequisite,root.id AS canonical,s.kind IS 'terminal' AS complete,
        EXISTS(WITH RECURSIVE chain(id) AS (
            SELECT b.prerequisite UNION ALL
            SELECT i.duplicate_of FROM chain JOIN issues i ON i.id=chain.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT 1 FROM chain JOIN proposals q ON q.child=chain.id WHERE q.decision='rejected') AS withdrawn
    FROM issue_blockers b JOIN issue_roots p ON p.id=b.prerequisite JOIN issues root ON root.id=p.canonical
    LEFT JOIN current_workflow_states s ON (s.workflow_id,s.id)=(root.workflow_id,root.workflow_state);

-- Independently registered runners owned by a direct user.
CREATE TABLE runners (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL CHECK(length(CAST(name AS BLOB)) BETWEEN 1 AND 64),
    owner TEXT NOT NULL REFERENCES instance_users(id),
    seed_id TEXT NOT NULL CHECK(length(seed_id)=64),
    paused INTEGER NOT NULL DEFAULT 0 CHECK(paused IN (0,1)),
    revision INTEGER NOT NULL DEFAULT 1 CHECK(revision>0),
    UNIQUE(owner,name),
    CHECK (paused=(revision%2=0))
) STRICT;

-- Top-level connection and pickup changes are private to the runner owner.
CREATE TABLE runner_activity (
    user_id TEXT NOT NULL REFERENCES instance_users(id),
    sequence INTEGER NOT NULL CHECK(sequence>0),
    timestamp INTEGER NOT NULL CHECK(timestamp>=0),
    runner_id TEXT NOT NULL REFERENCES runners(id),
    kind TEXT NOT NULL CHECK(kind IN ('connected','disconnected','pickup_paused',
                                      'pickup_resumed','capabilities_changed')),
    PRIMARY KEY (user_id,sequence)
) STRICT, WITHOUT ROWID;
CREATE INDEX runner_activity_by_runner ON runner_activity(runner_id,sequence);
CREATE INDEX runner_activity_connections ON runner_activity(runner_id,sequence)
    WHERE kind IN ('connected','disconnected');

-- Runner identity survives replacement of the bearer. Retired credentials
-- may reconcile only the stop holds created under their own generation.
CREATE TABLE runner_credentials (
    runner TEXT NOT NULL REFERENCES runners(id),
    generation INTEGER NOT NULL CHECK(generation>0),
    locator BLOB NOT NULL UNIQUE CHECK(length(locator)=32),
    verifier BLOB NOT NULL CHECK(length(verifier)=32),
    retired INTEGER NOT NULL DEFAULT 0 CHECK(retired IN (0,1)),
    PRIMARY KEY(runner,generation)
) STRICT;
CREATE UNIQUE INDEX current_runner_credential ON runner_credentials(runner) WHERE retired=0;

CREATE TABLE runner_backoff (
    runner TEXT PRIMARY KEY,
    generation INTEGER NOT NULL,
    reported_at INTEGER NOT NULL CHECK(reported_at>=0),
    until INTEGER NOT NULL CHECK(until-reported_at BETWEEN 1 AND 3600),
    FOREIGN KEY(runner,generation) REFERENCES runner_credentials(runner,generation)
) STRICT;
CREATE INDEX runner_backoff_expiry ON runner_backoff(until);

-- Run ownership, recovery, and dispatch.

CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    issue_id TEXT REFERENCES issues(id),
    agent_launch_request TEXT,
    agent_workflow TEXT REFERENCES workflow_heads(id),
    agent_state TEXT,
    agent_project TEXT REFERENCES projects(id),
    agent_activity_cutoff INTEGER CHECK(agent_activity_cutoff >= 0),
    runner TEXT NOT NULL REFERENCES runners(id),
    runner_credential INTEGER NOT NULL DEFAULT 1,
    runner_user TEXT NOT NULL DEFAULT 'user' REFERENCES instance_users(id),
    seed_id TEXT NOT NULL,
    launch TEXT NOT NULL,
    execution_id TEXT,
    finish TEXT,
    receipt TEXT,
    assignment_deadline INTEGER NOT NULL,
    owner_deadline INTEGER,
    reconcile_deadline INTEGER,
    recovery TEXT CHECK (recovery IN ('launch_timeout', 'interrupted', 'cancelled', 'cancelled_before_start', 'blocked_before_start', 'duplicate_before_start')),
    stop_pending INTEGER NOT NULL DEFAULT 0 CHECK (stop_pending IN (0,1)),
    retry_after INTEGER,
    capacity_group TEXT NOT NULL DEFAULT 'local',
    settlement_timestamp INTEGER,
    settlement_sequence INTEGER,
    CHECK ((issue_id IS NULL) = (agent_launch_request IS NOT NULL)),
    CHECK ((issue_id IS NULL) = (agent_workflow IS NOT NULL)),
    CHECK ((issue_id IS NULL) = (agent_state IS NOT NULL)),
    CHECK ((issue_id IS NULL) = (agent_project IS NOT NULL)),
    FOREIGN KEY(runner,runner_credential) REFERENCES runner_credentials(runner,generation),
    UNIQUE(runner,agent_launch_request),
    CHECK ((agent_activity_cutoff IS NOT NULL) = (agent_launch_request IS NOT NULL AND execution_id IS NOT NULL)),
    CHECK ((settlement_timestamp IS NULL) = (settlement_sequence IS NULL)),
    CHECK (settlement_sequence IS NULL OR (finish IS NOT NULL OR recovery IS NOT NULL)),
    CHECK ((finish IS NULL) = (receipt IS NULL)),
    CHECK (finish IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery IS NULL OR finish IS NULL),
    CHECK ((execution_id IS NULL) = (owner_deadline IS NULL)),
    CHECK (reconcile_deadline IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery NOT IN ('launch_timeout', 'cancelled_before_start', 'blocked_before_start', 'duplicate_before_start') OR execution_id IS NULL),
    CHECK (recovery != 'interrupted' OR execution_id IS NOT NULL),
    CHECK (recovery != 'cancelled' OR issue_id IS NULL),
    CHECK (retry_after IS NULL OR recovery IS 'launch_timeout'),
    CHECK (stop_pending = 0 OR execution_id IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX one_live_issue ON runs(issue_id) WHERE finish IS NULL AND recovery IS NULL;

CREATE INDEX charged_runner_slots ON runs(runner)
    WHERE (finish IS NULL AND recovery IS NULL) OR stop_pending=1;

CREATE INDEX issue_attempts ON runs(issue_id);
CREATE INDEX shared_project_usage ON runs(agent_project,settlement_timestamp,settlement_sequence,id)
    WHERE issue_id IS NULL AND settlement_sequence IS NOT NULL;


CREATE TABLE claims (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id),
    issue_id TEXT NOT NULL REFERENCES issues(id),
    state_entry INTEGER NOT NULL CHECK(state_entry > 0),
    observed_version INTEGER NOT NULL CHECK(observed_version >= state_entry),
    request_id TEXT NOT NULL,
    route_observation TEXT,
    outcome TEXT CHECK (outcome IN ('transitioned','handed_off','revoked','expired','stalled')),
    action_intent TEXT,
    action_receipt TEXT,
    UNIQUE(run_id,request_id),
    CHECK ((outcome IS 'transitioned') = (action_intent IS NOT NULL)),
    CHECK ((action_intent IS NULL) = (action_receipt IS NULL))
) STRICT;

CREATE UNIQUE INDEX one_live_claim ON claims(issue_id) WHERE outcome IS NULL;
CREATE INDEX run_live_claims ON claims(run_id) WHERE outcome IS NULL;
CREATE INDEX claims_by_issue ON claims(issue_id);
CREATE INDEX claims_by_run ON claims(run_id,issue_id,state_entry,id);

CREATE TABLE run_logs (
    run_id TEXT NOT NULL REFERENCES runs(id),
    sequence INTEGER NOT NULL,
    chunk TEXT NOT NULL,
    PRIMARY KEY(run_id, sequence)
) STRICT;

CREATE TABLE recovery_clock (
    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
    observed INTEGER NOT NULL
) STRICT;

CREATE TABLE routing_policy (
    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
    revision INTEGER NOT NULL CHECK (revision>0),
    source TEXT
) STRICT;

CREATE TABLE restore_control (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    restore_id TEXT,
    routing_epoch TEXT NOT NULL DEFAULT '',
    runner_activity_epoch TEXT NOT NULL DEFAULT (lower(hex(randomblob(16))))
) STRICT;

CREATE TABLE pending_cancellations (
    run_id TEXT PRIMARY KEY REFERENCES runs(id),
    cancel_base_version INTEGER NOT NULL CHECK (cancel_base_version > 0),
    resume_base_version INTEGER CHECK (resume_base_version > cancel_base_version)
) STRICT;

CREATE TABLE proposals (
    child TEXT PRIMARY KEY REFERENCES issues(id), creator_run TEXT NOT NULL REFERENCES runs(id),
    request_id TEXT NOT NULL, initial_task TEXT NOT NULL,
    initial_description TEXT CHECK (initial_description IS NULL OR length(CAST(initial_description AS BLOB))<=8192),
    initial_links TEXT NOT NULL CHECK (json_valid(initial_links) AND json_type(initial_links)='array'),
    decision TEXT CHECK(decision IN ('approved','rejected')), reviewer TEXT REFERENCES instance_users(id),
    review_integration TEXT REFERENCES integration_key(id),
    CHECK ((reviewer IS NOT NULL)+(review_integration IS NOT NULL)=(decision IS NOT NULL)),
    UNIQUE(creator_run,request_id)
) STRICT;

CREATE VIEW resumable_issues AS
    SELECT i.id FROM issues i WHERE COALESCE((
        SELECT c.resume_base_version IS NOT NULL
        FROM runs r
        LEFT JOIN pending_cancellations c ON c.run_id=r.id
        WHERE r.issue_id=i.id
          AND json_extract(r.launch,'$.state_entry_version')=i.state_entry_version
          AND COALESCE(r.recovery,'') NOT IN
             ('launch_timeout','blocked_before_start','duplicate_before_start')
        ORDER BY r.rowid DESC LIMIT 1
    ),1);

-- Instance activity and issue receipts.

-- Actor identity is stable across credential and grant generations.
CREATE TABLE integration_key (
    id TEXT PRIMARY KEY,
    actor TEXT NOT NULL UNIQUE CHECK(length(actor) BETWEEN 1 AND 64),
    generation INTEGER NOT NULL CHECK(generation>=0),
    state_id TEXT NOT NULL UNIQUE,
    credential_id TEXT REFERENCES integration_key_history(credential_id),
    locator BLOB UNIQUE,
    verifier BLOB,
    CHECK((credential_id IS NULL)=(verifier IS NULL)),
    CHECK((credential_id IS NULL)=(locator IS NULL)),
    CHECK(verifier IS NULL OR length(verifier)=32),
    CHECK(locator IS NULL OR length(locator)=32)
) STRICT;

CREATE TABLE integration_key_history (
    integration_id TEXT NOT NULL REFERENCES integration_key(id),
    generation INTEGER NOT NULL CHECK(generation>0),
    sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    state_id TEXT NOT NULL UNIQUE,
    credential_id TEXT UNIQUE,
    PRIMARY KEY(integration_id,generation)
) STRICT;

CREATE TABLE activity (
    sequence INTEGER PRIMARY KEY, timestamp INTEGER NOT NULL DEFAULT (unixepoch()),
    kind TEXT NOT NULL, actor TEXT NOT NULL, issue_id TEXT REFERENCES issues(id),
    member_id TEXT REFERENCES instance_users(id) DEFERRABLE INITIALLY DEFERRED,
    run_id TEXT REFERENCES runs(id), claim_id TEXT REFERENCES claims(id),
    route_actor TEXT,
    external_credential_id TEXT REFERENCES integration_key_history(credential_id),
    route_project_id TEXT REFERENCES projects(id),
    route_grant_id TEXT REFERENCES external_project_grants(grant_id),
    workflow_state TEXT, issue_version INTEGER, action TEXT,
    from_state TEXT, from_entry_version INTEGER, workflow_revision INTEGER,
    definition_revision INTEGER REFERENCES workflow_definitions(revision),
    project_id TEXT REFERENCES projects(id),
    project_pickup_revision INTEGER,
    project_archive_revision INTEGER,
    project_default_workflow_revision INTEGER,
    -- Binds each correction event to its original comment, not to the displayed revision.
    comment_version INTEGER,
    -- The integration changes feed exposes only a coarse primary issue mutation.
    issue_change_kind TEXT GENERATED ALWAYS AS (CASE
        WHEN kind IN ('issue_created','proposal_approved') THEN 'created'
        WHEN kind IN ('issue_edited','issue_labels_added','issue_labels_removed',
                      'issue_transitioned','issue_directly_moved',
                      'comment_added','comment_edited','artifact_published','artifact_reaffirmed',
                      'blocking_relations_added','blocking_relations_removed','duplicate_changed',
                      'issue_manually_parked','issue_manual_park_cleared','issue_retry_resumed')
            THEN 'updated'
    END) VIRTUAL,
    -- Only registered instance, project, and run events may omit the issue.
    valid_subject INTEGER GENERATED ALWAYS AS (CASE
        WHEN kind IN ('member_granted','member_revoked') THEN
            member_id IS NOT NULL AND member_id<>'user' AND actor='user'
            AND issue_id IS NULL AND run_id IS NULL AND claim_id IS NULL
            AND project_id IS NULL AND definition_revision IS NULL
            AND route_actor IS NULL AND external_credential_id IS NULL
            AND workflow_state IS NULL AND issue_version IS NULL AND action IS NULL
            AND from_state IS NULL AND from_entry_version IS NULL AND workflow_revision IS NULL
        WHEN member_id IS NOT NULL THEN 0
        WHEN project_archive_revision IS NOT NULL OR kind IN ('project_archived','project_unarchived') THEN
            kind IN ('project_archived','project_unarchived') AND project_id IS NOT NULL
            AND project_archive_revision IS NOT NULL AND project_archive_revision>=2 AND length(actor)>0
            AND issue_id IS NULL AND run_id IS NULL AND claim_id IS NULL
            AND definition_revision IS NULL AND project_pickup_revision IS NULL
            AND project_default_workflow_revision IS NULL AND route_actor IS NULL AND workflow_state IS NULL
            AND issue_version IS NULL AND action IS NULL AND from_state IS NULL
            AND from_entry_version IS NULL AND workflow_revision IS NULL
        WHEN kind IN ('project_created','project_default_workflow_changed') THEN
            project_id IS NOT NULL AND project_default_workflow_revision IS NOT NULL
            AND (
                (kind='project_created' AND project_default_workflow_revision=1
                 AND ((project_id='default' AND actor='server')
                      OR (project_id<>'default' AND actor<>'server' AND length(actor)>0)))
                OR (kind='project_default_workflow_changed' AND project_default_workflow_revision>=2 AND length(actor)>0)
            )
            AND issue_id IS NULL AND run_id IS NULL AND claim_id IS NULL
            AND definition_revision IS NOT NULL AND project_pickup_revision IS NULL
            AND route_actor IS NULL AND workflow_state IS NULL
            AND issue_version IS NULL AND action IS NULL AND from_state IS NULL
            AND from_entry_version IS NULL AND workflow_revision IS NULL
        WHEN kind IN ('project_pickup_paused','project_pickup_resumed') THEN
            project_id IS NOT NULL AND project_pickup_revision IS NOT NULL
            AND project_pickup_revision>=2 AND project_default_workflow_revision IS NULL AND length(actor)>0
            AND issue_id IS NULL AND run_id IS NULL AND claim_id IS NULL
            AND definition_revision IS NULL AND route_actor IS NULL AND workflow_state IS NULL
            AND issue_version IS NULL AND action IS NULL AND from_state IS NULL
            AND from_entry_version IS NULL AND workflow_revision IS NULL
        WHEN kind='agent_registered' THEN
            project_id IS NOT NULL AND run_id IS NOT NULL AND length(actor)>0
            AND issue_id IS NULL AND claim_id IS NULL AND project_pickup_revision IS NULL
            AND project_default_workflow_revision IS NULL AND definition_revision IS NULL
            AND external_credential_id IS NULL AND route_actor IS NULL
            AND workflow_state IS NULL AND issue_version IS NULL AND action IS NULL
            AND from_state IS NULL AND from_entry_version IS NULL AND workflow_revision IS NULL
        WHEN project_id IS NOT NULL OR project_pickup_revision IS NOT NULL
            OR project_default_workflow_revision IS NOT NULL THEN 0
        WHEN kind IN ('workflow_definition_published','workflow_definition_retired') THEN
            issue_id IS NULL AND run_id IS NULL AND claim_id IS NULL
            AND (length(actor)>0 AND (actor<>'server' OR kind='workflow_definition_published'))
            AND definition_revision IS NOT NULL AND route_actor IS NULL AND workflow_state IS NULL
            AND issue_version IS NULL AND action IS NULL AND from_state IS NULL
            AND from_entry_version IS NULL AND workflow_revision IS NULL
        WHEN kind='routing_policy_replaced' THEN
            actor GLOB 'external:*'
            AND issue_id IS NULL AND run_id IS NULL AND claim_id IS NULL
            AND definition_revision IS NULL AND route_actor IS NULL AND external_credential_id IS NULL
            AND workflow_state IS NULL AND issue_version IS NULL AND action IS NULL
            AND from_state IS NULL AND from_entry_version IS NULL AND workflow_revision IS NULL
        WHEN kind IN ('integration_key_registered','integration_key_rotated','integration_key_revoked','integration_key_restored_inactive') THEN
            ((actor='user' AND kind<>'integration_key_restored_inactive')
             OR (actor='server' AND kind='integration_key_restored_inactive'))
            AND issue_id IS NULL AND run_id IS NULL AND claim_id IS NULL
            AND external_credential_id IS NULL AND definition_revision IS NULL
            AND route_actor IS NULL AND workflow_state IS NULL AND issue_version IS NULL
            AND action IS NULL AND from_state IS NULL AND from_entry_version IS NULL
            AND workflow_revision IS NULL
        WHEN kind IN ('external_project_granted','external_project_revoked') THEN
            (actor='user' OR (actor='server' AND kind='external_project_revoked'))
            AND issue_id IS NULL AND run_id IS NULL AND claim_id IS NULL
            AND definition_revision IS NULL AND route_actor IS NULL AND workflow_state IS NULL
            AND issue_version IS NULL AND action IS NULL AND from_state IS NULL
            AND from_entry_version IS NULL AND workflow_revision IS NULL
        WHEN kind IN ('context_item_updated','context_item_deleted','journal_updated')
            THEN issue_id IS NULL AND run_id IS NULL
        WHEN kind IN ('issue_manually_parked','issue_manual_park_cleared') THEN
            issue_id IS NOT NULL AND length(actor)>0 AND issue_version IS NOT NULL AND issue_version>1
            AND workflow_state IS NOT NULL AND run_id IS NULL AND claim_id IS NULL AND action IS NULL
        WHEN kind IN ('agent_started','agent_cancelled')
            THEN issue_id IS NULL AND run_id IS NOT NULL
        WHEN kind='local_stop_assumed' THEN issue_id IS NULL AND run_id IS NOT NULL AND claim_id IS NULL
        WHEN kind IN ('run_finished','local_stop_verified','log_appended')
            THEN issue_id IS NOT NULL OR run_id IS NOT NULL
        ELSE issue_id IS NOT NULL
    END) VIRTUAL,
    CHECK (
        (project_id IS NULL AND project_pickup_revision IS NULL
         AND project_default_workflow_revision IS NULL AND project_archive_revision IS NULL
         AND kind NOT IN ('project_created','project_pickup_paused',
                          'project_pickup_resumed','project_default_workflow_changed',
                          'project_archived','project_unarchived','workflow_definition_retired','agent_registered'))
         OR valid_subject
    ),
    CHECK ((member_id IS NOT NULL OR kind IN ('member_granted','member_revoked')) = 0 OR valid_subject),
    CHECK ((route_project_id IS NULL AND route_grant_id IS NULL)
        OR (route_project_id IS NOT NULL
            AND route_grant_id IS NOT NULL AND route_actor IS NOT NULL AND issue_id IS NOT NULL)),
    CHECK (claim_id IS NULL OR (issue_id IS NOT NULL AND run_id IS NOT NULL)),
    CHECK ((kind='comment_edited') = (comment_version IS NOT NULL)),
    CHECK (comment_version IS NULL OR (comment_version>1 AND issue_version IS NOT NULL
                                      AND issue_version>comment_version))
) STRICT;

CREATE TRIGGER require_activity_subject
BEFORE INSERT ON activity
WHEN NOT NEW.valid_subject OR (NEW.kind='agent_registered' AND NOT EXISTS (
    SELECT 1 FROM runs r WHERE r.id=NEW.run_id AND r.issue_id IS NULL AND r.agent_project=NEW.project_id
))
BEGIN
    SELECT RAISE(ABORT,'invalid activity subject');
END;

CREATE TABLE external_project_grants (
    integration_id TEXT NOT NULL REFERENCES integration_key(id),
    generation INTEGER NOT NULL CHECK(generation>0),
    grant_id TEXT NOT NULL UNIQUE,
    sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    key_audit_id TEXT NOT NULL REFERENCES integration_key(id),
    scope TEXT NOT NULL CHECK(scope IN ('no_projects','selected','all','revoked')),
    direct_move INTEGER NOT NULL DEFAULT 0 CHECK(direct_move IN (0,1) AND (scope<>'revoked' OR NOT direct_move)),
    create_issue INTEGER NOT NULL DEFAULT 0 CHECK(create_issue IN (0,1) AND (scope<>'revoked' OR NOT create_issue)),
    review_proposals INTEGER NOT NULL DEFAULT 0 CHECK(review_proposals IN (0,1) AND (scope<>'revoked' OR NOT review_proposals)),
    edit_context INTEGER NOT NULL DEFAULT 0 CHECK(edit_context IN (0,1) AND (scope<>'revoked' OR NOT edit_context)),
    edit_journal INTEGER NOT NULL DEFAULT 0 CHECK(edit_journal IN (0,1) AND (scope<>'revoked' OR NOT edit_journal)),
    read_projects INTEGER NOT NULL DEFAULT 0 CHECK(read_projects IN (0,1) AND (scope<>'revoked' OR NOT read_projects)),
    read_issues INTEGER NOT NULL DEFAULT 0 CHECK(read_issues IN (0,1) AND (scope<>'revoked' OR NOT read_issues)),
    read_artifacts INTEGER NOT NULL DEFAULT 0 CHECK(read_artifacts IN (0,1) AND (scope<>'revoked' OR NOT read_artifacts)),
    read_context INTEGER NOT NULL DEFAULT 0 CHECK(read_context IN (0,1) AND (scope<>'revoked' OR NOT read_context)),
    read_journals INTEGER NOT NULL DEFAULT 0 CHECK(read_journals IN (0,1) AND (scope<>'revoked' OR NOT read_journals)),
    read_shared_context INTEGER NOT NULL DEFAULT 0 CHECK(read_shared_context IN (0,1) AND (scope<>'revoked' OR NOT read_shared_context)),
    read_runs INTEGER NOT NULL DEFAULT 0 CHECK(read_runs IN (0,1) AND (scope<>'revoked' OR NOT read_runs)),
    read_usage INTEGER NOT NULL DEFAULT 0 CHECK(read_usage IN (0,1) AND (scope<>'revoked' OR NOT read_usage)),
    edit_issue INTEGER NOT NULL DEFAULT 0 CHECK(edit_issue IN (0,1) AND (scope<>'revoked' OR NOT edit_issue)),
    edit_labels INTEGER NOT NULL DEFAULT 0 CHECK(edit_labels IN (0,1) AND (scope<>'revoked' OR NOT edit_labels)),
    read_workflows INTEGER NOT NULL DEFAULT 0 CHECK(read_workflows IN (0,1) AND (scope<>'revoked' OR NOT read_workflows)),
    manage_workflows INTEGER NOT NULL DEFAULT 0 CHECK(manage_workflows IN (0,1) AND (scope<>'revoked' OR NOT manage_workflows)),
    manage_routing_policy INTEGER NOT NULL DEFAULT 0 CHECK(manage_routing_policy IN (0,1) AND (scope<>'revoked' OR NOT manage_routing_policy)),
    edit_issue_relations INTEGER NOT NULL DEFAULT 0 CHECK(edit_issue_relations IN (0,1) AND (scope<>'revoked' OR NOT edit_issue_relations)),
    park_issue INTEGER NOT NULL DEFAULT 0 CHECK(park_issue IN (0,1) AND (scope<>'revoked' OR NOT park_issue)),
    attach_artifacts INTEGER NOT NULL DEFAULT 0 CHECK(attach_artifacts IN (0,1) AND (scope<>'revoked' OR NOT attach_artifacts)),
    read_activity INTEGER NOT NULL DEFAULT 0 CHECK(read_activity IN (0,1) AND (scope<>'revoked' OR NOT read_activity)),
    PRIMARY KEY(integration_id,generation)
) STRICT;

CREATE TABLE external_project_grant_members (
    grant_id TEXT NOT NULL REFERENCES external_project_grants(grant_id),
    project_id TEXT NOT NULL REFERENCES projects(id),
    PRIMARY KEY(grant_id,project_id)
) STRICT;

-- Delegated shared workflow/policy edits do not have a project or route.
CREATE TABLE external_instance_config_audit (
    sequence INTEGER PRIMARY KEY REFERENCES activity(sequence),
    credential_id TEXT NOT NULL REFERENCES integration_key_history(credential_id),
    grant_id TEXT NOT NULL REFERENCES external_project_grants(grant_id),
    policy_revision INTEGER UNIQUE CHECK(policy_revision>1)
) STRICT;

-- Explicit integration creation does not consume a route. Preserve the
-- credential and the exact capability grant used for the initial event.
CREATE TABLE external_issue_create_audit (
    sequence INTEGER PRIMARY KEY REFERENCES activity(sequence),
    issue_id TEXT NOT NULL UNIQUE REFERENCES issues(id),
    credential_id TEXT NOT NULL REFERENCES integration_key_history(credential_id),
    grant_id TEXT NOT NULL REFERENCES external_project_grants(grant_id)
) STRICT;

-- A metadata edit uses a project capability, not a route. The activity
-- records the credential; this binds it to the exact grant used by the edit.
-- Store explicitly supplied endpoints separately from derived related activity.
CREATE TABLE external_issue_graph_audit (
    sequence INTEGER PRIMARY KEY REFERENCES activity(sequence),
    grant_id TEXT NOT NULL REFERENCES external_project_grants(grant_id),
    blocker_issue TEXT REFERENCES issues(id),
    old_target TEXT REFERENCES issues(id),
    new_target TEXT REFERENCES issues(id),
    revoked_claim TEXT UNIQUE REFERENCES claims(id),
    CHECK(old_target IS NULL OR new_target IS NULL OR old_target<>new_target)
) STRICT;

CREATE TABLE external_issue_metadata_audit (
    sequence INTEGER PRIMARY KEY REFERENCES activity(sequence),
    grant_id TEXT NOT NULL REFERENCES external_project_grants(grant_id)
) STRICT;

-- A named integration can decide quarantine without consuming a workflow route.
CREATE TABLE external_proposal_review_audit (
    sequence INTEGER PRIMARY KEY REFERENCES activity(sequence),
    child TEXT NOT NULL UNIQUE REFERENCES proposals(child),
    credential_id TEXT NOT NULL REFERENCES integration_key_history(credential_id),
    grant_id TEXT NOT NULL REFERENCES external_project_grants(grant_id)
) STRICT;

-- Identify the grant and key in force for a project context or journal write.
CREATE TABLE external_maintenance_audit (
    sequence INTEGER PRIMARY KEY REFERENCES activity(sequence),
    credential_id TEXT NOT NULL REFERENCES integration_key_history(credential_id),
    grant_id TEXT NOT NULL REFERENCES external_project_grants(grant_id)
) STRICT;

-- A direct override is not a routing action. Record its actual source graph
-- and immutable authorization separately from the normal transition fields.
CREATE TABLE direct_move_audit (
    sequence INTEGER PRIMARY KEY REFERENCES activity(sequence),
    issue_id TEXT NOT NULL REFERENCES issues(id),
    source_revision INTEGER NOT NULL REFERENCES workflow_definitions(revision),
    revoked_claim TEXT UNIQUE REFERENCES claims(id),
    external_credential TEXT REFERENCES integration_key_history(credential_id),
    external_grant TEXT REFERENCES external_project_grants(grant_id),
    member_credential BLOB REFERENCES member_credentials(locator),
    member_key_through INTEGER CHECK(member_key_through>=0),
    deployment_credential BLOB CHECK(length(deployment_credential)=32),
    deployment_key_through INTEGER CHECK(deployment_key_through>=0),
    CHECK((external_credential IS NULL) = (external_grant IS NULL)),
    CHECK((member_credential IS NULL) = (member_key_through IS NULL)),
    CHECK((deployment_credential IS NULL) = (deployment_key_through IS NULL)),
    CHECK((external_credential IS NOT NULL)+(member_credential IS NOT NULL)
                           +(deployment_credential IS NOT NULL)<=1)
) STRICT;
CREATE INDEX direct_move_issue_history ON direct_move_audit(issue_id,sequence);

CREATE UNIQUE INDEX project_archive_activity ON activity(project_id,project_archive_revision)
    WHERE project_archive_revision IS NOT NULL;

CREATE UNIQUE INDEX project_pickup_activity ON activity(project_id,project_pickup_revision)
    WHERE project_pickup_revision IS NOT NULL;

CREATE UNIQUE INDEX project_default_workflow_activity ON activity(project_id,project_default_workflow_revision)
    WHERE project_default_workflow_revision IS NOT NULL;

CREATE INDEX direct_claim_revocation ON activity(claim_id,actor)
    WHERE kind='claim_revoked';

CREATE INDEX activity_claim_start ON activity(claim_id) WHERE kind='issue_claimed';

CREATE UNIQUE INDEX workflow_definition_publication ON activity(definition_revision)
    WHERE kind='workflow_definition_published';

CREATE INDEX transition_by_run ON activity(issue_id,run_id) WHERE kind='issue_transitioned';

CREATE TABLE activity_related (
    sequence INTEGER NOT NULL REFERENCES activity(sequence), issue_id TEXT NOT NULL REFERENCES issues(id),
    kind TEXT NOT NULL, workflow_state TEXT, issue_version INTEGER NOT NULL, run_id TEXT REFERENCES runs(id), definition_revision INTEGER REFERENCES workflow_definitions(revision),
    PRIMARY KEY(issue_id,sequence)
) STRICT;

CREATE INDEX actor_activity_sequence ON activity_related(sequence, issue_id);

CREATE INDEX issue_change_birth ON activity(issue_id,sequence) WHERE issue_change_kind='created';

-- Project and per-issue consumers seek only their own public changes.
CREATE TABLE issue_change_log (
    project_id TEXT NOT NULL REFERENCES projects(id),
    sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    issue_id TEXT NOT NULL REFERENCES issues(id),
    kind TEXT NOT NULL CHECK(kind IN ('created','updated')),
    PRIMARY KEY(project_id,sequence)
) STRICT;
CREATE INDEX issue_changes_by_issue ON issue_change_log(project_id,issue_id,sequence);

-- Authenticate public birth against the issue's durable creation/review,
-- not just a raw event label. A pending or rejected proposal cannot be born.
CREATE VIEW public_issue_birth AS
SELECT a.issue_id,a.sequence
FROM activity a
JOIN issues i ON i.id=a.issue_id
JOIN workflow_definitions graph ON graph.revision=a.definition_revision
JOIN workflow_states state ON (state.revision,state.id)=(graph.revision,a.workflow_state)
LEFT JOIN proposals p ON p.child=i.id
LEFT JOIN integration_key creator ON creator.id=i.create_integration
LEFT JOIN integration_key reviewer ON reviewer.id=p.review_integration
WHERE a.issue_change_kind='created'
  AND a.issue_version BETWEEN 1 AND i.version AND i.workflow_state IS NOT NULL
  AND i.state_entry_version IS NOT NULL
  AND a.run_id IS NULL AND a.claim_id IS NULL
  AND NOT EXISTS (
      SELECT 1 FROM activity duplicate WHERE duplicate.issue_id=a.issue_id
          AND duplicate.issue_change_kind='created' AND duplicate.sequence<>a.sequence
  )
  AND (
      (a.kind='issue_created' AND p.child IS NULL AND a.issue_version=1
       AND a.actor=coalesce('external:'||creator.actor,i.create_actor)
       AND NOT EXISTS (
           SELECT 1 FROM activity origin WHERE origin.issue_id=a.issue_id AND origin.kind='issue_proposed'
       ))
      OR
      (a.kind='proposal_approved' AND p.decision='approved' AND a.issue_version>1
       AND a.workflow_state=graph.initial
       AND a.actor=coalesce('external:'||reviewer.actor,p.reviewer)
       AND EXISTS (
           SELECT 1 FROM activity origin
           JOIN workflow_definitions original ON original.revision=origin.definition_revision
           WHERE origin.issue_id=a.issue_id AND origin.kind='issue_proposed'
             AND origin.sequence<a.sequence AND origin.issue_version=1 AND origin.workflow_state IS NULL
             AND origin.actor=p.creator_run AND origin.run_id=p.creator_run
             AND original.workflow_id=graph.workflow_id
       )
       AND (SELECT count(*) FROM activity origin WHERE origin.issue_id=a.issue_id AND origin.kind='issue_proposed')=1
       AND NOT EXISTS (
           SELECT 1 FROM activity reject WHERE reject.issue_id=a.issue_id
               AND reject.kind='proposal_rejected'
       ))
  );

CREATE VIEW public_issue_change_projection AS
SELECT i.project_id,a.sequence,i.id AS issue_id,a.issue_change_kind AS kind
FROM activity a JOIN issues i ON i.id=a.issue_id
WHERE a.issue_change_kind IS NOT NULL AND EXISTS (
    SELECT 1 FROM public_issue_birth birth
    WHERE birth.issue_id=a.issue_id AND (
        (a.issue_change_kind='created' AND birth.sequence=a.sequence)
        OR (a.issue_change_kind='updated' AND birth.sequence<a.sequence)
    )
);

CREATE INDEX pickup_clock_floor ON issues(pickup_since) WHERE pickup_since>0;
CREATE INDEX launch_candidates_by_wait ON issues(project_id,workflow_id,workflow_state,pickup_since,id)
    WHERE manually_parked=0 AND duplicate_of IS NULL AND strikes<3;
CREATE TRIGGER end_claimed_pickup_wait AFTER INSERT ON claims
BEGIN
    UPDATE issues SET pickup_since=0 WHERE id=NEW.issue_id AND pickup_since<>0;
END;

CREATE INDEX live_run_coverage ON runs(agent_project,agent_workflow,agent_state)
    WHERE issue_id IS NULL AND finish IS NULL AND recovery IS NULL;
CREATE INDEX launch_claim_times ON activity(run_id,kind,timestamp)
    WHERE kind IN ('agent_registered','issue_claimed');
CREATE INDEX issues_availability_tail ON issues(workflow_id,workflow_state,project_id,number)
    WHERE manually_parked=0;

CREATE INDEX project_agent_candidates ON issues(project_id,number) WHERE manually_parked=0;

CREATE INDEX proposed_issue_activity ON activity(issue_id,sequence) WHERE kind='issue_proposed';
CREATE INDEX rejected_issue_activity ON activity(issue_id) WHERE kind='proposal_rejected';
CREATE INDEX agent_start_activity ON activity(run_id,sequence) WHERE kind='agent_started';
CREATE INDEX shared_run_registration ON activity(run_id,sequence) WHERE kind='agent_registered';
CREATE INDEX project_run_registration ON activity(project_id,sequence) WHERE kind='agent_registered';

CREATE INDEX issue_execution_history ON activity(issue_id,sequence)
    WHERE kind IN ('issue_manually_parked','issue_manual_park_cleared');

CREATE INDEX usage_settlement_time ON runs(agent_project,runner_user,settlement_timestamp,settlement_sequence,id,issue_id)
    WHERE issue_id IS NULL AND settlement_sequence IS NOT NULL;

CREATE TRIGGER capture_activity_definition
AFTER INSERT ON activity
WHEN NEW.issue_id IS NOT NULL AND NOT (NEW.kind='route_exited' AND NEW.definition_revision IS NOT NULL)
BEGIN
    UPDATE activity SET definition_revision=
        (SELECT h.revision FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id WHERE i.id=NEW.issue_id)
    WHERE sequence=NEW.sequence;
    -- A public birth needs the exact definition just captured above. Keep
    -- projection in the same trigger rather than depending on trigger order.
    INSERT INTO issue_change_log(project_id,sequence,issue_id,kind)
    SELECT project_id,sequence,issue_id,kind FROM public_issue_change_projection
        WHERE sequence=NEW.sequence AND NEW.issue_change_kind IS NOT NULL;
END;

CREATE TRIGGER capture_related_definition
AFTER INSERT ON activity_related
BEGIN
    UPDATE activity_related SET definition_revision=
        (SELECT h.revision FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id WHERE i.id=NEW.issue_id)
    WHERE issue_id=NEW.issue_id AND sequence=NEW.sequence;
END;

CREATE TABLE issue_comments (
    issue_id TEXT NOT NULL REFERENCES issues(id),
    issue_version INTEGER NOT NULL CHECK (issue_version > 1),
    sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    request_id TEXT NOT NULL UNIQUE,
    base_version INTEGER CHECK (base_version > 0 AND issue_version = base_version+1),
    body TEXT NOT NULL CHECK (length(CAST(body AS BLOB)) BETWEEN 1 AND 4096),
    PRIMARY KEY (issue_id,issue_version)
) STRICT;

CREATE TABLE issue_comment_edits (
    issue_id TEXT NOT NULL,
    comment_version INTEGER NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 2),
    issue_version INTEGER NOT NULL CHECK (issue_version > comment_version),
    sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    request_id TEXT NOT NULL UNIQUE,
    body TEXT NOT NULL CHECK (length(CAST(body AS BLOB)) BETWEEN 1 AND 4096),
    PRIMARY KEY (issue_id,comment_version,revision),
    UNIQUE (issue_id,issue_version),
    FOREIGN KEY (issue_id,comment_version) REFERENCES issue_comments(issue_id,issue_version)
) STRICT;

-- Artifacts and guidance.

CREATE TABLE artifact_blobs (
    sha256 BLOB PRIMARY KEY CHECK(length(sha256)=32),
    content BLOB NOT NULL CHECK(length(content)<=65536)
) STRICT;

CREATE TABLE artifact_versions (
    id TEXT PRIMARY KEY,
    issue TEXT NOT NULL REFERENCES issues(id),
    name TEXT NOT NULL,
    request_id TEXT,
    base_version INTEGER NOT NULL CHECK(base_version>0),
    state_entry_version INTEGER,
    sha256 BLOB NOT NULL REFERENCES artifact_blobs(sha256),
    publication_sequence INTEGER UNIQUE REFERENCES activity(sequence),
    kind TEXT NOT NULL DEFAULT 'file' CHECK(kind IN ('text','link','pull_request','file')),
    content_type TEXT CHECK(length(content_type) BETWEEN 1 AND 128),
    version INTEGER NOT NULL CHECK(version>0),
    CHECK(kind IN ('text','file') OR content_type IS NULL),
    CHECK(kind <> 'text' OR content_type IS NOT NULL),
    CHECK ((request_id IS NULL) = (publication_sequence IS NULL)),
    UNIQUE(issue,request_id),
    UNIQUE(issue,name,base_version),
    UNIQUE(issue,name,version)
) STRICT;

CREATE TABLE artifact_folders (
    id TEXT PRIMARY KEY,
    issue TEXT NOT NULL REFERENCES issues(id),
    name TEXT NOT NULL,
    request_id TEXT,
    base_version INTEGER NOT NULL CHECK(base_version>0),
    state_entry_version INTEGER,
    manifest_sha256 BLOB NOT NULL CHECK(length(manifest_sha256)=32),
    version INTEGER NOT NULL CHECK(version>0),
    publication_sequence INTEGER UNIQUE REFERENCES activity(sequence),
    CHECK ((request_id IS NULL) = (publication_sequence IS NULL)),
    UNIQUE(issue,request_id),
    UNIQUE(issue,name,base_version),
    UNIQUE(issue,name,version)
) STRICT;

CREATE TABLE artifact_folder_members (
    folder TEXT NOT NULL REFERENCES artifact_folders(id),
    path TEXT NOT NULL,
    bytes INTEGER NOT NULL CHECK(bytes BETWEEN 0 AND 65536),
    sha256 BLOB NOT NULL REFERENCES artifact_blobs(sha256),
    PRIMARY KEY(folder,path)
) STRICT;

-- Reaffirmation requests are scoped to the issue and share a namespace across
-- artifact kinds. Ordinary uploads keep their existing request namespaces.
CREATE TABLE artifact_reaffirmations (
    issue TEXT NOT NULL REFERENCES issues(id),
    request_id TEXT NOT NULL,
    sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    file_id TEXT UNIQUE REFERENCES artifact_versions(id),
    source_file TEXT REFERENCES artifact_versions(id),
    folder_id TEXT UNIQUE REFERENCES artifact_folders(id),
    source_folder TEXT REFERENCES artifact_folders(id),
    PRIMARY KEY(issue,request_id),
    CHECK((file_id IS NOT NULL) = (source_file IS NOT NULL)),
    CHECK((folder_id IS NOT NULL) = (source_folder IS NOT NULL)),
    CHECK((file_id IS NOT NULL) <> (folder_id IS NOT NULL))
) STRICT;

CREATE INDEX artifact_visit_history ON activity(issue_id,issue_version)
    WHERE kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved');

CREATE TABLE transition_evidence (
    sequence INTEGER NOT NULL REFERENCES activity(sequence),
    position INTEGER NOT NULL CHECK(position BETWEEN 0 AND 15),
    issue TEXT NOT NULL REFERENCES issues(id),
    file_id TEXT REFERENCES artifact_versions(id),
    folder_id TEXT REFERENCES artifact_folders(id),
    PRIMARY KEY(sequence,position),
    CHECK((file_id IS NULL) <> (folder_id IS NULL))
) STRICT;

CREATE INDEX evidence_by_issue ON transition_evidence(issue,sequence);

CREATE TABLE prompt_versions (
    sequence INTEGER PRIMARY KEY,
    item TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision > 0),
    workflow_id TEXT REFERENCES workflow_heads(id), state TEXT, name TEXT NOT NULL, body TEXT,
    CHECK((workflow_id IS NULL) = (state IS NULL)),
    UNIQUE(item,revision)
) STRICT;

CREATE TABLE journal_entries (
    workflow_id TEXT NOT NULL REFERENCES workflow_heads(id), state TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision > 0),
    run_id TEXT NOT NULL REFERENCES runs(id), request_id TEXT NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY(workflow_id,state,revision), UNIQUE(run_id,request_id)
) STRICT;

-- Scoped launch context and live project/state journals.

CREATE TABLE context_items (
    id TEXT PRIMARY KEY CHECK (
        length(id) = 36
        AND id GLOB '[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'
        AND id != '00000000-0000-0000-0000-000000000000'
    ),
    kind TEXT NOT NULL CHECK (kind IN ('prompt', 'skill', 'repository', 'env'))
) STRICT;

CREATE TABLE context_item_versions (
    item_id TEXT NOT NULL REFERENCES context_items(id),
    revision INTEGER NOT NULL CHECK (revision > 0),
    activity_sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    project_id TEXT CHECK (
        project_id IS NULL OR (length(project_id) BETWEEN 1 AND 64 AND project_id NOT GLOB '*[^a-z0-9_-]*')
    ),
    state_id TEXT CHECK (
        state_id IS NULL OR (
            length(state_id) = 36
            AND state_id GLOB '[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'
            AND state_id != '00000000-0000-0000-0000-000000000000'
        )
    ),
    position INTEGER NOT NULL DEFAULT 0,
    name TEXT NOT NULL CHECK (length(trim(name)) > 0 AND length(CAST(name AS BLOB)) <= 128),
    required INTEGER NOT NULL DEFAULT 1 CHECK (required IN (0, 1)),
    content_bytes INTEGER CHECK (content_bytes IS NULL OR content_bytes >= 0),
    payload TEXT,
    CHECK (revision > 1 OR payload IS NOT NULL),
    CHECK ((payload IS NULL) = (content_bytes IS NULL)),
    CHECK (payload IS NOT NULL OR required = 1),
    PRIMARY KEY (item_id, revision)
) STRICT;

CREATE INDEX context_versions_cutoff ON context_item_versions(item_id, activity_sequence, revision);
CREATE INDEX context_versions_scope ON context_item_versions(project_id, state_id, activity_sequence);

CREATE TABLE journals (
    project_id TEXT NOT NULL CHECK (length(project_id) BETWEEN 1 AND 64 AND project_id NOT GLOB '*[^a-z0-9_-]*'),
    state_id TEXT NOT NULL CHECK (
        length(state_id) = 36
        AND state_id GLOB '[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'
        AND state_id != '00000000-0000-0000-0000-000000000000'
    ),
    version INTEGER NOT NULL CHECK (version > 0),
    activity_sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    body TEXT NOT NULL CHECK (length(CAST(body AS BLOB)) <= 65536),
    PRIMARY KEY (project_id, state_id)
) STRICT;

CREATE TABLE journal_versions (
    project_id TEXT NOT NULL CHECK (length(project_id) BETWEEN 1 AND 64 AND project_id NOT GLOB '*[^a-z0-9_-]*'),
    state_id TEXT NOT NULL CHECK (
        length(state_id) = 36
        AND state_id GLOB '[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'
        AND state_id != '00000000-0000-0000-0000-000000000000'
    ),
    version INTEGER NOT NULL CHECK (version > 0),
    activity_sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    operation TEXT NOT NULL CHECK (operation IN ('append', 'rewrite')),
    actor TEXT NOT NULL CHECK (length(trim(actor)) > 0 AND length(CAST(actor AS BLOB)) <= 128),
    request_id TEXT NOT NULL CHECK (
        length(request_id) = 36
        AND request_id GLOB '[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'
        AND request_id != '00000000-0000-0000-0000-000000000000'
    ),
    base_version INTEGER CHECK (base_version IS NULL OR base_version >= 0),
    appended_entry TEXT CHECK (
        appended_entry IS NULL OR (length(trim(appended_entry)) > 0 AND length(CAST(appended_entry AS BLOB)) <= 8192)
    ),
    body TEXT NOT NULL CHECK (length(CAST(body AS BLOB)) <= 65536),
    CHECK ((operation = 'append') = (appended_entry IS NOT NULL)),
    CHECK ((operation = 'append') = (base_version IS NULL)),
    CHECK (base_version IS NULL OR version = base_version + 1),
    PRIMARY KEY (project_id, state_id, version),
    UNIQUE (project_id, state_id, request_id),
    FOREIGN KEY (project_id, state_id) REFERENCES journals(project_id, state_id)
) STRICT;

-- Starter workflow and instance control rows.
INSERT INTO recovery_clock VALUES (1,0);
INSERT INTO restore_control(singleton,restore_id) VALUES (1,NULL);

CREATE INDEX consent_history ON activity(issue_id,actor,sequence DESC)
    WHERE kind IN ('issue_runner_opted_in','issue_runner_opted_out');

-- One optional binding for a registry-managed file. Standalone schema
-- fixtures have no binding. A swapped file must not acquire another owner.
CREATE TABLE deployment_instance_binding (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    deployment_id TEXT NOT NULL,
    file_id TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    owner_id TEXT NOT NULL
) STRICT;

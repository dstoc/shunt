ALTER TABLE runs ADD COLUMN settlement_timestamp INTEGER;
ALTER TABLE runs ADD COLUMN settlement_sequence INTEGER
    CHECK ((settlement_timestamp IS NULL) = (settlement_sequence IS NULL))
    CHECK (settlement_sequence IS NULL OR (finish IS NOT NULL OR recovery IS NOT NULL));

-- Only terminal projections identify the event at which a run settled. An
-- ordinary run-authored relation may also reference the same issue and run.
WITH anchors(run_id, timestamp, sequence) AS (
    SELECT r.id,a.timestamp,a.sequence
    FROM activity a JOIN runs r ON r.id=a.run_id AND r.issue_id=a.issue_id
    WHERE (a.kind='run_finished' AND (r.finish IS NOT NULL OR r.recovery IN ('launch_timeout','interrupted')))
       OR (a.kind='run_cancelled_before_start' AND r.recovery='cancelled_before_start')
       OR (a.kind IN ('run_blocked_before_start','duplicate_changed')
           AND r.recovery IN ('blocked_before_start','duplicate_before_start'))
    UNION ALL
    SELECT r.id,a.timestamp,a.sequence
    FROM activity_related p
    JOIN activity a ON a.sequence=p.sequence
    JOIN runs r ON r.id=p.run_id AND r.issue_id=p.issue_id
    WHERE (a.actor='user' AND r.recovery IN ('blocked_before_start','duplicate_before_start')
           AND ((a.kind='duplicate_changed' AND p.kind IN ('duplicate_changed','blocker_resolution_changed'))
                OR (a.kind='issue_created' AND p.kind='blocking_relations_added')))
       OR (p.kind='blocker_reopened' AND r.recovery='blocked_before_start'
           AND a.kind='issue_transitioned' AND a.actor='external:tracer' AND a.run_id IS NULL
           AND a.issue_id<>p.issue_id AND EXISTS (
               SELECT 1 FROM workflow_edges e JOIN workflow_states s
                 ON (s.revision,s.id)=(e.revision,e.source)
               WHERE (e.revision,e.source,e.action,e.destination)=
                     (a.workflow_revision,a.from_state,a.action,a.workflow_state)
                 AND s.kind='terminal' AND e.external))
), exact AS (
    SELECT run_id,timestamp,sequence FROM anchors GROUP BY run_id HAVING count(*)=1
)
UPDATE runs SET settlement_timestamp=exact.timestamp, settlement_sequence=exact.sequence
FROM exact WHERE runs.id=exact.run_id;

CREATE INDEX usage_settlement_time ON runs(settlement_timestamp,settlement_sequence,id)
    WHERE settlement_sequence IS NOT NULL;

-- Register in bootstrap_schema after schema.sql. The claims outcome CHECK
-- must include 'handed_off' alongside the existing terminal outcomes.
-- The transition-only action receipt CHECK stays unchanged. Proposals validate
-- requested_state against the claimed issue's workflow, so remove the old
-- two-state CHECK on proposals.requested_state and keep its NOT NULL constraint.
-- Add requested_state_input TEXT to proposals. NULL records an omitted request;
-- requested_state is the resolved destination used at approval.
CREATE TABLE claim_handoffs (
    claim_id TEXT PRIMARY KEY NOT NULL REFERENCES claims(id),
    base_version INTEGER NOT NULL CHECK (base_version > 0),
    blockers TEXT NOT NULL
) STRICT;

use super::*;

pub(super) fn selection(db: &Connection, issue: &str) -> Result<Option<ReviewEvidence>> {
    let row: Option<(String, Option<String>, Option<i64>,String)> = db.query_row(
        "SELECT r.name,s.artifact_version,s.submission_version,r.kind
         FROM issues i JOIN review_requirements r ON (r.revision,r.state)=(i.workflow_revision,i.workflow_state)
         LEFT JOIN review_submissions s ON (s.issue,s.revision,s.entry)=(i.id,r.revision,i.state_entry_version)
         WHERE i.id=? ORDER BY s.submission_version DESC LIMIT 1",
        [issue],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    ).optional()?;
    row.map(|(name, version, submitted, kind)| {
        let selected = version
            .zip(submitted)
            .map(|(version, submission_version)| {
                Ok::<_, Error>(SubmittedEvidence {
                    version_id: parse_id(&version)?,
                    submission_version,
                })
            })
            .transpose()?;
        Ok(ReviewEvidence {
            kind,
            name,
            selected,
        })
    })
    .transpose()
}

pub(super) fn on_upload(
    tx: &Transaction<'_>,
    issue: &str,
    kind: &str,
    name: &str,
    version: &str,
    issue_version: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO review_submissions(issue,revision,entry,submission_version,artifact_version,kind)
         SELECT i.id,r.revision,i.state_entry_version,?4,?3,r.kind FROM issues i
         JOIN review_requirements r ON (r.revision,r.state)=(i.workflow_revision,i.workflow_state)
         WHERE i.id=?1 AND r.name=?2 AND r.kind=?5",
        params![issue, name, version, issue_version,kind],
    )?;
    Ok(())
}

pub(super) fn accepted(
    tx: &Transaction<'_>,
    issue: &str,
    revision: u32,
    entry: i64,
    selected: SubmittedEvidence,
    accepted_version: i64,
    actor: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO review_acceptances VALUES(?,?,?,?,?,?)",
        params![
            issue,
            revision,
            entry,
            selected.submission_version,
            accepted_version,
            actor
        ],
    )?;
    Ok(())
}

impl Store {
    pub fn reaffirm_evidence(
        &mut self,
        user: &str,
        issue: Uuid,
        body: ReaffirmEvidence,
    ) -> Result<SubmittedEvidence> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let issue = issue.to_string();
        let request = body.request_id.to_string();
        let tx = self.db.transaction()?;
        let previous: Option<(i64, String, i64)> = tx.query_row(
            "SELECT entry,artifact_version,submission_version FROM review_submissions WHERE issue=? AND request_id=?",
            params![issue, request],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
        ).optional()?;
        let version_id = body.version_id.to_string();
        if let Some((entry, previous_version, submitted)) = previous {
            if entry != body.state_entry_version
                || previous_version != version_id
                || submitted - 1 != body.base_version
            {
                return Err(Error::Conflict(
                    "request ID already used for a different reaffirmation",
                ));
            }
            return Ok(SubmittedEvidence {
                version_id: body.version_id,
                submission_version: submitted,
            });
        }
        let gate: Option<(u32, i64, i64)> = tx.query_row(
            "SELECT r.revision,i.state_entry_version,i.version FROM issues i
             JOIN review_requirements r ON (r.revision,r.state)=(i.workflow_revision,i.workflow_state)
             JOIN review_artifact_versions f ON f.kind=r.kind AND f.issue=i.id AND f.name=r.name
             WHERE i.id=? AND f.id=?",
            params![issue, version_id],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
        ).optional()?;
        let (revision, entry, version) = gate.ok_or(Error::Conflict(
            "artifact does not qualify for the current Review",
        ))?;
        if (entry, version) != (body.state_entry_version, body.base_version) {
            return Err(Error::Conflict("stale Review entry or issue version"));
        }
        let submission_version = version
            .checked_add(1)
            .ok_or(Error::Conflict("issue version exhausted"))?;
        tx.execute(
            "INSERT INTO review_submissions(issue,revision,entry,submission_version,artifact_version,request_id,kind) SELECT ?1,?2,?3,?4,?5,?6,kind FROM review_requirements WHERE revision=?2",
            params![
                issue,
                revision,
                entry,
                submission_version,
                version_id,
                request
            ],
        )?;
        tx.execute(
            "UPDATE issues SET version=? WHERE id=?",
            params![submission_version, issue],
        )?;
        event(&tx, "evidence_reaffirmed", "user", &issue, None)?;
        tx.commit()?;
        Ok(SubmittedEvidence {
            version_id: body.version_id,
            submission_version,
        })
    }

    pub fn evidence_acceptance(
        &self,
        user: &str,
        issue: Uuid,
        entry: i64,
    ) -> Result<EvidenceAcceptance> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let (revision, submission_version, version, accepted_version, actor,kind) = self.db.query_row(
            "SELECT a.revision,a.submission_version,s.artifact_version,a.accepted_version,a.actor,s.kind
             FROM review_acceptances a JOIN review_submissions s USING(issue,revision,entry,submission_version)
             WHERE a.issue=? AND a.entry=?",
            params![issue.to_string(), entry],
            |r| Ok((r.get(0)?,r.get(1)?,r.get::<_,String>(2)?,r.get(3)?,r.get(4)?,r.get(5)?)),
        ).optional()?.ok_or(Error::Missing)?;
        Ok(EvidenceAcceptance {
            kind,
            workflow_revision: revision,
            state_entry_version: entry,
            submission: SubmittedEvidence {
                version_id: parse_id(&version)?,
                submission_version,
            },
            accepted_version,
            actor,
        })
    }
}

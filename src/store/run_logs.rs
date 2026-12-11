use super::*;
use crate::run_logs::LogStatus;

const PAGE_SIZE: usize = 8;

pub(crate) struct LogHead {
    pub(crate) last: u32,
    pub(crate) status: LogStatus,
}

impl Store {
    pub(crate) fn run_log_head(&self, key: &str, run: Uuid) -> Result<LogHead> {
        let principal = execution_access::direct_principal(&self.db, &self.keys, key)?;
        let (last, settled, status) = self
            .db
            .query_row(
                "SELECT coalesce((SELECT max(sequence) FROM run_logs WHERE run_id=r.id),0),
                    settlement_sequence IS NOT NULL, json_extract(finish,'$.log_status')
             FROM runs r WHERE r.id=? AND r.issue_id IS NULL
               AND r.runner IN (SELECT id FROM runners WHERE owner=?)",
                params![run.to_string(), principal.id()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, Option<String>>(2)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let status = match (settled, status.as_deref(), last) {
            (false, _, _) => LogStatus::Active,
            (_, Some("complete"), _) => LogStatus::Complete,
            (_, Some("truncated"), _) => LogStatus::Truncated,
            (_, _, 0) => LogStatus::Missing,
            _ => LogStatus::Unknown,
        };
        Ok(LogHead { last, status })
    }

    pub(crate) fn run_log_page(
        &self,
        key: &str,
        run: Uuid,
        after: u32,
        until: Option<u32>,
    ) -> Result<(LogHead, Vec<LogChunk>)> {
        let mut head = self.run_log_head(key, run)?;
        // Legacy finishes lack log_status. Check the whole bounded run only
        // on the terminal page, including chunks before the reader's cursor.
        if head.status == LogStatus::Unknown
            && after == head.last
            && self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM run_logs
                 WHERE run_id=? AND json_extract(chunk,'$.truncated')=1)",
                [run.to_string()],
                |row| row.get::<_, bool>(0),
            )?
        {
            head.status = LogStatus::Truncated;
        }
        let upper = until.unwrap_or(head.last);
        let mut stmt = self.db.prepare(
            "SELECT chunk FROM run_logs WHERE run_id=? AND sequence>? AND sequence<=?
             ORDER BY sequence LIMIT ?",
        )?;
        let rows = stmt.query_map(params![run.to_string(), after, upper, PAGE_SIZE], |r| {
            r.get::<_, String>(0)
        })?;
        let page = rows
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect::<Result<_>>()?;
        Ok((head, page))
    }
}

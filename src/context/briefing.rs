//! Immutable, versioned templates. Keep past revisions for admitted runs.
use std::fmt::Write;

use super::{ContextScope, PromptSource, ResolvedPrompt};

pub const CURRENT_REVISION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunBriefing {
    revision: u32,
    pub(super) body: String,
}

impl RunBriefing {
    pub fn render(
        revision: u32,
        project: &str,
        workflow_id: &str,
        workflow: &str,
        state_id: &str,
        state: &str,
    ) -> Result<Self, &'static str> {
        let mut body = match revision {
            1 | 2 => format!(
                include_str!("run-briefing-v1.txt"),
                project = quoted(project),
                workflow = field(revision, workflow, workflow_id, "Workflow ID"),
                state = field(revision, state, state_id, "State ID")
            ),
            _ => return Err("unsupported run briefing revision"),
        };
        body.pop(); // Exclude the template file's final newline from the instruction budget.
        Ok(Self { revision, body })
    }

    pub fn revision(&self) -> u32 {
        self.revision
    }

    pub fn body(&self) -> &str {
        &self.body
    }

    pub(super) fn metadata(&self) -> ResolvedPrompt {
        ResolvedPrompt {
            name: "Shunt run briefing".into(),
            source: PromptSource::Builtin {
                builtin: BuiltinPrompt::RunBriefing,
                revision: self.revision,
                scope: ContextScope::Global,
                position: 0,
            },
            required: true,
            bytes: self.body.len(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinPrompt {
    RunBriefing,
}

// Reuse the v1 instruction text byte-for-byte. Only v2 includes stable IDs;
// archived admissions with v1 metadata retain their original byte counts.
fn field(revision: u32, name: &str, id: &str, label: &str) -> String {
    if revision == 1 {
        quoted(name)
    } else {
        format!("{}\n{label}: {}", quoted(name), quoted(id))
    }
}

// JSON quotes delimit names; also escape C1 controls and Unicode line separators,
// which JSON allows literally but a terminal or a prompt could display as new lines.
fn quoted(s: &str) -> String {
    let mut result = String::new();
    for ch in serde_json::to_string(s)
        .expect("strings are serializable")
        .chars()
    {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            write!(result, "\\u{:04x}", ch as u32).expect("String writes cannot fail");
        } else {
            result.push(ch);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_v1_with_quoted_scope_names_and_no_credentials() {
        let briefing = RunBriefing::render(
            1,
            "default",
            "wf-id",
            "Workflow \"A\"\nline\u{2028}sep\u{2029}c1\u{0085}",
            "state-id",
            "Implement",
        )
        .unwrap();
        assert_eq!(briefing.revision(), 1);
        assert!(!briefing.body().contains("Workflow ID:"));
        assert!(briefing.body().contains("Project ID: \"default\"\n"));
        assert!(
            briefing
                .body()
                .contains("Workflow: \"Workflow \\\"A\\\"\\nline\\u2028sep\\u2029c1\\u0085\"\n")
        );
        assert!(briefing.body().contains("State: \"Implement\"\n"));
        assert!(!briefing.body().ends_with('\n'));
        assert!(briefing.body().contains("`shunt issue queue`"));
        let lower = briefing.body().to_ascii_lowercase();
        for forbidden in [
            "credential",
            "token",
            "api_key",
            "shunt_agent_cli",
            "bearer",
        ] {
            assert!(
                !lower.contains(forbidden),
                "unexpected {forbidden} in briefing"
            );
        }
    }

    #[test]
    fn rejects_unsupported_briefing_revisions() {
        assert!(
            RunBriefing::render(0, "default", "wf-id", "Starter", "state-id", "Implement").is_err()
        );
        assert!(
            RunBriefing::render(
                CURRENT_REVISION + 1,
                "default",
                "wf-id",
                "Starter",
                "state-id",
                "Implement"
            )
            .is_err()
        );
    }
}

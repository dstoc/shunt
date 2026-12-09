//! Immutable, versioned templates. Keep past revisions for admitted runs.
use std::fmt::Write;

use super::{ContextScope, PromptSource, ResolvedPrompt};

pub const CURRENT_REVISION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunBriefing {
    revision: u32,
    pub(super) body: String,
}

impl RunBriefing {
    pub fn render(
        revision: u32,
        project: &str,
        workflow: &str,
        state: &str,
    ) -> Result<Self, &'static str> {
        let mut body = match revision {
            1 => format!(
                include_str!("run-briefing-v1.txt"),
                project = quoted(project),
                workflow = quoted(workflow),
                state = quoted(state)
            ),
            _ => return Err("unsupported run briefing revision"),
        };
        body.pop(); // Exclude the template file's final newline from the instruction budget.
        Ok(Self { revision, body })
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

//! Syntax only. Scope selection and resource lookup are never implied by a valid ID.

/// The project operand reserved for run-authenticated inference.
pub const AUTO_PROJECT_ID: &str = "auto";

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

pub fn explicit_project_id(id: &str) -> Result<&str, &'static str> {
    if !valid_id(id) {
        Err("invalid project ID")
    } else if id == AUTO_PROJECT_ID {
        Err("project ID auto is reserved for authenticated runs")
    } else {
        Ok(id)
    }
}

pub fn valid_instance_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Unsigned decimal spelling in the positive, signed 64-bit issue number range.
pub fn positive_issue_number(s: &str) -> Option<i64> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|&n| n > 0)
}

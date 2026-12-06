//! Initial permission to use personal runners for a newly created issue.

pub fn initial_runner_owner(
    ever_shared: bool,
    terminal: bool,
    direct_user: Option<&str>,
) -> Option<&str> {
    if terminal {
        None
    } else if ever_shared {
        direct_user
    } else {
        Some("user")
    }
}

#[cfg(test)]
mod tests {
    use super::initial_runner_owner;

    #[test]
    fn new_issue_consent_is_personal_and_terminal_issues_do_not_opt_in() {
        assert_eq!(initial_runner_owner(false, false, None), Some("user"));
        assert_eq!(
            initial_runner_owner(false, false, Some("user")),
            Some("user")
        );
        assert_eq!(initial_runner_owner(true, false, None), None);
        assert_eq!(
            initial_runner_owner(true, false, Some("member-a")),
            Some("member-a")
        );
        for shared in [false, true] {
            for creator in [None, Some("user"), Some("member-a")] {
                assert_eq!(initial_runner_owner(shared, true, creator), None);
            }
        }
    }
}

use std::io::Read;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ActivationConflict {
    StaleIdentity,
    UnresolvedWork,
}

impl ActivationConflict {
    pub(crate) fn response_text(self) -> &'static str {
        match self {
            Self::StaleIdentity => "stale restore identity",
            Self::UnresolvedWork => "restore has unresolved reservations or stop holds",
        }
    }

    pub(crate) fn read(body: impl Read) -> Option<Self> {
        let reasons = [Self::StaleIdentity, Self::UnresolvedWork];
        let max = reasons
            .iter()
            .map(|reason| reason.response_text().len())
            .max()?;
        // Read one extra byte so a response with a recognized prefix cannot match.
        let mut bytes = Vec::new();
        body.take((max + 1) as u64).read_to_end(&mut bytes).ok()?;
        reasons
            .into_iter()
            .find(|reason| bytes == reason.response_text().as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_exact_restore_conflicts() {
        for reason in [
            ActivationConflict::StaleIdentity,
            ActivationConflict::UnresolvedWork,
        ] {
            assert_eq!(
                ActivationConflict::read(reason.response_text().as_bytes()),
                Some(reason)
            );
        }
        assert_eq!(
            ActivationConflict::read(&b"unrecognized response"[..]),
            None
        );
        let mut oversized = ActivationConflict::UnresolvedWork
            .response_text()
            .as_bytes()
            .chain(std::io::repeat(b'x'));
        assert_eq!(ActivationConflict::read(&mut oversized), None);
    }
}

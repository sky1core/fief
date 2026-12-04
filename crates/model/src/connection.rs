#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IncompatibleHost {
    Version { version: u32, pid: libc::pid_t },
    Build { executable: u64, pid: libc::pid_t },
}

pub enum HostConnectStatus {
    Idle,
    InProgress { after_problem: bool },
    Reconnected,
    Unreachable(String),
    Incompatible(IncompatibleHost),
}

impl HostConnectStatus {
    pub fn start(&mut self) -> bool {
        let after_problem = match self {
            Self::InProgress { .. } => return false,
            Self::Idle | Self::Reconnected => false,
            Self::Unreachable(_) | Self::Incompatible(_) => true,
        };
        *self = Self::InProgress { after_problem };
        true
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum BuildReplacement {
    IfEmpty,
    Confirmed,
    Ask,
}

pub fn build_replacement(empty: bool, confirmed: bool) -> BuildReplacement {
    match (empty, confirmed) {
        (_, true) => BuildReplacement::Confirmed,
        (true, false) => BuildReplacement::IfEmpty,
        (false, false) => BuildReplacement::Ask,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_connection_attempt_blocks_another_until_it_finishes() {
        let mut status = HostConnectStatus::Idle;
        assert!(status.start());
        assert!(matches!(
            status,
            HostConnectStatus::InProgress {
                after_problem: false
            }
        ));
        assert!(!status.start());

        status = HostConnectStatus::Unreachable("host did not stop".into());
        assert!(status.start());
        assert!(matches!(
            status,
            HostConnectStatus::InProgress {
                after_problem: true
            }
        ));
        assert!(!status.start());
    }
    #[test]
    fn another_build_is_only_replaced_without_confirmation_if_it_has_no_sessions() {
        assert_eq!(build_replacement(true, false), BuildReplacement::IfEmpty);
        assert_eq!(build_replacement(false, false), BuildReplacement::Ask);
        assert_eq!(build_replacement(false, true), BuildReplacement::Confirmed);
    }
}

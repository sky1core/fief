use fief_core::protocol::{ClientMessage, QuitProgram};
use std::time::{Duration, Instant};

pub const HOST_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum QuitState {
    #[default]
    Idle,
    InProgress(QuitPhase, Instant),
    Confirming,
    WaitingForChoice(QuitPhase),
    ShutdownIncomplete,
    Saving,
    SaveFailed,
    Exiting,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuitPhase {
    CheckingPrograms,
    StoppingHost,
    WatchingHost(libc::pid_t),
}

impl QuitState {
    pub fn permits_message(self, message: &ClientMessage) -> bool {
        let terminal_input = matches!(
            message,
            ClientMessage::Input { .. }
                | ClientMessage::ForwardImagePaste { .. }
                | ClientMessage::CopySelection {
                    allow_program_input: true,
                    ..
                }
        );
        !self.shutdown_started() && (self == Self::Idle || !terminal_input)
    }

    pub fn requested(self, connected: bool, now: Instant) -> Self {
        match (self, connected) {
            (Self::Idle, true) => {
                Self::InProgress(QuitPhase::CheckingPrograms, now + HOST_SHUTDOWN_TIMEOUT)
            }
            (Self::Idle, false) => Self::Saving,
            _ => self,
        }
    }

    pub fn programs_checked(self, running: bool, now: Instant) -> Self {
        match self {
            Self::InProgress(QuitPhase::CheckingPrograms, _) if running => Self::Confirming,
            Self::InProgress(QuitPhase::CheckingPrograms, _) => {
                Self::InProgress(QuitPhase::StoppingHost, now + HOST_SHUTDOWN_TIMEOUT)
            }
            _ => self,
        }
    }

    pub fn confirmation_finished(self, approved: bool, connected: bool, now: Instant) -> Self {
        match (self, approved, connected) {
            (Self::Confirming, false, _) => Self::Idle,
            (Self::Confirming, true, true) => {
                Self::InProgress(QuitPhase::StoppingHost, now + HOST_SHUTDOWN_TIMEOUT)
            }
            (Self::Confirming, true, false) => Self::Saving,
            _ => self,
        }
    }

    pub fn expired(self, now: Instant) -> Self {
        match self {
            Self::InProgress(phase, deadline) if now >= deadline => Self::WaitingForChoice(phase),
            _ => self,
        }
    }

    pub fn keep_waiting(self, now: Instant) -> Self {
        match self {
            Self::WaitingForChoice(phase) => Self::InProgress(phase, now + HOST_SHUTDOWN_TIMEOUT),
            _ => self,
        }
    }

    pub fn phase(self) -> Option<QuitPhase> {
        match self {
            Self::InProgress(phase, _) | Self::WaitingForChoice(phase) => Some(phase),
            _ => None,
        }
    }

    pub fn host_disconnected(
        self,
        pid: libc::pid_t,
        outcome: Option<&Result<(), Vec<QuitProgram>>>,
        exited: bool,
    ) -> Self {
        match self.phase() {
            Some(QuitPhase::CheckingPrograms | QuitPhase::StoppingHost) => match outcome {
                Some(Err(_)) => Self::ShutdownIncomplete,
                Some(Ok(())) => Self::Saving,
                _ if exited => Self::Saving,
                _ => Self::WaitingForChoice(QuitPhase::WatchingHost(pid)),
            },
            _ => self,
        }
    }

    pub fn shutdown_started(self) -> bool {
        matches!(
            self.phase(),
            Some(QuitPhase::StoppingHost | QuitPhase::WatchingHost(_))
        ) || matches!(
            self,
            Self::ShutdownIncomplete | Self::Saving | Self::SaveFailed | Self::Exiting
        )
    }

    pub fn save_finished(self, saved: bool) -> Self {
        match (self, saved) {
            (Self::Saving, true) => Self::Exiting,
            (Self::Saving, false) => Self::SaveFailed,
            _ => self,
        }
    }

    pub fn save_failure_choice(self, retry: bool) -> Self {
        match (self, retry) {
            (Self::SaveFailed, true) => Self::Saving,
            (Self::SaveFailed, false) => Self::Exiting,
            _ => self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_shutdown_save_requires_a_choice_and_retry_can_fail_again() {
        let now = Instant::now();
        let saving = QuitState::Idle.requested(false, now);
        let failed = saving.save_finished(false);
        assert_eq!(failed, QuitState::SaveFailed);
        assert!(failed.shutdown_started());
        assert_eq!(failed.requested(false, now), failed);
        let retry = failed.save_failure_choice(true);
        assert_eq!(retry, saving);
        assert_eq!(retry.save_finished(false), failed);
        assert_eq!(retry.save_finished(true), QuitState::Exiting);
        assert_eq!(failed.save_failure_choice(false), QuitState::Exiting);
        assert_eq!(QuitState::Exiting.save_finished(false), QuitState::Exiting);
    }

    #[test]
    fn quit_without_running_programs_starts_shutdown_without_confirmation() {
        let now = Instant::now();
        let quit = QuitState::Idle.requested(true, now);
        assert_eq!(quit.phase(), Some(QuitPhase::CheckingPrograms));
        let checked_at = now + Duration::from_secs(4);
        assert_eq!(
            quit.programs_checked(false, checked_at),
            QuitState::InProgress(QuitPhase::StoppingHost, checked_at + HOST_SHUTDOWN_TIMEOUT)
        );
    }

    #[test]
    fn quit_with_running_programs_waits_for_confirmation_and_cancel_ends_nothing() {
        let now = Instant::now();
        let quit = QuitState::Idle
            .requested(true, now)
            .programs_checked(true, now);
        assert_eq!(quit, QuitState::Confirming);
        let answered_at = now + HOST_SHUTDOWN_TIMEOUT * 2;
        assert_eq!(quit.expired(answered_at), quit);
        assert_eq!(quit.host_disconnected(42, None, false), quit);
        assert_eq!(quit.host_disconnected(42, None, true), quit);
        assert_eq!(
            quit.confirmation_finished(false, true, answered_at),
            QuitState::Idle
        );
        assert_eq!(
            quit.confirmation_finished(false, false, answered_at),
            QuitState::Idle
        );
        assert_eq!(
            quit.confirmation_finished(true, true, answered_at),
            QuitState::InProgress(QuitPhase::StoppingHost, answered_at + HOST_SHUTDOWN_TIMEOUT)
        );
        assert_eq!(
            quit.confirmation_finished(true, false, answered_at),
            QuitState::Saving
        );
    }

    #[test]
    fn a_second_quit_leaves_the_shutdown_in_progress() {
        let now = Instant::now();
        let quit = QuitState::Idle
            .requested(true, now)
            .programs_checked(false, now);
        assert_eq!(quit.requested(true, now), quit);
        assert_eq!(quit.requested(false, now), quit);
        let timed_out = quit.expired(now + HOST_SHUTDOWN_TIMEOUT);
        assert_eq!(timed_out.requested(true, now), timed_out);
    }

    #[test]
    fn each_host_wait_times_out_at_its_own_deadline_and_can_be_extended() {
        let now = Instant::now();
        let checking = QuitState::Idle.requested(true, now);
        let checked_at = now + Duration::from_secs(4);
        let stopping = checking.programs_checked(false, checked_at);
        for (state, phase, started_at) in [
            (checking, QuitPhase::CheckingPrograms, now),
            (stopping, QuitPhase::StoppingHost, checked_at),
        ] {
            let deadline = started_at + HOST_SHUTDOWN_TIMEOUT;
            assert_eq!(state.expired(deadline - Duration::from_millis(1)), state);
            let choice = state.expired(deadline);
            assert_eq!(choice, QuitState::WaitingForChoice(phase));
            let resumed_at = deadline + Duration::from_secs(1);
            assert_eq!(choice.programs_checked(false, resumed_at), choice);
            assert_eq!(
                choice.keep_waiting(resumed_at),
                QuitState::InProgress(phase, resumed_at + HOST_SHUTDOWN_TIMEOUT)
            );
        }
    }

    #[test]
    fn a_disconnect_saves_if_shutdown_completed_or_offers_to_watch_the_host_pid() {
        let now = Instant::now();
        let stopping = QuitState::Idle
            .requested(true, now)
            .programs_checked(false, now);
        let pid = 42;
        for state in [stopping, stopping.expired(now + HOST_SHUTDOWN_TIMEOUT)] {
            assert_eq!(state.host_disconnected(pid, None, true), QuitState::Saving);
            assert_eq!(
                state.host_disconnected(pid, Some(&Ok(())), false),
                QuitState::Saving
            );
            let choice = state.host_disconnected(pid, None, false);
            assert_eq!(
                choice,
                QuitState::WaitingForChoice(QuitPhase::WatchingHost(pid))
            );
            assert_eq!(
                choice.keep_waiting(now).phase(),
                Some(QuitPhase::WatchingHost(pid))
            );
        }
    }

    #[test]
    fn a_reported_incomplete_shutdown_requires_an_explicit_quit_even_if_the_host_exited() {
        let now = Instant::now();
        let stopping = QuitState::Idle
            .requested(true, now)
            .programs_checked(false, now);
        let outcome = Err(vec![QuitProgram {
            program: "sleep".into(),
            cwd: Some("/work".into()),
        }]);
        for state in [stopping, stopping.expired(now + HOST_SHUTDOWN_TIMEOUT)] {
            let waiting = state.host_disconnected(42, Some(&outcome), true);
            assert_eq!(waiting, QuitState::ShutdownIncomplete);
            assert_eq!(waiting.requested(false, now), waiting);
            assert_eq!(waiting.keep_waiting(now), waiting);
        }
    }
}

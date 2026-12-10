use crate::cleanup_period::{CleanupPeriod, PeriodUnit};
use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU32,
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashSettings {
    pub automatic: bool,
    pub period: CleanupPeriod,
}

impl Default for TrashSettings {
    fn default() -> Self {
        Self {
            automatic: false,
            period: CleanupPeriod {
                count: NonZeroU32::new(30).unwrap(),
                unit: PeriodUnit::Days,
            },
        }
    }
}

pub struct TrashCheck {
    period: CleanupPeriod,
    now: SystemTime,
    next: SystemTime,
}

impl TrashCheck {
    pub fn new(period: CleanupPeriod, now: SystemTime) -> Self {
        let hourly = now + Duration::from_secs(3_600);
        Self {
            period,
            now,
            next: period
                .deadline(now)
                .map_or(hourly, |limit| limit.min(hourly)),
        }
    }

    pub fn is_due(&mut self, added: Option<SystemTime>) -> bool {
        let Some(due) = added.and_then(|added| self.period.deadline(added)) else {
            return false;
        };
        if due <= self.now {
            return true;
        }
        self.next = self.next.min(due);
        false
    }

    pub fn next_check(&self) -> SystemTime {
        self.next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::{Date, Month};

    fn utc(year: i32, month: Month, day: u8) -> SystemTime {
        Date::from_calendar_date(year, month, day)
            .unwrap()
            .midnight()
            .assume_utc()
            .into()
    }

    fn one(unit: PeriodUnit) -> CleanupPeriod {
        CleanupPeriod {
            count: NonZeroU32::MIN,
            unit,
        }
    }

    fn in_test_timezone(timezone: &str, test: &str) -> bool {
        const CHILD: &str = "FIEF_TEST_TRASH_TIMEZONE";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let test = format!("trash::tests::{test}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--format", "pretty"])
            .env(CHILD, "1")
            .env("TZ", timezone)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let passed = format!("test {test} ... ok");
        assert!(
            output.status.success()
                && stdout.lines().any(|line| line == passed)
                && stdout
                    .lines()
                    .any(|line| line.starts_with("test result: ok. 1 passed;")),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    #[test]
    fn fixed_periods_use_exact_elapsed_time() {
        for (unit, seconds) in [
            (PeriodUnit::Hours, 3_600),
            (PeriodUnit::Days, 86_400),
            (PeriodUnit::Weeks, 604_800),
        ] {
            let added = utc(2025, Month::March, 30);
            let due = added + Duration::from_secs(seconds);
            let mut check = TrashCheck::new(one(unit), due - Duration::from_nanos(1));
            assert!(!check.is_due(Some(added)));
            assert_eq!(check.next_check(), due);
            assert!(TrashCheck::new(one(unit), due).is_due(Some(added)));
        }
    }

    #[test]
    fn calendar_periods_use_seoul_dates_and_clamp_to_the_last_day() {
        if !in_test_timezone(
            "Asia/Seoul",
            "calendar_periods_use_seoul_dates_and_clamp_to_the_last_day",
        ) {
            return;
        }
        for (unit, added, due) in [
            (
                PeriodUnit::Months,
                utc(2024, Month::February, 29),
                utc(2024, Month::March, 31),
            ),
            (
                PeriodUnit::Months,
                utc(2025, Month::January, 30),
                utc(2025, Month::February, 27),
            ),
            (
                PeriodUnit::Years,
                utc(2024, Month::February, 28),
                utc(2025, Month::February, 27),
            ),
        ] {
            let time_of_day = Duration::new(18 * 3_600, 123);
            let due = due + time_of_day;
            let added = added + time_of_day;
            assert!(!TrashCheck::new(one(unit), due - Duration::from_nanos(1)).is_due(Some(added)));
            assert!(TrashCheck::new(one(unit), due).is_due(Some(added)));
        }
    }

    #[test]
    fn calendar_periods_move_through_the_new_york_spring_forward_gap() {
        if !in_test_timezone(
            "America/New_York",
            "calendar_periods_move_through_the_new_york_spring_forward_gap",
        ) {
            return;
        }
        let time_of_day = Duration::new(7 * 3_600 + 30 * 60, 123);
        let added = utc(2025, Month::February, 9) + time_of_day;
        let due = utc(2025, Month::March, 9) + time_of_day;
        let period = one(PeriodUnit::Months);
        let mut check = TrashCheck::new(period, due - Duration::from_nanos(1));
        assert!(!check.is_due(Some(added)));
        assert_eq!(check.next_check(), due);
        assert!(TrashCheck::new(period, due).is_due(Some(added)));
    }

    #[test]
    fn cache_cutoffs_subtract_elapsed_time_or_local_calendar_time() {
        if !in_test_timezone(
            "Asia/Seoul",
            "cache_cutoffs_subtract_elapsed_time_or_local_calendar_time",
        ) {
            return;
        }
        let time_of_day = Duration::new(18 * 3_600, 123);
        let march = utc(2024, Month::March, 30) + time_of_day;
        let february = utc(2024, Month::February, 28) + time_of_day;
        for (unit, now, expected) in [
            (PeriodUnit::Hours, march, march - Duration::from_secs(3_600)),
            (PeriodUnit::Days, march, march - Duration::from_secs(86_400)),
            (
                PeriodUnit::Weeks,
                march,
                march - Duration::from_secs(604_800),
            ),
            (PeriodUnit::Months, march, february),
            (
                PeriodUnit::Years,
                february,
                utc(2023, Month::February, 27) + time_of_day,
            ),
        ] {
            assert_eq!(one(unit).cutoff(now), Some(expected), "{unit:?}");
        }
    }

    #[test]
    fn next_check_is_the_first_future_deadline_or_the_hourly_check() {
        let now = utc(2025, Month::March, 31);
        let hour = Duration::from_secs(3_600);
        let mut check = TrashCheck::new(one(PeriodUnit::Weeks), now);
        assert!(!check.is_due(None));
        assert!(check.is_due(Some(now - hour * (7 * 24))));
        assert!(!check.is_due(Some(now)));
        assert_eq!(check.next_check(), now + hour);
        assert!(!check.is_due(Some(now - hour * (7 * 24) + hour / 2)));
        assert!(!check.is_due(Some(now - hour * (7 * 24) + hour / 4)));
        assert_eq!(check.next_check(), now + hour / 4);
    }
}

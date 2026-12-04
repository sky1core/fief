use serde::{Deserialize, Serialize};
use std::{
    mem::MaybeUninit,
    num::NonZeroU32,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use time::{Month, OffsetDateTime};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashSettings {
    pub automatic: bool,
    pub period: TrashPeriod,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashPeriod {
    pub count: NonZeroU32,
    pub unit: TrashUnit,
}

impl Default for TrashPeriod {
    fn default() -> Self {
        Self {
            count: NonZeroU32::new(30).unwrap(),
            unit: TrashUnit::Days,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrashUnit {
    Hours,
    Days,
    Weeks,
    Months,
    Years,
}

impl TrashPeriod {
    fn due_at(self, added: SystemTime) -> Option<SystemTime> {
        let count = u64::from(self.count.get());
        let seconds = match self.unit {
            TrashUnit::Hours => 3_600,
            TrashUnit::Days => 86_400,
            TrashUnit::Weeks => 604_800,
            TrashUnit::Months => return add_months(added, count),
            TrashUnit::Years => return add_months(added, count * 12),
        };
        added.checked_add(Duration::from_secs(count * seconds))
    }
}

fn add_months(instant: SystemTime, months: u64) -> Option<SystemTime> {
    const NANOS_PER_SECOND: i128 = 1_000_000_000;
    let nanos = match instant.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_nanos()).ok()?,
        Err(error) => -i128::try_from(error.duration().as_nanos()).ok()?,
    };
    let seconds = libc::time_t::try_from(nanos.div_euclid(NANOS_PER_SECOND)).ok()?;
    let mut local = MaybeUninit::<libc::tm>::uninit();
    if unsafe { libc::localtime_r(&seconds, local.as_mut_ptr()) }.is_null() {
        return None;
    }
    let mut local = unsafe { local.assume_init() };
    let year = i64::from(local.tm_year) + 1900;
    let month_index = year * 12 + i64::from(local.tm_mon);
    let target_index = month_index + i64::try_from(months).ok()?;
    let year = i32::try_from(target_index.div_euclid(12)).ok()?;
    let month = Month::nth_next(Month::January, target_index.rem_euclid(12) as u8);
    local.tm_year = year.checked_sub(1900)?;
    local.tm_mon = i32::from(u8::from(month)) - 1;
    local.tm_mday = local.tm_mday.min(i32::from(month.length(year)));
    let due = [-1, 0].into_iter().find_map(|isdst| {
        let mut target = local;
        target.tm_isdst = isdst;
        target.tm_wday = -1;
        let seconds = unsafe { libc::mktime(&mut target) };
        (target.tm_wday != -1).then_some(seconds)
    })?;
    let due_nanos = i128::from(due) * NANOS_PER_SECOND + nanos.rem_euclid(NANOS_PER_SECOND);
    Some(
        OffsetDateTime::from_unix_timestamp_nanos(due_nanos)
            .ok()?
            .into(),
    )
}

pub struct TrashCheck {
    period: TrashPeriod,
    now: SystemTime,
    next: SystemTime,
}

impl TrashCheck {
    pub fn new(period: TrashPeriod, now: SystemTime) -> Self {
        let hourly = now + Duration::from_secs(3_600);
        Self {
            period,
            now,
            next: period.due_at(now).map_or(hourly, |limit| limit.min(hourly)),
        }
    }

    pub fn is_due(&mut self, added: Option<SystemTime>) -> bool {
        let Some(due) = added.and_then(|added| self.period.due_at(added)) else {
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
    use time::Date;

    fn utc(year: i32, month: Month, day: u8) -> SystemTime {
        Date::from_calendar_date(year, month, day)
            .unwrap()
            .midnight()
            .assume_utc()
            .into()
    }

    fn one(unit: TrashUnit) -> TrashPeriod {
        TrashPeriod {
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
            (TrashUnit::Hours, 3_600),
            (TrashUnit::Days, 86_400),
            (TrashUnit::Weeks, 604_800),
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
                TrashUnit::Months,
                utc(2024, Month::February, 29),
                utc(2024, Month::March, 31),
            ),
            (
                TrashUnit::Months,
                utc(2025, Month::January, 30),
                utc(2025, Month::February, 27),
            ),
            (
                TrashUnit::Years,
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
        let period = one(TrashUnit::Months);
        let mut check = TrashCheck::new(period, due - Duration::from_nanos(1));
        assert!(!check.is_due(Some(added)));
        assert_eq!(check.next_check(), due);
        assert!(TrashCheck::new(period, due).is_due(Some(added)));
    }

    #[test]
    fn next_check_is_the_first_future_deadline_or_the_hourly_check() {
        let now = utc(2025, Month::March, 31);
        let hour = Duration::from_secs(3_600);
        let mut check = TrashCheck::new(one(TrashUnit::Weeks), now);
        assert!(!check.is_due(None));
        assert!(check.is_due(Some(now - hour * (7 * 24))));
        assert!(!check.is_due(Some(now)));
        assert_eq!(check.next_check(), now + hour);
        assert!(!check.is_due(Some(now - hour * (7 * 24) + hour / 2)));
        assert!(!check.is_due(Some(now - hour * (7 * 24) + hour / 4)));
        assert_eq!(check.next_check(), now + hour / 4);
    }
}

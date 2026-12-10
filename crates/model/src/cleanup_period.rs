use serde::{Deserialize, Serialize};
use std::{
    mem::MaybeUninit,
    num::NonZeroU32,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use time::{Month, OffsetDateTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupPeriod {
    pub count: NonZeroU32,
    pub unit: PeriodUnit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeriodUnit {
    Hours,
    Days,
    Weeks,
    Months,
    Years,
}

impl CleanupPeriod {
    pub(crate) fn deadline(self, start: SystemTime) -> Option<SystemTime> {
        self.shift(start, i64::from(self.count.get()))
    }

    pub fn cutoff(self, now: SystemTime) -> Option<SystemTime> {
        self.shift(now, -i64::from(self.count.get()))
    }

    fn shift(self, instant: SystemTime, count: i64) -> Option<SystemTime> {
        let seconds = match self.unit {
            PeriodUnit::Hours => 3_600,
            PeriodUnit::Days => 86_400,
            PeriodUnit::Weeks => 604_800,
            PeriodUnit::Months => return add_months(instant, count),
            PeriodUnit::Years => return add_months(instant, count * 12),
        };
        let duration = Duration::from_secs(count.unsigned_abs() * seconds);
        if count < 0 {
            instant.checked_sub(duration)
        } else {
            instant.checked_add(duration)
        }
    }
}

fn add_months(instant: SystemTime, months: i64) -> Option<SystemTime> {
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
    let target_index = month_index + months;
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

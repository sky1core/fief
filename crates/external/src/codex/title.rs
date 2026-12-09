use super::{Rollout, RolloutHeaderCache};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

const FULL_ID_LEN: usize = 36;
const PREFIX_LEN: usize = 29;

#[derive(Clone, Copy)]
pub struct TitleThreadId<'a>(&'a str);

impl<'a> TitleThreadId<'a> {
    pub fn full(id: &'a str) -> Option<Self> {
        (id.len() == FULL_ID_LEN && is_uuid_shape(id.as_bytes())).then_some(Self(id))
    }

    pub fn parse(title: &'a str) -> Option<Self> {
        let bytes = title.as_bytes();
        let mut found = None;
        for (index, &byte) in bytes.iter().enumerate() {
            if !is_lower_hex(byte) || (index > 0 && !is_boundary(bytes[index - 1])) {
                continue;
            }
            let rest = &bytes[index..];
            let length = if rest.get(..FULL_ID_LEN).is_some_and(is_uuid_shape)
                && rest.get(FULL_ID_LEN).copied().is_none_or(is_boundary)
            {
                FULL_ID_LEN
            } else if rest.get(..PREFIX_LEN).is_some_and(is_uuid_shape)
                && rest[PREFIX_LEN..].starts_with(b"...")
            {
                PREFIX_LEN
            } else {
                continue;
            };
            if found.is_some() {
                return None;
            }
            found = Some(Self(&title[index..index + length]));
        }
        found
    }

    fn first_julian_day(self) -> i32 {
        if self.0.as_bytes()[14] != b'7' {
            return i32::MIN;
        }
        let high = u64::from_str_radix(&self.0[..8], 16).unwrap();
        let low = u64::from_str_radix(&self.0[9..13], 16).unwrap();
        let milliseconds = (high << 16) | low;
        let days = (milliseconds / 86_400_000) as i32;
        OffsetDateTime::UNIX_EPOCH.date().to_julian_day() + days - 1
    }
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
}

fn is_boundary(byte: u8) -> bool {
    !byte.is_ascii_alphanumeric() && byte != b'-'
}

fn is_uuid_shape(bytes: &[u8]) -> bool {
    bytes.iter().enumerate().all(|(index, &byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            byte == b'-'
        } else {
            is_lower_hex(byte)
        }
    })
}

#[derive(Default)]
pub struct TitleRollouts(Option<Lookup>);

pub enum TitleRolloutLookup {
    Absent,
    Unconfirmed,
    Found(Rollout),
}

struct Lookup {
    home: PathBuf,
    prefix: String,
    process: (i32, SystemTime),
    first_julian_day: i32,
    days: BTreeMap<Date, DayRollouts>,
    selected: Option<Selection>,
}

enum Selection {
    Absent,
    Ambiguous,
    File(Candidate),
}

struct DayRollouts {
    modified: Option<SystemTime>,
    candidates: Vec<Candidate>,
}

#[derive(Clone)]
struct Candidate {
    thread_id: String,
    order: (PrimitiveDateTime, String),
    path: PathBuf,
}

impl TitleRollouts {
    pub fn find(
        &mut self,
        home: PathBuf,
        thread: TitleThreadId<'_>,
        process: (i32, SystemTime),
        headers: &mut RolloutHeaderCache,
    ) -> Option<Rollout> {
        match self.refresh(home, thread, process)?.selection() {
            Selection::File(candidate) => candidate.read(headers),
            Selection::Absent | Selection::Ambiguous => None,
        }
    }

    pub fn lookup(
        &mut self,
        home: PathBuf,
        thread: TitleThreadId<'_>,
        process: (i32, SystemTime),
        headers: &mut RolloutHeaderCache,
    ) -> TitleRolloutLookup {
        let Some(lookup) = self.refresh(home, thread, process) else {
            return TitleRolloutLookup::Unconfirmed;
        };
        loop {
            let candidate = match lookup.selection() {
                Selection::Absent => return TitleRolloutLookup::Absent,
                Selection::Ambiguous => return TitleRolloutLookup::Unconfirmed,
                Selection::File(candidate) => candidate,
            };
            if let Some(rollout) = candidate.read(headers) {
                return TitleRolloutLookup::Found(rollout);
            }
            if !fs::symlink_metadata(&candidate.path)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            {
                return TitleRolloutLookup::Unconfirmed;
            }
            let missing = candidate.path.clone();
            for day in lookup.days.values_mut() {
                day.candidates.retain(|candidate| candidate.path != missing);
            }
            lookup.selected = None;
        }
    }

    fn refresh(
        &mut self,
        home: PathBuf,
        thread: TitleThreadId<'_>,
        process: (i32, SystemTime),
    ) -> Option<&mut Lookup> {
        let today = OffsetDateTime::now_utc().date();
        if self.0.as_ref().is_none_or(|lookup| {
            lookup.home != home || lookup.prefix != thread.0 || lookup.process != process
        }) {
            let mut lookup = Lookup {
                home,
                prefix: thread.0.to_owned(),
                process,
                first_julian_day: thread.first_julian_day(),
                days: BTreeMap::new(),
                selected: None,
            };
            self.0 = lookup.read_history(today).ok().map(|()| lookup);
        }
        let lookup = self.0.as_mut()?;
        lookup.refresh_recent_days(today).ok()?;
        Some(lookup)
    }
}

impl Candidate {
    fn read(&self, headers: &mut RolloutHeaderCache) -> Option<Rollout> {
        let rollout = headers.read(&self.path, |_| true)?;
        (rollout.id.as_deref() == Some(self.thread_id.as_ref())).then_some(rollout)
    }
}

impl Lookup {
    fn read_history(&mut self, today: Date) -> io::Result<()> {
        let today = today.to_julian_day();
        for year_entry in directory_entries(&self.home.join("sessions"))? {
            let year_entry = year_entry?;
            let Some(year) = digits(&year_entry.file_name().to_string_lossy(), 4).map(i32::from)
            else {
                continue;
            };
            if date(year, Month::December, 31).unwrap().to_julian_day() < self.first_julian_day
                || !year_entry.file_type()?.is_dir()
            {
                continue;
            }
            for month_entry in directory_entries(&year_entry.path())? {
                let month_entry = month_entry?;
                let Some(month) = digits(&month_entry.file_name().to_string_lossy(), 2)
                    .and_then(|value| Month::try_from(value as u8).ok())
                else {
                    continue;
                };
                let last = date(year, month, month.length(year)).unwrap();
                if last.to_julian_day() < self.first_julian_day
                    || !month_entry.file_type()?.is_dir()
                {
                    continue;
                }
                for day_entry in directory_entries(&month_entry.path())? {
                    let day_entry = day_entry?;
                    let Some(day) = digits(&day_entry.file_name().to_string_lossy(), 2)
                        .and_then(|day| date(year, month, day as u8))
                    else {
                        continue;
                    };
                    let julian_day = day.to_julian_day();
                    if julian_day < self.first_julian_day
                        || julian_day.abs_diff(today) <= 1
                        || !day_entry.file_type()?.is_dir()
                    {
                        continue;
                    }
                    let candidates = day_candidates(&day_entry.path(), &self.prefix)?;
                    if !candidates.is_empty() {
                        self.days.insert(
                            day,
                            DayRollouts {
                                modified: None,
                                candidates,
                            },
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn refresh_recent_days(&mut self, today: Date) -> io::Result<()> {
        for day in [today.previous_day(), Some(today), today.next_day()]
            .into_iter()
            .flatten()
        {
            if day.to_julian_day() < self.first_julian_day {
                continue;
            }
            let path = self.home.join(format!(
                "sessions/{:04}/{:02}/{:02}",
                day.year(),
                u8::from(day.month()),
                day.day()
            ));
            let modified = match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => Some(metadata.modified()?),
                Ok(_) => None,
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            if let Some(modified) = modified {
                if self.days.get(&day).and_then(|day| day.modified) == Some(modified) {
                    continue;
                }
                let candidates = day_candidates(&path, &self.prefix)?;
                self.days.insert(
                    day,
                    DayRollouts {
                        modified: Some(modified),
                        candidates,
                    },
                );
                self.selected = None;
            } else if self.days.remove(&day).is_some() {
                self.selected = None;
            }
        }
        Ok(())
    }

    fn selection(&mut self) -> &Selection {
        self.selected
            .get_or_insert_with(|| select_candidate(&self.days))
    }
}

fn select_candidate(days: &BTreeMap<Date, DayRollouts>) -> Selection {
    let mut candidates = days.values().flat_map(|day| &day.candidates);
    let Some(mut newest) = candidates.next() else {
        return Selection::Absent;
    };
    for candidate in candidates {
        if candidate.thread_id != newest.thread_id {
            return Selection::Ambiguous;
        }
        if candidate.order > newest.order {
            newest = candidate;
        }
    }
    Selection::File(newest.clone())
}

fn directory_entries(path: &Path) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok(entries.into_iter().flatten())
}

fn day_candidates(path: &Path, prefix: &str) -> io::Result<Vec<Candidate>> {
    let mut candidates = Vec::new();
    for entry in directory_entries(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some((timestamp, thread_id, rollout_id)) =
            name.to_str().and_then(|name| rollout_name(name, prefix))
            && entry.file_type()?.is_file()
        {
            candidates.push(Candidate {
                thread_id: thread_id.to_owned(),
                order: (timestamp, rollout_id.to_owned()),
                path: entry.path(),
            });
        }
    }
    Ok(candidates)
}

fn rollout_name<'a>(name: &'a str, prefix: &str) -> Option<(PrimitiveDateTime, &'a str, &'a str)> {
    let name = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let (timestamp, ids) = name.split_at_checked(19)?;
    let (thread, suffix) = ids.strip_prefix('-')?.split_at_checked(FULL_ID_LEN)?;
    if !thread.starts_with(prefix) || !is_uuid_shape(thread.as_bytes()) {
        return None;
    }
    let rollout = if suffix.is_empty() {
        thread
    } else {
        let id = suffix.strip_prefix('_')?;
        (id.len() == FULL_ID_LEN && is_uuid_shape(id.as_bytes())).then_some(id)?
    };
    let (ymd, hms) = timestamp.split_once('T')?;
    let mut ymd = ymd.split('-');
    let year = i32::from(digits(ymd.next()?, 4)?);
    let month = Month::try_from(digits(ymd.next()?, 2)? as u8).ok()?;
    let day = digits(ymd.next()?, 2)? as u8;
    let mut hms = hms.split('-');
    let hour = digits(hms.next()?, 2)? as u8;
    let minute = digits(hms.next()?, 2)? as u8;
    let second = digits(hms.next()?, 2)? as u8;
    let time = Time::from_hms(hour, minute, second).ok()?;
    Some((date(year, month, day)?.with_time(time), thread, rollout))
}

fn digits(value: &str, width: usize) -> Option<u16> {
    if value.len() != width || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn date(year: i32, month: Month, day: u8) -> Option<Date> {
    Date::from_calendar_date(year, month, day).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::tests::{Scratch, THREAD_ID};
    use std::os::unix::fs::PermissionsExt;

    const PREFIX: &str = "019abcde-f012-7abc-8def-01234";
    const OTHER_ID: &str = "019abcde-f012-7abc-8def-0123456789ac";
    const PROCESS: (i32, SystemTime) = (42, SystemTime::UNIX_EPOCH);

    #[test]
    fn title_requires_one_lowercase_thread_id_with_valid_boundaries() {
        for (title, expected) in [
            (
                format!("Action required | {PREFIX}... | Codex"),
                Some(PREFIX),
            ),
            (format!("한글{THREAD_ID}✓"), Some(THREAD_ID)),
            (THREAD_ID.into(), Some(THREAD_ID)),
            ("Codex | idle".into(), None),
            (format!("{PREFIX}.."), None),
            (format!("{THREAD_ID} | {PREFIX}..."), None),
            (format!("{PREFIX}... | {PREFIX}..."), None),
            (format!("x{THREAD_ID}"), None),
            (format!("-{THREAD_ID}"), None),
            (format!("{THREAD_ID}x"), None),
            (format!("{THREAD_ID}-"), None),
            (format!("x{PREFIX}..."), None),
            (format!("-{PREFIX}..."), None),
            (THREAD_ID.to_uppercase(), None),
            (format!("{}...", PREFIX.to_uppercase()), None),
        ] {
            assert_eq!(
                TitleThreadId::parse(&title).map(|thread| thread.0),
                expected,
                "{title}"
            );
        }
    }

    fn write(path: &Path, id: &str) {
        let header = serde_json::json!({
            "type": "session_meta",
            "payload": { "id": id, "cwd": "/work", "originator": "codex-tui" }
        });
        fs::write(path, format!("{header}\n")).unwrap();
    }

    #[test]
    fn a_failed_history_walk_is_retried() {
        struct RestorePermissions<'a>(&'a fs::File, fs::Permissions);

        impl Drop for RestorePermissions<'_> {
            fn drop(&mut self) {
                self.0.set_permissions(self.1.clone()).unwrap();
            }
        }

        let home = Scratch::new();
        let day = home.0.join("sessions/2025/11/25");
        fs::create_dir_all(&day).unwrap();
        let path = day.join(format!("rollout-2025-11-25T22-00-00-{THREAD_ID}.jsonl"));
        write(&path, THREAD_ID);
        let directory = fs::File::open(&day).unwrap();
        let thread = TitleThreadId::parse(THREAD_ID).unwrap();
        let mut lookup = TitleRollouts::default();
        let mut headers = RolloutHeaderCache::default();
        {
            let _restore =
                RestorePermissions(&directory, directory.metadata().unwrap().permissions());
            directory
                .set_permissions(fs::Permissions::from_mode(0o000))
                .unwrap();
            assert!(
                lookup
                    .find(home.0.clone(), thread, PROCESS, &mut headers)
                    .is_none()
            );
        }
        assert_eq!(
            lookup
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .unwrap()
                .path,
            path
        );
    }

    #[test]
    fn a_new_process_walks_older_days_again() {
        let home = Scratch::new();
        let day = home.0.join("sessions/2025/11/25");
        fs::create_dir_all(&day).unwrap();
        let thread = TitleThreadId::parse(THREAD_ID).unwrap();
        let mut lookup = TitleRollouts::default();
        let mut headers = RolloutHeaderCache::default();
        assert!(
            lookup
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .is_none()
        );
        let path = day.join(format!("rollout-2025-11-25T22-00-00-{THREAD_ID}.jsonl"));
        write(&path, THREAD_ID);
        assert!(
            lookup
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .is_none()
        );
        let restarted = (PROCESS.0, PROCESS.1 + std::time::Duration::from_secs(1));
        assert_eq!(
            lookup
                .find(home.0.clone(), thread, restarted, &mut headers)
                .unwrap()
                .path,
            path
        );
    }

    #[test]
    fn lookup_counts_distinct_threads_and_ignores_archive_and_invalid_files() {
        let home = Scratch::new();
        let day = home.0.join("sessions/2025/11/25");
        let archive = home.0.join("archived_sessions");
        fs::create_dir_all(&day).unwrap();
        fs::create_dir_all(&archive).unwrap();
        let matching = day.join(format!("rollout-2025-11-25T22-00-00-{THREAD_ID}.jsonl"));
        write(&matching, THREAD_ID);
        for path in [
            day.join(format!("rollout-2025-11-25T22-00-00-{OTHER_ID}.jsonl.zst")),
            day.join(format!("rollout-2025-11-25T22-00-00-{OTHER_ID}_bad.jsonl")),
            day.join(format!("rollout-2025-11-25T25-00-00-{OTHER_ID}.jsonl")),
            day.join(format!("rollout-2025-1-25T22-00-00-{OTHER_ID}.jsonl")),
            archive.join(format!("rollout-2025-11-25T22-00-00-{OTHER_ID}.jsonl")),
        ] {
            write(&path, OTHER_ID);
        }
        let title = format!("{PREFIX}...");
        let thread = TitleThreadId::parse(&title).unwrap();
        let mut headers = RolloutHeaderCache::default();
        let found = TitleRollouts::default().find(home.0.clone(), thread, PROCESS, &mut headers);
        assert_eq!(found.unwrap().path, matching);

        write(
            &day.join(format!("rollout-2025-11-25T23-00-00-{OTHER_ID}.jsonl")),
            OTHER_ID,
        );
        let mut lookup = TitleRollouts::default();
        assert!(
            lookup
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .is_none()
        );
        let full = TitleThreadId::parse(THREAD_ID).unwrap();
        assert_eq!(
            lookup
                .find(home.0.clone(), full, PROCESS, &mut headers)
                .unwrap()
                .path,
            matching
        );
    }

    #[test]
    fn newest_revert_is_selected_and_must_have_the_expected_header_id() {
        let home = Scratch::new();
        let day = home.0.join("sessions/2025/11/25");
        fs::create_dir_all(&day).unwrap();
        for (timestamp, suffix) in [
            ("22-00-00", ""),
            ("23-00-00", ""),
            ("23-00-00", "_10000000-0000-7000-8000-000000000000"),
            ("22-00-00", "_f0000000-0000-7000-8000-000000000000"),
        ] {
            write(
                &day.join(format!(
                    "rollout-2025-11-25T{timestamp}-{THREAD_ID}{suffix}.jsonl"
                )),
                THREAD_ID,
            );
        }
        let newest = day.join(format!(
            "rollout-2025-11-25T23-00-00-{THREAD_ID}_20000000-0000-7000-8000-000000000000.jsonl"
        ));
        write(&newest, OTHER_ID);
        let mut lookup = TitleRollouts::default();
        let mut headers = RolloutHeaderCache::default();
        let thread = TitleThreadId::parse(THREAD_ID).unwrap();
        assert!(
            lookup
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .is_none()
        );
        write(&newest, THREAD_ID);
        assert_eq!(
            lookup
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .unwrap()
                .path,
            newest
        );
    }

    #[test]
    fn an_unchanged_key_refreshes_today_without_walking_older_days_again() {
        let home = Scratch::new();
        let today = OffsetDateTime::now_utc().date();
        let day = day_folder(&home.0, today);
        let past = today - time::Duration::days(10);
        let past_day = day_folder(&home.0, past);
        fs::File::open(&day)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let id = "019abcde-f012-4abc-8def-0123456789ab";
        let conflicting = "019abcde-f012-4abc-8def-0123456789ac";
        let title = format!("{}...", &id[..PREFIX_LEN]);
        let thread = TitleThreadId::parse(&title).unwrap();
        let mut lookup = TitleRollouts::default();
        let mut headers = RolloutHeaderCache::default();
        assert!(
            lookup
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .is_none()
        );
        write(
            &past_day.join(format!("rollout-{past}T00-00-00-{conflicting}.jsonl")),
            conflicting,
        );
        let new = day.join(format!("rollout-{today}T00-00-00-{id}.jsonl"));
        write(&new, id);
        assert_eq!(
            lookup
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .unwrap()
                .path,
            new
        );
        assert!(
            TitleRollouts::default()
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .is_none()
        );

        let tomorrow = today.next_day().unwrap();
        let revert = day_folder(&home.0, tomorrow).join(format!(
            "rollout-{tomorrow}T00-00-00-{id}_20000000-0000-7000-8000-000000000000.jsonl"
        ));
        write(&revert, id);
        assert_eq!(
            lookup
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .unwrap()
                .path,
            revert
        );
    }

    fn day_folder(home: &Path, day: Date) -> PathBuf {
        let path = home
            .join("sessions")
            .join(day.to_string().replace('-', "/"));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn uuid_v7_lookup_skips_days_before_utc_creation_date_minus_one() {
        let home = Scratch::new();
        let older = home.0.join("sessions/2025/11/23");
        fs::create_dir_all(&older).unwrap();
        write(
            &older.join(format!("rollout-2025-11-23T22-00-00-{THREAD_ID}.jsonl")),
            THREAD_ID,
        );
        let mut headers = RolloutHeaderCache::default();
        let thread = TitleThreadId::parse(THREAD_ID).unwrap();
        assert!(
            TitleRollouts::default()
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .is_none()
        );

        let earliest = home.0.join("sessions/2025/11/24");
        fs::create_dir_all(&earliest).unwrap();
        let allowed = earliest.join(format!("rollout-2025-11-24T22-00-00-{THREAD_ID}.jsonl"));
        write(&allowed, THREAD_ID);
        assert_eq!(
            TitleRollouts::default()
                .find(home.0.clone(), thread, PROCESS, &mut headers)
                .unwrap()
                .path,
            allowed
        );
    }
}

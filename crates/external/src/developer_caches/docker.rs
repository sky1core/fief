use super::{
    CacheTools, timestamp,
    tools::{CLEANUP_TIMEOUT, CommandOutput, QUERY_TIMEOUT, run},
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs, io,
    ops::Range,
    os::unix::fs::FileTypeExt,
    path::Path,
    process::Command,
    time::{Duration, SystemTime},
};

pub struct DockerEngine {
    tools: CacheTools,
    endpoint: String,
    buildx_config: tempfile::TempDir,
}

#[derive(Clone, Debug)]
pub struct DockerCache {
    pub id: String,
    pub bytes: u64,
    pub last_used: Option<Range<Duration>>,
    pub reclaimable: bool,
    pub shared: bool,
    pub kind: String,
}

pub struct DockerPrune {
    pub bytes: Option<u64>,
    pub error: Option<io::Error>,
}

impl DockerEngine {
    pub fn current(tools: &CacheTools) -> Option<Self> {
        let output = run(
            tools.command("docker", tools.home())?.args([
                "context",
                "inspect",
                "--format",
                "{{json .Endpoints.docker.Host}}",
            ]),
            QUERY_TIMEOUT,
        )
        .ok()?
        .success()
        .ok()?;
        let endpoint: String = serde_json::from_slice(&output).ok()?;
        let socket = socket_path(&endpoint)?;
        if !fs::metadata(socket).is_ok_and(|meta| meta.file_type().is_socket()) {
            return None;
        }
        Some(Self {
            tools: tools.clone(),
            endpoint,
            buildx_config: tempfile::tempdir().ok()?,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn disk_usage(&self, until: Duration) -> Option<Vec<DockerCache>> {
        let output = run(
            self.command("du", until)?.arg("--format=json"),
            QUERY_TIMEOUT,
        )
        .ok()?
        .success()
        .ok()?;
        parse_disk_usage(&output)
    }

    pub fn last_used_times(&self) -> Option<HashMap<String, SystemTime>> {
        let socket = socket_path(&self.endpoint)?;
        let output = run(
            Command::new("/usr/bin/curl")
                .args([
                    "--disable",
                    "--fail",
                    "--silent",
                    "--show-error",
                    "--noproxy",
                    "*",
                    "--unix-socket",
                ])
                .arg(socket)
                .arg("http://docker/v1.44/system/df?type=build-cache"),
            QUERY_TIMEOUT,
        )
        .ok()?
        .success()
        .ok()?;
        parse_last_used_times(&output)
    }

    pub fn prune(
        &self,
        mut until: impl FnMut() -> Option<Duration>,
        ids: &[String],
    ) -> DockerPrune {
        let mut report = DockerPrune {
            bytes: None,
            error: None,
        };
        for batch in ids.chunks(128) {
            let result = (|| {
                let filter = id_filter(batch)
                    .ok_or_else(|| io::Error::other("invalid Docker build cache ID"))?;
                let mut command = self
                    .command(
                        "prune",
                        until()
                            .ok_or_else(|| io::Error::other("invalid Docker cache age limit"))?,
                    )
                    .ok_or_else(|| io::Error::other("Docker is unavailable"))?;
                run(
                    command.args(["--force", "--filter", &filter]),
                    CLEANUP_TIMEOUT,
                )
            })();
            if let Err(error) = report.record_batch(batch, result) {
                report.error = Some(error);
                break;
            }
        }
        report
    }

    fn command(&self, operation: &str, until: Duration) -> Option<Command> {
        let mut command = self.tools.command("docker", self.tools.home())?;
        command
            .env("BUILDX_CONFIG", self.buildx_config.path())
            .env_remove("BUILDX_BUILDER")
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_HOST")
            .args(command_args(&self.endpoint, operation, until.as_secs())?);
        Some(command)
    }
}

impl DockerPrune {
    fn record_batch(
        &mut self,
        batch: &[String],
        result: io::Result<CommandOutput>,
    ) -> io::Result<()> {
        let output = result?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut rows = None;
        let mut total = None;
        for line in stdout.lines() {
            if let Some(size) = line.strip_prefix("Total:") {
                total = human_bytes(size);
                continue;
            }
            let mut fields = line.split_whitespace();
            if let Some(id) = fields.next()
                && batch
                    .iter()
                    .any(|expected| expected == id.trim_end_matches('*'))
                && let Some("true" | "false") = fields.next()
                && let Some(size) = fields
                    .next()
                    .and_then(|size| human_bytes(size.trim_end_matches('*')))
            {
                rows = Some(rows.unwrap_or(0u64).saturating_add(size));
            }
        }
        if let Some(bytes) = total.filter(|total| *total > 0).or(rows) {
            self.bytes = Some(self.bytes.unwrap_or(0).saturating_add(bytes));
        }
        if let Some(error) = output.error {
            return Err(error);
        }
        total.ok_or_else(|| io::Error::other("Docker did not report a prune total"))?;
        Ok(())
    }
}

fn socket_path(endpoint: &str) -> Option<&Path> {
    let path = endpoint.strip_prefix("unix://")?;
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains(['?', '#', '%'])
        || path.chars().any(char::is_control)
    {
        return None;
    }
    Some(Path::new(path))
}

fn command_args(endpoint: &str, operation: &str, seconds: u64) -> Option<Vec<String>> {
    socket_path(endpoint)?;
    Some(
        [
            "--host",
            endpoint,
            "buildx",
            operation,
            "--builder",
            "default",
            "--filter",
            &format!("until={seconds}s"),
        ]
        .map(str::to_owned)
        .to_vec(),
    )
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn id_filter(ids: &[String]) -> Option<String> {
    (!ids.is_empty() && ids.iter().all(|id| valid_id(id)))
        .then(|| format!("id~=^({})$", ids.join("|")))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DiskUsage {
    #[serde(rename = "ID")]
    id: String,
    size: String,
    last_used_at: Option<String>,
    reclaimable: bool,
    shared: bool,
    #[serde(rename = "Type")]
    kind: String,
}

fn parse_disk_usage(output: &[u8]) -> Option<Vec<DockerCache>> {
    let mut records = Vec::new();
    for line in std::str::from_utf8(output)
        .ok()?
        .lines()
        .filter(|line| !line.is_empty())
    {
        let entry: DiskUsage = serde_json::from_str(line).ok()?;
        if valid_id(&entry.id)
            && let Some(bytes) = human_bytes(&entry.size)
        {
            records.push(DockerCache {
                id: entry.id,
                bytes,
                last_used: entry.last_used_at.as_deref().and_then(human_age),
                reclaimable: entry.reclaimable,
                shared: entry.shared,
                kind: entry.kind,
            });
        }
    }
    Some(records)
}

#[derive(Deserialize)]
struct EngineDiskUsage {
    #[serde(rename = "BuildCache")]
    build_cache: Vec<EngineCacheRecord>,
}

#[derive(Deserialize)]
struct EngineCacheRecord {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "LastUsedAt")]
    last_used_at: Option<String>,
}

fn parse_last_used_times(output: &[u8]) -> Option<HashMap<String, SystemTime>> {
    let usage: EngineDiskUsage = serde_json::from_slice(output).ok()?;
    Some(
        usage
            .build_cache
            .into_iter()
            .filter_map(|record| Some((record.id, timestamp(&record.last_used_at?)?)))
            .collect(),
    )
}

fn human_age(text: &str) -> Option<Range<Duration>> {
    let age = text.strip_suffix(" ago")?;
    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;
    let (start, end) = match age {
        "Less than a second" => (0, 1),
        "About a minute" => (60, 120),
        "About an hour" => (HOUR, HOUR + HOUR / 2),
        other => {
            let (amount, unit) = other.split_once(' ')?;
            let (scale, rounding) = match unit {
                "second" | "seconds" => (1, 0),
                "minutes" => (60, 0),
                "hours" => (HOUR, HOUR / 2),
                "days" => (DAY, HOUR / 2),
                "weeks" => (7 * DAY, HOUR / 2),
                "months" => (30 * DAY, HOUR / 2),
                "years" => (365 * DAY, 0),
                _ => return None,
            };
            let start = amount
                .parse::<u64>()
                .ok()?
                .checked_mul(scale)?
                .checked_sub(rounding)?;
            (start, start.checked_add(scale)?)
        }
    };
    Some(Duration::from_secs(start)..Duration::from_secs(end))
}

fn human_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let unit = text
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .len();
    let amount: f64 = text[..unit].trim_end().parse().ok()?;
    let multiplier = match &text[unit..] {
        "B" => 1.,
        "kB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "PB" => 1e15,
        "EB" => 1e18,
        _ => return None,
    };
    let bytes = (amount * multiplier).round();
    (bytes.is_finite() && bytes >= 0. && bytes < u64::MAX as f64).then_some(bytes as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_pin_a_unix_socket_default_builder_and_last_use_filter() {
        for endpoint in [
            "tcp://127.0.0.1:2375",
            "ssh://remote",
            "unix://relative",
            "unix:////server",
            "unix:///tmp/a%2Fb",
            "npipe:////./pipe/docker_engine",
        ] {
            assert!(command_args(endpoint, "du", 604801).is_none(), "{endpoint}");
        }
        for operation in ["du", "prune"] {
            assert_eq!(
                command_args("unix:///tmp/docker.sock", operation, 604801).unwrap(),
                [
                    "--host",
                    "unix:///tmp/docker.sock",
                    "buildx",
                    operation,
                    "--builder",
                    "default",
                    "--filter",
                    "until=604801s",
                ]
            );
        }
        assert_eq!(
            id_filter(&["abc".into(), "def".into()]).as_deref(),
            Some("id~=^(abc|def)$")
        );
        assert!(id_filter(&[".*".into()]).is_none());
    }

    #[test]
    fn buildx_disk_usage_json_parses_decimal_units_and_relative_age() {
        let record = r#"{"CreatedAt":"2025-08-04 09:24:09 +0000 UTC","Description":"local source for context","ID":"abc","LastUsedAt":"2 weeks ago","Mutable":false,"Parents":null,"Reclaimable":true,"Shared":false,"Size":"1.25GB","Type":"source.local","UsageCount":2}"#;
        let never_used = record.replace("2 weeks ago", "").replace("1.25GB", "123B");
        let records = parse_disk_usage(format!("{record}\n{never_used}\n").as_bytes()).unwrap();
        assert_eq!(records[0].id, "abc");
        assert_eq!(records[0].bytes, 1_250_000_000);
        assert_eq!(
            records[0].last_used,
            Some(Duration::from_secs(14 * 86_400 - 1800)..Duration::from_secs(21 * 86_400 - 1800))
        );
        assert!(records[0].reclaimable);
        assert!(!records[0].shared);
        assert_eq!(records[0].kind, "source.local");
        assert_eq!(records[1].bytes, 123);
        assert_eq!(records[1].last_used, None);
        assert_eq!(
            human_age("About an hour ago"),
            Some(Duration::from_secs(3600)..Duration::from_secs(5400))
        );
        assert_eq!(human_bytes("12.34kB"), Some(12_340));
        assert_eq!(human_bytes("1.2e+03kB"), Some(1_200_000));
    }

    #[test]
    fn engine_usage_supplies_exact_last_use_for_a_rounded_buildx_age() {
        let usage = br#"{"BuildCache":[{"ID":"abc","LastUsedAt":"2025-08-05T09:24:09.738075951Z"},{"ID":"def","LastUsedAt":null}]}"#;
        let times = parse_last_used_times(usage).unwrap();
        assert_eq!(
            times.get("abc").copied(),
            timestamp("2025-08-05T09:24:09.738075951Z")
        );
        assert!(!times.contains_key("def"));
    }

    #[test]
    fn prune_output_preserves_successful_batches_and_rows_from_a_failed_batch() {
        let mut report = DockerPrune {
            bytes: None,
            error: None,
        };
        report.record_batch(&["abc".into()], Ok(CommandOutput {
            stdout: b"ID  RECLAIMABLE  SIZE    LAST ACCESSED\nabc true 1.25GB 2 weeks ago\nTotal: 1.25GB\n".to_vec(),
            error: None,
        })).unwrap();
        let error = report
            .record_batch(
                &["def".into(), "ghi".into()],
                Ok(CommandOutput {
                    stdout: b"ID  RECLAIMABLE  SIZE    LAST ACCESSED\ndef* true 500kB 8 days ago\n"
                        .to_vec(),
                    error: Some(io::Error::other("engine disconnected")),
                }),
            )
            .unwrap_err();
        assert_eq!(report.bytes, Some(1_250_500_000));
        assert_eq!(error.to_string(), "engine disconnected");
    }

    #[test]
    fn disk_usage_is_absent_when_daemon_query_fails() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let endpoint = format!("unix://{}", home.join("docker.sock").display());
        let docker = home.join("docker");
        let json = serde_json::to_string(&endpoint).unwrap();
        fs::write(
            &docker,
            format!("#!/bin/sh\ncase \"$1\" in context) printf '%s\\n' '{json}' ;; *) echo 'Cannot connect to the Docker daemon' >&2; exit 1 ;; esac\n"),
        ).unwrap();
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();
        let tools = CacheTools::new(home.clone(), vec![home]);
        assert!(DockerEngine::current(&tools).is_none());

        let engine = DockerEngine {
            tools,
            endpoint,
            buildx_config: tempfile::tempdir_in(temp.path()).unwrap(),
        };
        assert!(engine.disk_usage(Duration::from_secs(168 * 3600)).is_none());
    }
}

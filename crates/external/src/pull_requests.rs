use crate::developer_caches::{CacheTools, run};
use serde::Deserialize;
use std::{path::Path, time::Duration};

pub fn open_number(home: &Path, worktree: &Path, branch: &str) -> Option<u64> {
    let mut command = CacheTools::for_account(home.to_owned()).command("gh", worktree)?;
    command.env_remove("GH_REPO");
    let output = run(
        command.args([
            "pr", "list", "--head", branch, "--state", "open", "--json", "number", "--limit", "1",
        ]),
        Duration::from_secs(10),
    )
    .ok()?
    .success()
    .ok()?;
    parse_number(&output)
}

fn parse_number(output: &[u8]) -> Option<u64> {
    #[derive(Deserialize)]
    struct PullRequest {
        number: u64,
    }

    let requests: Vec<PullRequest> = serde_json::from_slice(output).ok()?;
    requests.first().map(|pr| pr.number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_open_pull_request_or_returns_none() {
        assert_eq!(parse_number(br#"[{"number":4321}]"#), Some(4321));
        for output in [b"[]".as_slice(), b"invalid", br#"[{"number":"4321"}]"#] {
            assert_eq!(parse_number(output), None);
        }
    }
}

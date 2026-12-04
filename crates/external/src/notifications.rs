pub(crate) const OSC_9_PREFIX: &[u8] = b"9;";
pub(crate) const OSC_777_PREFIX: &[u8] = b"777;";

#[derive(Debug, PartialEq)]
pub struct Notification {
    pub title: Option<String>,
    pub message: Option<String>,
}

pub(crate) fn parse_notification(body: &[u8]) -> Option<Notification> {
    if let Some(message) = body.strip_prefix(OSC_9_PREFIX) {
        let message = std::str::from_utf8(message).ok()?;
        if matches!(
            message.split(';').next(),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "10" | "11" | "12")
        ) {
            return None;
        }
        let message = normalize_notification_text(message)?;
        return Some(Notification {
            title: None,
            message: Some(message),
        });
    }

    let text = body
        .strip_prefix(OSC_777_PREFIX)?
        .strip_prefix(b"notify;")?;
    let mut fields = std::str::from_utf8(text).ok()?.splitn(2, ';');
    let title = normalize_notification_text(fields.next()?);
    let message = fields.next().and_then(normalize_notification_text);
    (title.is_some() || message.is_some()).then_some(Notification { title, message })
}

fn normalize_notification_text(text: &str) -> Option<String> {
    let text = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{MAX_SEQUENCE_BYTES, Sequence, tests::scan_all};

    #[test]
    fn scanner_finds_notifications_across_reads_at_both_terminators() {
        for (body, title, message) in [
            ("9;check this", None, "check this"),
            ("777;notify;Build;check this", Some("Build"), "check this"),
        ] {
            for terminator in ["\x07", "\x1b\\"] {
                let osc = format!("\x1b]{body}{terminator}");
                let bytes = format!("before{osc}after");
                let chunks: Vec<_> = bytes.as_bytes().chunks(1).collect();
                assert_eq!(
                    scan_all(&chunks),
                    vec![(
                        "before".len() + osc.len() - 1,
                        1,
                        Sequence::Notification(Notification {
                            title: title.map(str::to_owned),
                            message: Some(message.into()),
                        }),
                    )],
                );
            }
        }
    }

    #[test]
    fn scanner_discards_oversized_notifications_and_unrelated_osc_numbers() {
        assert!(
            scan_all(&[b"\x1b]90;message\x07\x1b]99;message\x1b\\\x1b]7770;notify;title\x07"])
                .is_empty()
        );
        for prefix in ["9;", "777;notify;;"] {
            for terminator in ["\x07", "\x1b\\"] {
                let message = "a".repeat(MAX_SEQUENCE_BYTES - 2 - prefix.len() - terminator.len());
                let fitting = format!("\x1b]{prefix}{message}{terminator}");
                let oversized = format!("\x1b]{prefix}{message}a{terminator}");
                assert_eq!(scan_all(&[fitting.as_bytes()]).len(), 1);
                assert!(scan_all(&[oversized.as_bytes()]).is_empty());
            }
        }
    }

    #[test]
    fn notifications_normalize_text_and_keep_all_body_fields() {
        for (body, title, message) in [
            ("9; \n\t첫\u{7f}\0\u{85} 알림 \r", None, Some("첫 알림")),
            ("9;123456", None, Some("123456")),
            ("9;13", None, Some("13")),
            ("9;0", None, Some("0")),
            ("9;04;1", None, Some("04;1")),
            ("9; 4;1", None, Some("4;1")),
            ("9;4x", None, Some("4x")),
            ("9;123 is text;more", None, Some("123 is text;more")),
            ("9; \t 123;more", None, Some("123;more")),
            ("9;;123", None, Some(";123")),
            ("9;١٢٣;more", None, Some("١٢٣;more")),
            ("777;notify;title", Some("title"), None),
            ("777;notify;\t title \n;\t", Some("title"), None),
            ("777;notify;;body", None, Some("body")),
            (
                "777;notify;\u{2003}Build\r\n result;first\tline; second\u{9f}line\n",
                Some("Build result"),
                Some("first line; second line"),
            ),
        ] {
            let notification = parse_notification(body.as_bytes()).unwrap();
            assert_eq!(
                (
                    notification.title.as_deref(),
                    notification.message.as_deref()
                ),
                (title, message)
            );
        }
    }

    #[test]
    fn empty_invalid_and_conemu_notifications_are_ignored() {
        for body in [
            &b"9;"[..],
            b"9; \n\x00",
            b"9;4;1;50",
            b"9;12",
            b"9;1",
            b"9;9;/tmp",
            b"9;12;x",
            b"9;bad\xff",
            b"777;notify",
            b"777;notify;",
            b"777;notify;\n;\t",
            b"777;notify;bad\xff;body",
            b"777;notify;title;bad\xff",
            b"777;other;title;body",
            b"777;",
        ] {
            assert_eq!(parse_notification(body), None, "{body:?}");
        }
    }
}

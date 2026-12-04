use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) fn parse_rfc3339(value: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).ok()
}

pub(crate) fn parse_rfc3339_unix_ms(value: &str) -> Option<i64> {
    i64::try_from(
        parse_rfc3339(value)?
            .unix_timestamp_nanos()
            .div_euclid(1_000_000),
    )
    .ok()
}

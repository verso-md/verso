/// Return the current UTC time as an ISO 8601 string with millisecond precision.
pub fn now_iso8601() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// Largest accepted gap between a client `created_at` and server time.
const CLIENT_CREATED_AT_MAX_SKEW: chrono::Duration = chrono::Duration::minutes(10);

/// Pick the `created_at` for a new comment or suggestion.
///
/// Uses the client value when it is in the same format as [`now_iso8601`]
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`) and within ±10 minutes of `now`; otherwise
/// falls back to `now`. Never fails: a bad client value only costs the retry
/// idempotency it was meant to provide.
pub fn resolve_created_at(client: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> String {
    const FMT: &str = "%Y-%m-%dT%H:%M:%S%.3fZ";
    if let Some(raw) = client {
        if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) {
            let parsed = parsed.with_timezone(&chrono::Utc);
            let canonical = parsed.format(FMT).to_string();
            if canonical == raw && (parsed - now).abs() <= CLIENT_CREATED_AT_MAX_SKEW {
                return canonical;
            }
        }
    }
    now.format(FMT).to_string()
}

/// `last_modified` for a mutation of an existing comment or suggestion:
/// `max(now, prev + 1ms)`. A client `created_at` may be up to 10 minutes ahead
/// of server time (see `resolve_created_at`), and items pulled from elsewhere
/// may carry another clock's timestamps; without this a mutation could get an
/// earlier `last_modified` than the record it replaces and lose under
/// last-writer-wins sync. `prev` that doesn't parse is ignored.
pub fn next_last_modified(prev: Option<&str>, now: &str) -> String {
    let Ok(now_dt) = chrono::DateTime::parse_from_rfc3339(now) else {
        return now.to_string();
    };
    let floor = prev
        .and_then(|p| chrono::DateTime::parse_from_rfc3339(p).ok())
        .map(|p| p + chrono::Duration::milliseconds(1));
    match floor {
        Some(f) if f > now_dt => f
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
        _ => now.to_string(),
    }
}

/// Return a deterministic merge timestamp: max(parent timestamps) + 1ms.
/// See [`verso_core::merge::merge_timestamp`].
pub fn merge_timestamp(parent_timestamps: &[&str]) -> String {
    verso_core::merge::merge_timestamp(parent_timestamps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn test_resolve_created_at_accepts_client_value_within_skew() {
        let now = at("2026-01-01T12:00:00.000Z");
        for client in [
            "2026-01-01T12:00:00.123Z",
            "2026-01-01T11:50:00.000Z",
            "2026-01-01T12:10:00.000Z",
        ] {
            assert_eq!(resolve_created_at(Some(client), now), client);
        }
    }

    #[test]
    fn test_next_last_modified_is_monotonic() {
        let now = "2026-01-01T12:00:00.000Z";
        // Previous value in the past: server time wins.
        assert_eq!(
            next_last_modified(Some("2026-01-01T11:59:00.000Z"), now),
            now
        );
        // Previous value ahead (accepted future client created_at): prev + 1ms.
        assert_eq!(
            next_last_modified(Some("2026-01-01T12:05:00.000Z"), now),
            "2026-01-01T12:05:00.001Z"
        );
        // Equal: still strictly after.
        assert_eq!(
            next_last_modified(Some(now), now),
            "2026-01-01T12:00:00.001Z"
        );
        assert_eq!(next_last_modified(None, now), now);
        assert_eq!(next_last_modified(Some("garbage"), now), now);
    }

    #[test]
    fn test_resolve_created_at_falls_back_to_now() {
        let now = at("2026-01-01T12:00:00.000Z");
        for client in [
            None,
            Some("not-a-date"),
            Some(""),
            Some("2026-01-01T11:49:59.999Z"),      // > 10 min behind
            Some("2026-01-01T12:10:00.001Z"),      // > 10 min ahead
            Some("2026-01-01T12:00:00Z"),          // no milliseconds
            Some("2026-01-01T12:00:00.000+00:00"), // not `Z`
            Some("2026-01-01T12:00:00.000123Z"),   // sub-ms precision
        ] {
            assert_eq!(
                resolve_created_at(client, now),
                "2026-01-01T12:00:00.000Z",
                "client={client:?}"
            );
        }
    }

    #[test]
    fn test_merge_timestamp_uses_max_plus_one_ms() {
        let ts = merge_timestamp(&["2026-01-01T00:00:00.000Z", "2026-01-02T00:00:00.000Z"]);
        assert_eq!(ts, "2026-01-02T00:00:00.001Z");
    }

    #[test]
    fn test_merge_timestamp_single_parent() {
        let ts = merge_timestamp(&["2026-03-15T12:34:56.789Z"]);
        assert_eq!(ts, "2026-03-15T12:34:56.790Z");
    }

    #[test]
    fn test_merge_timestamp_deterministic() {
        // Same inputs in different order → same result
        let ts1 = merge_timestamp(&["2026-01-01T00:00:00.000Z", "2026-06-01T00:00:00.000Z"]);
        let ts2 = merge_timestamp(&["2026-06-01T00:00:00.000Z", "2026-01-01T00:00:00.000Z"]);
        assert_eq!(ts1, ts2);
    }

    #[test]
    fn test_merge_timestamp_ms_precision_preserved() {
        let ts = merge_timestamp(&["2026-01-01T00:00:00.999Z"]);
        assert_eq!(
            ts, "2026-01-01T00:00:01.000Z",
            "millisecond rollover should work"
        );
    }

    #[test]
    fn test_merge_timestamp_empty_uses_epoch() {
        // No parseable timestamps → deterministic epoch fallback (not wall clock)
        let ts = merge_timestamp(&[]);
        assert_eq!(ts, "1970-01-01T00:00:00.001Z");
    }

    #[test]
    fn test_merge_timestamp_all_invalid_uses_epoch() {
        // Non-empty but all-unparseable → same deterministic fallback
        let ts = merge_timestamp(&["not-a-date", "also-bad"]);
        assert_eq!(ts, "1970-01-01T00:00:00.001Z");
    }

    #[test]
    fn test_merge_timestamp_near_max_does_not_panic() {
        // A very large but representable timestamp (year 9999) exercises the
        // checked_add_signed overflow path. The +1ms overflows, so the result
        // saturates back to base — no panic, and determinism is preserved.
        let near_max = "9999-12-31T23:59:59.999Z";
        let result = merge_timestamp(&[near_max]);
        // Must not panic; result must be a valid timestamp
        chrono::DateTime::parse_from_rfc3339(&result)
            .expect("result should be valid RFC 3339 near DateTime::MAX");
    }

    #[test]
    fn test_now_iso8601_has_millisecond_precision() {
        let ts = now_iso8601();
        // Verify the timestamp ends with .NNNZ (exactly 3 fractional digits)
        assert!(ts.ends_with('Z'), "should end with Z, got: {ts}");
        let dot_pos = ts
            .rfind('.')
            .expect("should contain a dot for fractional seconds");
        let frac = &ts[dot_pos + 1..ts.len() - 1]; // between '.' and 'Z'
        assert_eq!(
            frac.len(),
            3,
            "should have exactly 3 fractional digits, got: {frac}"
        );
        assert!(
            frac.chars().all(|c| c.is_ascii_digit()),
            "fractional part should be all digits, got: {frac}"
        );
        // Verify it parses back correctly
        chrono::DateTime::parse_from_rfc3339(&ts).expect("should be valid RFC 3339 timestamp");
    }
}

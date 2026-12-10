// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! The `ListTasks` order and its keyset page tokens.
//!
//! Tasks are listed by status timestamp, newest first (A2A 1.0.1 §3.1.4). A
//! page token names the last task of the previous page by its sort key, so
//! tasks created or updated between two pages cannot shift the next page.

use std::cmp::Ordering;

use a2a::{A2AError, Task};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, SecondsFormat, Utc};

/// Tag of the status-timestamp order, so another order can have its own tokens.
const STATUS_TIMESTAMP_ORDER: &str = "s1";

/// A task's place in the `ListTasks` order: newest status timestamp first, a
/// task without one after every task that has one, then task id ascending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListKey {
    timestamp: Option<DateTime<Utc>>,
    id: String,
}

impl ListKey {
    pub(crate) fn of(task: &Task) -> Self {
        ListKey {
            timestamp: task.status.timestamp,
            id: task.id.clone(),
        }
    }

    /// The page token that resumes the listing after this key.
    pub(crate) fn to_token(&self) -> String {
        let timestamp = self
            .timestamp
            .map(|t| t.to_rfc3339_opts(SecondsFormat::Nanos, true))
            .unwrap_or_default();
        URL_SAFE_NO_PAD.encode(format!(
            "{STATUS_TIMESTAMP_ORDER}\n{timestamp}\n{}",
            self.id
        ))
    }

    /// The key a page token resumes after. An absent or empty token is the
    /// first page; anything this module did not produce is `INVALID_PARAMS`.
    pub(crate) fn from_token(token: Option<&str>) -> Result<Option<Self>, A2AError> {
        match token {
            None | Some("") => Ok(None),
            Some(token) => Self::decode(token)
                .map(Some)
                .ok_or_else(|| A2AError::invalid_params("invalid page token")),
        }
    }

    fn decode(token: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
        let text = String::from_utf8(bytes).ok()?;
        let mut fields = text.splitn(3, '\n');
        if fields.next()? != STATUS_TIMESTAMP_ORDER {
            return None;
        }
        let timestamp = match fields.next()? {
            "" => None,
            value => Some(
                DateTime::parse_from_rfc3339(value)
                    .ok()?
                    .with_timezone(&Utc),
            ),
        };
        let id = fields.next()?.to_string();
        Some(ListKey { timestamp, id })
    }
}

impl Ord for ListKey {
    fn cmp(&self, other: &Self) -> Ordering {
        // `None < Some`, so comparing `other` to `self` puts newer first and
        // a missing timestamp last.
        other
            .timestamp
            .cmp(&self.timestamp)
            .then_with(|| self.id.cmp(&other.id))
    }
}

impl PartialOrd for ListKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use a2a::error_code;

    fn key(timestamp: Option<&str>, id: &str) -> ListKey {
        ListKey {
            timestamp: timestamp
                .map(|t| DateTime::parse_from_rfc3339(t).unwrap().with_timezone(&Utc)),
            id: id.into(),
        }
    }

    #[test]
    fn test_order_is_newest_first_then_id_with_missing_timestamps_last() {
        let mut keys = [
            key(None, "a"),
            key(Some("2025-01-01T00:00:00Z"), "z"),
            key(Some("2025-01-02T00:00:00Z"), "m"),
            key(Some("2025-01-01T00:00:00Z"), "b"),
        ];
        keys.sort();
        let ids: Vec<_> = keys.iter().map(|k| k.id.as_str()).collect();
        assert_eq!(ids, ["m", "b", "z", "a"]);
    }

    #[test]
    fn test_token_round_trips_nanoseconds_ids_and_missing_timestamps() {
        for original in [
            key(Some("2025-01-01T00:00:00.123456789Z"), "t-1"),
            key(Some("2025-01-01T01:00:00+01:00"), "id with\nnewline"),
            key(None, "t-2"),
            key(None, ""),
        ] {
            let token = original.to_token();
            assert!(
                token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "{token}"
            );
            let decoded = ListKey::from_token(Some(&token)).unwrap();
            assert_eq!(decoded, Some(original));
        }
    }

    #[test]
    fn test_absent_and_empty_tokens_mean_the_first_page() {
        assert_eq!(ListKey::from_token(None).unwrap(), None);
        assert_eq!(ListKey::from_token(Some("")).unwrap(), None);
    }

    #[test]
    fn test_foreign_tokens_are_invalid_params() {
        let other_order = URL_SAFE_NO_PAD.encode("c1\n\nt-1");
        let bad_timestamp = URL_SAFE_NO_PAD.encode("s1\nyesterday\nt-1");
        let truncated = URL_SAFE_NO_PAD.encode("s1\n");
        for token in [
            "2",
            "not a token",
            "%%%",
            other_order.as_str(),
            bad_timestamp.as_str(),
            truncated.as_str(),
        ] {
            let err = ListKey::from_token(Some(token)).unwrap_err();
            assert_eq!(err.code, error_code::INVALID_PARAMS, "{token:?}");
            assert_eq!(err.message, "invalid page token", "{token:?}");
        }
    }
}

// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! The `ListTasks` orders and their keyset page tokens.
//!
//! A 1.0 caller gets tasks by status timestamp (A2A 1.0.1 §3.1.4), a 1.1
//! caller by `createdAt` (A2A 1.1 §3.1.4), newest first. A page token names
//! the last task of the previous page by its sort key, so tasks created or
//! updated between two pages cannot shift the next page. A token carries the
//! tag of its order and resumes no other.

use std::cmp::Ordering;

use a2a::{A2AError, Task};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, SecondsFormat, Utc};

use crate::compat::TaskOrder;

/// The tag of `order`'s tokens.
fn tag(order: TaskOrder) -> &'static str {
    match order {
        TaskOrder::StatusTimestampDesc => "s1",
        TaskOrder::CreatedAtDesc => "c1",
    }
}

/// A task's place in a `ListTasks` order: newest first, a task without the
/// order's timestamp after every task that has one, then task id ascending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListKey {
    timestamp: Option<DateTime<Utc>>,
    id: String,
}

impl ListKey {
    /// `task`'s key in `order`. `created_at` never changes once set, so in
    /// that order a task never moves.
    pub(crate) fn of(task: &Task, order: TaskOrder) -> Self {
        let timestamp = match order {
            TaskOrder::StatusTimestampDesc => task.status.timestamp,
            TaskOrder::CreatedAtDesc => task.created_at,
        };
        ListKey {
            timestamp,
            id: task.id.clone(),
        }
    }

    /// The page token that resumes the listing in `order` after this key.
    pub(crate) fn to_token(&self, order: TaskOrder) -> String {
        let timestamp = self
            .timestamp
            .map(|t| t.to_rfc3339_opts(SecondsFormat::Nanos, true))
            .unwrap_or_default();
        URL_SAFE_NO_PAD.encode(format!("{}\n{timestamp}\n{}", tag(order), self.id))
    }

    /// The key a page token resumes `order` after. An absent or empty token
    /// is the first page; anything this module did not produce for `order`
    /// is `INVALID_PARAMS`.
    pub(crate) fn from_token(
        token: Option<&str>,
        order: TaskOrder,
    ) -> Result<Option<Self>, A2AError> {
        match token {
            None | Some("") => Ok(None),
            Some(token) => Self::decode(token, order)
                .map(Some)
                .ok_or_else(|| A2AError::invalid_params("invalid page token")),
        }
    }

    fn decode(token: &str, order: TaskOrder) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
        let text = String::from_utf8(bytes).ok()?;
        let mut fields = text.splitn(3, '\n');
        if fields.next()? != tag(order) {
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

    const ORDERS: [TaskOrder; 2] = [TaskOrder::StatusTimestampDesc, TaskOrder::CreatedAtDesc];

    #[test]
    fn test_each_order_keys_a_task_by_its_own_timestamp() {
        let at = |s| DateTime::from_timestamp(s, 0);
        let mut task = Task::new("t", "c", a2a::TaskStatus::new(a2a::TaskState::Working));
        (task.status.timestamp, task.created_at) = (at(2), at(1));
        let status = ListKey::of(&task, TaskOrder::StatusTimestampDesc);
        assert_eq!(status.timestamp, at(2));
        assert_eq!(
            ListKey::of(&task, TaskOrder::CreatedAtDesc).timestamp,
            at(1)
        );
    }

    #[test]
    fn test_token_round_trips_nanoseconds_ids_and_missing_timestamps() {
        for (original, order) in [
            key(Some("2025-01-01T00:00:00.123456789Z"), "t-1"),
            key(Some("2025-01-01T01:00:00+01:00"), "id with\nnewline"),
            key(None, "t-2"),
            key(None, ""),
        ]
        .into_iter()
        .flat_map(|key| ORDERS.map(|order| (key.clone(), order)))
        {
            let token = original.to_token(order);
            assert!(
                token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "{token}"
            );
            let decoded = ListKey::from_token(Some(&token), order).unwrap();
            assert_eq!(decoded, Some(original));
        }
    }

    /// The status-timestamp tokens are the ones a 1.0 server issued before.
    #[test]
    fn test_status_timestamp_tokens_are_unchanged() {
        let token =
            key(Some("2025-01-01T00:00:00Z"), "t-1").to_token(TaskOrder::StatusTimestampDesc);
        let text = URL_SAFE_NO_PAD.decode(token).unwrap();
        assert_eq!(text, b"s1\n2025-01-01T00:00:00.000000000Z\nt-1");
    }

    #[test]
    fn test_absent_and_empty_tokens_mean_the_first_page() {
        for order in ORDERS {
            assert_eq!(ListKey::from_token(None, order).unwrap(), None);
            assert_eq!(ListKey::from_token(Some(""), order).unwrap(), None);
        }
    }

    #[test]
    fn test_foreign_tokens_are_invalid_params() {
        let [status, created] = ORDERS;
        for (order, other) in [(status, created), (created, status)] {
            let other_order = URL_SAFE_NO_PAD.encode(format!("{}\n\nt-1", tag(other)));
            let bad_timestamp = URL_SAFE_NO_PAD.encode(format!("{}\nyesterday\nt-1", tag(order)));
            let truncated = URL_SAFE_NO_PAD.encode(format!("{}\n", tag(order)));
            for token in [
                "2",
                "not a token",
                "%%%",
                other_order.as_str(),
                bad_timestamp.as_str(),
                truncated.as_str(),
            ] {
                let err = ListKey::from_token(Some(token), order).unwrap_err();
                assert_eq!(err.code, error_code::INVALID_PARAMS, "{token:?}");
                assert_eq!(err.message, "invalid page token", "{token:?}");
            }
        }
    }
}

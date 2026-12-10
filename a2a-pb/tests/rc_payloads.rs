// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Payloads from the 1.1 release candidate. Field 5 of `GetTaskRequest`, 6 of
//! `SendMessageConfiguration` and 9 of `ListTasksRequest` were an
//! `optional int32 timeline_length` there; 1.1 gives these numbers to a
//! `TaskView`.

use a2a_pb::{TaskView, protojson};
use prost::Message;

/// The rc shapes, cut down to the field that changed meaning.
#[derive(Clone, PartialEq, Message)]
struct RcGetTaskRequest {
    #[prost(string, tag = "2")]
    id: String,
    #[prost(int32, optional, tag = "5")]
    timeline_length: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
struct RcSendMessageConfiguration {
    #[prost(int32, optional, tag = "6")]
    timeline_length: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
struct RcListTasksRequest {
    #[prost(int32, optional, tag = "9")]
    timeline_length: Option<i32>,
}

#[test]
fn an_rc_timeline_length_in_json_is_not_read_as_a_view() {
    let get: protojson::GetTaskRequest =
        serde_json::from_str(r#"{"id":"t1","timelineLength":2}"#).unwrap();
    assert_eq!(get.id, "t1");
    assert_eq!(get.view, TaskView::Unspecified as i32);

    let config: protojson::SendMessageConfiguration =
        serde_json::from_str(r#"{"timelineLength":2}"#).unwrap();
    assert_eq!(config.task_view, TaskView::Unspecified as i32);

    let list: protojson::ListTasksRequest =
        serde_json::from_str(r#"{"timelineLength":2}"#).unwrap();
    assert_eq!(list.view, TaskView::Unspecified as i32);
}

/// The binary wire has no names: an rc length is read as the view with the
/// same number. Lengths past the last `TaskView` are no view at all.
#[test]
fn an_rc_timeline_length_in_protobuf_is_no_view_past_the_enum() {
    let bytes = RcGetTaskRequest {
        id: "t1".into(),
        timeline_length: Some(10),
    }
    .encode_to_vec();
    let get = a2a_pb::GetTaskRequest::decode(bytes.as_slice()).unwrap();
    assert_eq!(get.id, "t1");
    assert_eq!(get.view, 10);
    assert!(TaskView::try_from(get.view).is_err());

    let bytes = RcSendMessageConfiguration {
        timeline_length: Some(10),
    }
    .encode_to_vec();
    let config = a2a_pb::SendMessageConfiguration::decode(bytes.as_slice()).unwrap();
    assert!(TaskView::try_from(config.task_view).is_err());

    let bytes = RcListTasksRequest {
        timeline_length: Some(10),
    }
    .encode_to_vec();
    let list = a2a_pb::ListTasksRequest::decode(bytes.as_slice()).unwrap();
    assert!(TaskView::try_from(list.view).is_err());
}

/// Lengths 1 and 2 cannot be told apart from `TASK_VIEW_FULL` and
/// `TASK_VIEW_SUMMARY`; this pins that limit rather than hiding it.
#[test]
fn an_rc_timeline_length_of_one_or_two_reads_as_a_view_in_protobuf() {
    for (length, view) in [(1, TaskView::Full), (2, TaskView::Summary)] {
        let bytes = RcGetTaskRequest {
            id: "t1".into(),
            timeline_length: Some(length),
        }
        .encode_to_vec();
        let get = a2a_pb::GetTaskRequest::decode(bytes.as_slice()).unwrap();
        assert_eq!(get.view(), view);
    }
}

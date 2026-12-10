use crate::issues::{AppendComment, CommentReceipt, IssueList};
use crate::references::{explicit_project_id, positive_issue_number, valid_instance_id};
use serde_json::{Value, json};

#[test]
fn comment_wire_forms_normalize_absent_versions() {
    let versioned = json!({"request_id":"7f5cb82f-6f4e-4261-a5f5-30ee060241a2",
                           "base_version":12,"body":"test note"});
    for mut req in [
        json!({"request_id":versioned["request_id"], "body":"test note"}),
        versioned.clone(),
        json!({"blind":false, "base_version":12, "request_id":versioned["request_id"], "body":"test note"}),
        json!({"blind":true, "base_version":null, "request_id":versioned["request_id"], "body":"test note"}),
    ] {
        let value: AppendComment = serde_json::from_value(req.clone()).unwrap();
        if req.get("base_version").is_some_and(Value::is_null) {
            req.as_object_mut().unwrap().remove("base_version");
        }
        assert_eq!(serde_json::to_value(value).unwrap(), req);
    }
    // The old HTTP contract allows omitting blind, but not null or a string.
    for rejected in [Value::Null, json!("false")] {
        let mut invalid = versioned.clone();
        invalid["blind"] = rejected;
        assert!(serde_json::from_value::<AppendComment>(invalid).is_err());
    }
    let receipt = json!({"issue_version":13,"sequence":87});
    let typed: CommentReceipt = serde_json::from_value(receipt.clone()).unwrap();
    assert_eq!(serde_json::to_value(typed).unwrap(), receipt);
}

#[test]
fn absent_issue_filters_and_scoped_reference_rules_are_stable() {
    let query: IssueList = serde_json::from_value(json!({"limit":2,"cursor":"abc"})).unwrap();
    assert!(!query.claimed);
    assert_eq!(query.limit, Some(2));
    assert_eq!(query.cursor.as_deref(), Some("abc"));
    assert!(serde_json::from_value::<IssueList>(json!({"project":"oops"})).is_err());
    assert!(valid_instance_id("work-2"));
    assert!(!valid_instance_id("work_ops"));
    assert_eq!(explicit_project_id("ops_2"), Ok("ops_2"));
    assert!(explicit_project_id("auto").is_err());
    assert!(explicit_project_id("work/ops").is_err());
    assert_eq!(positive_issue_number("0042"), Some(42));
    for invalid in ["0", "-1", "+1", "work/1", "9223372036854775808"] {
        assert!(positive_issue_number(invalid).is_none());
    }
}

use treering_core::types::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn fixtures() -> Value {
    serde_json::from_str(include_str!("../../tests/fixtures/contracts-parity.json")).unwrap()
}

fn roundtrip<T: Serialize + DeserializeOwned>(value: &Value) {
    let decoded: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), *value);
}

fn request(kind: &str) -> Value {
    fixtures()["runActionRequests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["action"]["kind"] == kind)
        .unwrap_or_else(|| panic!("missing {kind} fixture"))
        .clone()
}

fn step(status: &str, message: &str) -> Value {
    json!({"step":"checkout","target":"feature","status":status,"message":message})
}

fn request_sp3(kind: &str) -> Value {
    fixtures()["runActionRequestsSp3"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["action"]["kind"] == kind)
        .unwrap_or_else(|| panic!("missing SP3 {kind} fixture"))
        .clone()
}

#[test]
fn new_error_codes_roundtrip() {
    for code in ["invalidName", "notConfigured", "cancelled"] {
        roundtrip::<ErrorCode>(&json!(code));
    }
    for wrong in ["InvalidName", "INVALIDNAME", "invalid_name", "NotConfigured", "Cancelled"] {
        assert!(serde_json::from_value::<ErrorCode>(json!(wrong)).is_err(), "accepted {wrong}");
    }
}

#[test]
fn sp1_samples_roundtrip() {
    let f = fixtures();
    for sample in f["runActionRequests"].as_array().unwrap() {
        roundtrip::<RunActionRequest>(sample);
    }
    for name in ["succeeded", "failed", "confirmationRequired"] {
        roundtrip::<ActionResult>(&f["actionResults"][name]);
    }
    roundtrip::<CancelActionRequest>(&f["cancelActionRequest"]);
    roundtrip::<CancelActionResult>(&f["cancelActionResult"]);
    roundtrip::<TagDetailsRequest>(&f["tagDetailsRequest"]);
    roundtrip::<TagDetails>(&f["tagDetails"]);
}

#[test]
fn unknown_fields_rejected() {
    let f = fixtures();
    let mut bad = f["runActionRequests"][0].clone();
    bad["extra"] = json!(true);
    assert!(serde_json::from_value::<RunActionRequest>(bad).is_err());

    for sample in f["runActionRequests"].as_array().unwrap() {
        for extra in ["extra", "args", "path"] {
            let mut bad = sample.clone();
            bad["action"][extra] = json!("x");
            assert!(serde_json::from_value::<RunActionRequest>(bad).is_err(), "accepted action.{extra} for {}", sample["action"]["kind"]);
        }
    }
    let mut bad = request("merge");
    bad["action"]["target"]["extra"] = json!(1);
    assert!(serde_json::from_value::<RunActionRequest>(bad).is_err());
    let mut bad = f["actionResults"]["confirmationRequired"].clone();
    bad["confirmation"]["extra"] = json!(1);
    assert!(serde_json::from_value::<ActionResult>(bad).is_err());
    let mut bad = f["actionResults"]["succeeded"].clone();
    bad["steps"][0]["extra"] = json!(1);
    assert!(serde_json::from_value::<ActionResult>(bad).is_err());
    let mut bad = f["actionResults"]["succeeded"].clone();
    bad["extra"] = json!(1);
    assert!(serde_json::from_value::<ActionResult>(bad).is_err());

    let mut tag = f["tagDetails"].clone();
    tag["extra"] = json!(1);
    assert!(serde_json::from_value::<TagDetails>(tag).is_err());
    let mut tag = f["tagDetails"].clone();
    tag["signature"] = json!({"status":"G","signer":"A","key":"K","extra":1});
    assert!(serde_json::from_value::<TagDetails>(tag).is_err());
    let mut cancel = f["cancelActionRequest"].clone();
    cancel["extra"] = json!(1);
    assert!(serde_json::from_value::<CancelActionRequest>(cancel).is_err());

    let raw = serde_json::to_string(&f["runActionRequests"][4]).unwrap();
    let duplicated = raw.replacen(r#""kind":"deleteBranch""#, r#""kind":"deleteBranch","kind":"deleteBranch""#, 1);
    assert_ne!(raw, duplicated);
    assert!(serde_json::from_str::<RunActionRequest>(&duplicated).is_err());

    for action in ["null", "true", "1", "[]", r#""deleteBranch""#] {
        let bad = format!(r#"{{"requestId":"r1","repoId":"repo_1","queryId":"query_2","action":{action}}}"#);
        assert!(serde_json::from_str::<RunActionRequest>(&bad).is_err(), "accepted action {action}");
    }
}

#[test]
fn required_nulls_are_explicit() {
    let f = fixtures();
    let mut removed = 0;
    for sample in f["runActionRequests"].as_array().unwrap() {
        for nullable in ["pullAfterwards", "parentIndex", "pushToRemote", "deleteOnRemote"] {
            if sample["action"].get(nullable).is_some() {
                let mut bad = sample.clone();
                bad["action"].as_object_mut().unwrap().remove(nullable);
                assert!(serde_json::from_value::<RunActionRequest>(bad).is_err(), "accepted missing {nullable} for {}", sample["action"]["kind"]);
                removed += 1;
            }
        }
    }
    assert_eq!(removed, 5);

    let mut bad = f["actionResults"]["succeeded"].clone();
    bad.as_object_mut().unwrap().remove("confirmation");
    assert!(serde_json::from_value::<ActionResult>(bad).is_err());
    for key in ["target", "message"] {
        let mut bad = f["actionResults"]["succeeded"].clone();
        bad["steps"][0].as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<ActionResult>(bad).is_err(), "accepted missing step.{key}");
    }
    let mut bad = f["tagDetails"].clone();
    bad.as_object_mut().unwrap().remove("signature");
    assert!(serde_json::from_value::<TagDetails>(bad).is_err());
}

#[test]
fn limits_rejected() {
    let mut req = request("deleteBranch");
    req["action"]["deleteOnRemotes"] = json!((0..16).map(|n| format!("origin{n}")).collect::<Vec<_>>());
    roundtrip::<RunActionRequest>(&req);
    req["action"]["deleteOnRemotes"].as_array_mut().unwrap().push(json!("origin16"));
    assert!(serde_json::from_value::<RunActionRequest>(req).is_err());

    let mut req = request("cherryPick");
    for good in [1, 255] {
        req["action"]["parentIndex"] = json!(good);
        roundtrip::<RunActionRequest>(&req);
    }
    for bad in [0, 256] {
        req["action"]["parentIndex"] = json!(bad);
        assert!(serde_json::from_value::<RunActionRequest>(req.clone()).is_err(), "accepted parentIndex {bad}");
    }

    let mut req = request("addTag");
    req["action"]["message"] = json!("x".repeat(65536));
    roundtrip::<RunActionRequest>(&req);
    req["action"]["message"] = json!("x".repeat(65537));
    assert!(serde_json::from_value::<RunActionRequest>(req).is_err());

    let f = fixtures();
    for (good, bad) in [(33usize, 34usize)] {
        let mut result = f["actionResults"]["failed"].clone();
        result["steps"] = json!(vec![step("succeeded", "ok"); good]);
        roundtrip::<ActionResult>(&result);
        result["steps"] = json!(vec![step("succeeded", "ok"); bad]);
        assert!(serde_json::from_value::<ActionResult>(result).is_err());
    }
    for (good, bad) in [(32usize, 33usize)] {
        let mut result = f["actionResults"]["failed"].clone();
        result["notices"] = json!(vec![json!({"code":"c","message":"m"}); good]);
        roundtrip::<ActionResult>(&result);
        result["notices"] = json!(vec![json!({"code":"c","message":"m"}); bad]);
        assert!(serde_json::from_value::<ActionResult>(result).is_err());
    }

    let mut result = f["actionResults"]["failed"].clone();
    result["steps"][0]["message"] = json!("x".repeat(4096));
    roundtrip::<ActionResult>(&result);
    result["steps"][0]["message"] = json!("x".repeat(4097));
    assert!(serde_json::from_value::<ActionResult>(result).is_err());

    let mut result: ActionResult = serde_json::from_value(f["actionResults"]["failed"].clone()).unwrap();
    result.steps = vec![
        ActionStep {
            step: StepKind::Checkout,
            target: Some("feature".into()),
            status: StepStatus::Succeeded,
            message: Some("ok".into()),
        };
        34
    ];
    assert!(serde_json::to_value(result).is_err());
}

#[test]
fn action_result_cross_field() {
    let f = fixtures();
    let mut succeeded = f["actionResults"]["succeeded"].clone();
    succeeded["confirmation"] = f["actionResults"]["confirmationRequired"]["confirmation"].clone();
    assert!(serde_json::from_value::<ActionResult>(succeeded).is_err());

    let mut required = f["actionResults"]["confirmationRequired"].clone();
    required["confirmation"] = Value::Null;
    assert!(serde_json::from_value::<ActionResult>(required).is_err());

    let mut failed = f["actionResults"]["failed"].clone();
    failed["confirmation"] = Value::Null;
    roundtrip::<ActionResult>(&failed);

    let mut result: ActionResult = serde_json::from_value(f["actionResults"]["succeeded"].clone()).unwrap();
    result.status = ActionStatus::ConfirmationRequired;
    assert!(serde_json::to_value(result).is_err());

    let mut result: ActionResult = serde_json::from_value(f["actionResults"]["confirmationRequired"].clone()).unwrap();
    result.confirmation = None;
    assert!(serde_json::to_value(result).is_err());
}

#[test]
fn exact_enum_values() {
    let kinds = ["checkout", "createBranch", "renameBranch", "deleteBranch", "merge", "commitSquash", "rebase", "cherryPick", "revert", "dropCommit", "reset", "addTag", "deleteTag"];
    assert_eq!(kinds.len(), 13);
    for kind in kinds {
        roundtrip::<StepKind>(&json!(kind));
        assert!(serde_json::from_value::<StepKind>(json!(kind.to_uppercase())).is_err(), "accepted {}", kind.to_uppercase());
    }
    assert!(serde_json::from_value::<StepKind>(json!("deleteRemoteBranches")).is_err());
    for mode in ["soft", "mixed", "hard"] {
        roundtrip::<ResetMode>(&json!(mode));
    }
    assert!(serde_json::from_value::<ResetMode>(json!("Hard")).is_err());
    for tag_type in ["annotated", "lightweight"] {
        roundtrip::<TagType>(&json!(tag_type));
    }
    assert!(serde_json::from_value::<TagType>(json!("Annotated")).is_err());
    for status in ["G", "U", "X", "Y", "R", "E", "B"] {
        roundtrip::<SignatureStatus>(&json!(status));
    }
    for bad in ["N", "g", "GG", ""] {
        assert!(serde_json::from_value::<SignatureStatus>(json!(bad)).is_err(), "accepted {bad}");
    }
    for status in ["succeeded", "failed", "cancelled", "confirmationRequired"] {
        roundtrip::<ActionStatus>(&json!(status));
    }
    assert!(serde_json::from_value::<ActionStatus>(json!("Succeeded")).is_err());
    assert!(serde_json::from_value::<ActionStatus>(json!("confirm")).is_err());
    for status in ["succeeded", "failed", "cancelled", "skipped"] {
        roundtrip::<StepStatus>(&json!(status));
    }
    assert!(serde_json::from_value::<StepStatus>(json!("Skipped")).is_err());

    roundtrip::<SignatureInfo>(&json!({"status":"G","signer":"alice@example.invalid","key":"SHA256:abc"}));
    let mut tag = fixtures()["tagDetails"].clone();
    tag["signature"] = json!({"status":"E","signer":"","key":""});
    roundtrip::<TagDetails>(&tag);
}

#[test]
fn sp2_samples_roundtrip() {
    let f = fixtures();
    for sample in f["loadGraphRequests"].as_array().unwrap() {
        roundtrip::<LoadGraphRequest>(sample);
    }
    roundtrip::<GraphResult>(&f["graphResult"]);
    for sample in f["changeDetailsRequests"].as_array().unwrap() {
        roundtrip::<ChangeDetailsRequest>(sample);
    }
    for name in ["commit", "stash", "uncommitted"] {
        roundtrip::<ChangeDetailsResult>(&f["changeDetailsResults"][name]);
    }
    roundtrip::<ChangeDiffRequest>(&f["changeDiffRequest"]);
    roundtrip::<ChangeDiffResult>(&f["changeDiffResult"]);
    for sample in f["runActionRequestsSp2"].as_array().unwrap() {
        roundtrip::<RunActionRequest>(sample);
    }
}

#[test]
fn graph_limits_rejected() {
    let f = fixtures();
    let loads = f["loadGraphRequests"].as_array().unwrap();
    let all = loads[0].clone();
    let more = loads[3].clone();
    for bad in [0, 100001] {
        let mut value = all.clone();
        value["count"] = json!(bad);
        assert!(serde_json::from_value::<LoadGraphRequest>(value).is_err(), "accepted load count {bad}");
    }
    for good in [1, 100000] {
        let mut value = all.clone();
        value["count"] = json!(good);
        roundtrip::<LoadGraphRequest>(&value);
    }
    for bad in [0, 5001] {
        let mut value = more.clone();
        value["count"] = json!(bad);
        assert!(serde_json::from_value::<LoadGraphRequest>(value).is_err(), "accepted more count {bad}");
    }
    let mut value = more.clone();
    value["count"] = json!(5000);
    roundtrip::<LoadGraphRequest>(&value);

    let branches = loads[2].clone();
    for (key, good, bad) in [("refIds", 64usize, 65usize), ("names", 64, 65), ("globs", 16, 17)] {
        let mut value = branches.clone();
        value["selection"][key] = json!((0..good).map(|n| format!("v{n}")).collect::<Vec<_>>());
        roundtrip::<LoadGraphRequest>(&value);
        value["selection"][key] = json!((0..bad).map(|n| format!("v{n}")).collect::<Vec<_>>());
        assert!(serde_json::from_value::<LoadGraphRequest>(value).is_err(), "accepted {bad} {key}");
    }
    let mut value = branches.clone();
    value["options"]["hiddenRemotes"] = json!((0..64).map(|n| format!("r{n}")).collect::<Vec<_>>());
    roundtrip::<LoadGraphRequest>(&value);
    value["options"]["hiddenRemotes"] = json!((0..65).map(|n| format!("r{n}")).collect::<Vec<_>>());
    assert!(serde_json::from_value::<LoadGraphRequest>(value).is_err());

    let graph = f["graphResult"].clone();
    let mut value = graph.clone();
    value["refs"] = json!(vec![graph["refs"][0].clone(); 5001]);
    assert!(serde_json::from_value::<GraphResult>(value).is_err(), "accepted 5001 refs");
    let mut value = graph.clone();
    value["remotes"] = json!((0..1001).map(|n| format!("r{n}")).collect::<Vec<_>>());
    assert!(serde_json::from_value::<GraphResult>(value).is_err(), "accepted 1001 remotes");
    let mut value = graph.clone();
    value["commits"][0]["labels"] = json!(vec![graph["commits"][0]["labels"][0].clone(); 5001]);
    assert!(serde_json::from_value::<GraphResult>(value).is_err(), "accepted 5001 labels");
    let mut value = f["changeDetailsResults"]["uncommitted"].clone();
    value["files"] = json!(vec![value["files"][0].clone(); 10001]);
    assert!(serde_json::from_value::<ChangeDetailsResult>(value).is_err(), "accepted 10001 files");
}

#[test]
fn graph_unknown_fields_rejected() {
    let f = fixtures();
    let mut value = f["loadGraphRequests"][0].clone();
    value["options"]["extra"] = json!(1);
    assert!(serde_json::from_value::<LoadGraphRequest>(value).is_err());
    let mut value = f["loadGraphRequests"][2].clone();
    value["selection"]["extra"] = json!(1);
    assert!(serde_json::from_value::<LoadGraphRequest>(value).is_err());
    let mut value = f["changeDetailsRequests"][0].clone();
    value["target"]["extra"] = json!(1);
    assert!(serde_json::from_value::<ChangeDetailsRequest>(value).is_err());
    let mut value = f["runActionRequestsSp2"][0].clone();
    value["action"]["extra"] = json!(1);
    assert!(serde_json::from_value::<RunActionRequest>(value).is_err());

    for bad in ["null", "[]", r#""all""#, "1", "true"] {
        let mut value = f["loadGraphRequests"][0].clone();
        value["selection"] = serde_json::from_str(bad).unwrap();
        assert!(serde_json::from_value::<LoadGraphRequest>(value).is_err(), "accepted selection {bad}");
    }
    for bad in ["null", "[]", r#""stashPush""#, "1"] {
        let mut value = f["runActionRequestsSp2"][0].clone();
        value["action"] = serde_json::from_str(bad).unwrap();
        assert!(serde_json::from_value::<RunActionRequest>(value).is_err(), "accepted action {bad}");
        let mut value = f["changeDetailsRequests"][0].clone();
        value["target"] = serde_json::from_str(bad).unwrap();
        assert!(serde_json::from_value::<ChangeDetailsRequest>(value).is_err(), "accepted target {bad}");
    }

    let raw = serde_json::to_string(&f["loadGraphRequests"][0]).unwrap();
    let duplicated = raw.replacen(r#""order":"date""#, r#""order":"date","order":"topo""#, 1);
    assert_ne!(raw, duplicated);
    assert!(serde_json::from_str::<LoadGraphRequest>(&duplicated).is_err());
    let raw = serde_json::to_string(&f["runActionRequestsSp2"][0]).unwrap();
    let duplicated = raw.replacen(r#""message":"message""#, r#""message":"message","message":"other""#, 1);
    assert_ne!(raw, duplicated);
    assert!(serde_json::from_str::<RunActionRequest>(&duplicated).is_err());
}

#[test]
fn effective_selection_accepts_128_resolved_ref_ids() {
    for count in [65usize, 128] {
        let value = json!({
            "kind": "branches",
            "refIds": (0..count).map(|n| format!("ref_{n}")).collect::<Vec<_>>(),
            "globs": []
        });
        roundtrip::<EffectiveSelection>(&value);
    }
    let value = json!({
        "kind": "branches",
        "refIds": (0..129).map(|n| format!("ref_{n}")).collect::<Vec<_>>(),
        "globs": []
    });
    assert!(serde_json::from_value::<EffectiveSelection>(value).is_err(), "accepted 129 effective refIds");
    let too_many = EffectiveSelection::Branches {
        ref_ids: (0..129).map(|n| format!("ref_{n}")).collect(),
        globs: vec![],
    };
    assert!(serde_json::to_value(too_many).is_err(), "serialized 129 effective refIds");

    let mut request = fixtures()["loadGraphRequests"][2].clone();
    request["selection"]["refIds"] = json!((0..65).map(|n| format!("ref_{n}")).collect::<Vec<_>>());
    assert!(serde_json::from_value::<LoadGraphRequest>(request).is_err(), "request refIds must stay 64");
}

#[test]
fn empty_variants_reject_payload_fields() {
    for kind in ["all", "head"] {
        let good = json!({"kind": kind});
        roundtrip::<GraphSelection>(&good);
        roundtrip::<EffectiveSelection>(&good);
        for bad in [
            json!({"kind": kind, "extra": 1}),
            json!({"kind": kind, "refIds": ["ref_1"]}),
            json!({"kind": kind, "extra": 1, "extra": 2}),
        ] {
            assert!(serde_json::from_value::<GraphSelection>(bad.clone()).is_err(), "GraphSelection accepted {bad}");
            assert!(serde_json::from_value::<EffectiveSelection>(bad.clone()).is_err(), "EffectiveSelection accepted {bad}");
        }
        for bad in ["null", "[]", "1", "true"] {
            let value: Value = serde_json::from_str(bad).unwrap();
            assert!(serde_json::from_value::<GraphSelection>(value.clone()).is_err(), "GraphSelection accepted {bad}");
            assert!(serde_json::from_value::<EffectiveSelection>(value).is_err(), "EffectiveSelection accepted {bad}");
        }
        let quoted = json!(kind);
        assert!(serde_json::from_value::<GraphSelection>(quoted.clone()).is_err(), "GraphSelection accepted bare string");
        assert!(serde_json::from_value::<EffectiveSelection>(quoted).is_err(), "EffectiveSelection accepted bare string");
        let duplicate = format!(r#"{{"kind":"{kind}","kind":"{}"}}"#, if kind == "all" { "head" } else { "all" });
        assert!(serde_json::from_str::<GraphSelection>(&duplicate).is_err(), "GraphSelection accepted duplicate kind");
        assert!(serde_json::from_str::<EffectiveSelection>(&duplicate).is_err(), "EffectiveSelection accepted duplicate kind");
        let duplicate_extra = format!(r#"{{"kind":"{kind}","extra":1,"extra":2}}"#);
        assert!(serde_json::from_str::<GraphSelection>(&duplicate_extra).is_err(), "GraphSelection accepted duplicate extra");
        assert!(serde_json::from_str::<EffectiveSelection>(&duplicate_extra).is_err(), "EffectiveSelection accepted duplicate extra");
    }

    roundtrip::<ChangeTarget>(&json!({"kind": "uncommitted"}));
    for bad in [
        json!({"kind": "uncommitted", "oid": "a"}),
        json!({"kind": "uncommitted", "extra": 1}),
        json!({"kind": "uncommitted", "extra": 1, "extra": 2}),
    ] {
        assert!(serde_json::from_value::<ChangeTarget>(bad.clone()).is_err(), "ChangeTarget accepted {bad}");
    }
    for bad in ["null", "[]", "1", "true", r#""uncommitted""#, r#"{"kind":"uncommitted","kind":"commit","oid":"a"}"#, r#"{"kind":"uncommitted","extra":1,"extra":2}"#] {
        assert!(serde_json::from_str::<ChangeTarget>(bad).is_err(), "ChangeTarget accepted {bad}");
    }
}

#[test]
fn graph_required_nulls_explicit() {
    let f = fixtures();
    let mut graph = f["graphResult"].clone();
    graph.as_object_mut().unwrap().remove("uncommitted");
    assert!(serde_json::from_value::<GraphResult>(graph).is_err());
    let mut graph = f["graphResult"].clone();
    graph["commits"][0].as_object_mut().unwrap().remove("stash");
    assert!(serde_json::from_value::<GraphResult>(graph).is_err());
    let mut graph = f["graphResult"].clone();
    graph["refs"][0].as_object_mut().unwrap().remove("remote");
    assert!(serde_json::from_value::<GraphResult>(graph).is_err());
    let mut graph = f["graphResult"].clone();
    graph["refs"][0].as_object_mut().unwrap().remove("objectOid");
    assert!(serde_json::from_value::<GraphResult>(graph).is_err());

    let mut stash = f["changeDetailsResults"]["stash"].clone();
    stash["target"].as_object_mut().unwrap().remove("untrackedOid");
    assert!(serde_json::from_value::<ChangeDetailsResult>(stash).is_err());
    let mut uncommitted = f["changeDetailsResults"]["uncommitted"].clone();
    uncommitted["files"][0]["to"].as_object_mut().unwrap().remove("objectOid");
    assert!(serde_json::from_value::<ChangeDetailsResult>(uncommitted).is_err());
    let mut commit = f["changeDetailsResults"]["commit"].clone();
    commit.as_object_mut().unwrap().remove("codeReview");
    assert!(serde_json::from_value::<ChangeDetailsResult>(commit).is_err());
    let mut commit = f["changeDetailsResults"]["commit"].clone();
    commit["commit"].as_object_mut().unwrap().remove("signature");
    assert!(serde_json::from_value::<ChangeDetailsResult>(commit).is_err());
}

#[test]
fn code_review_shape_enforced() {
    let f = fixtures();
    for bad in [json!({}), json!("review"), json!([]), json!(1), json!(true)] {
        let mut value = f["changeDetailsResults"]["commit"].clone();
        value["codeReview"] = bad;
        assert!(serde_json::from_value::<ChangeDetailsResult>(value).is_err());
    }
    let mut value = f["changeDetailsResults"]["commit"].clone();
    value["codeReview"] = Value::Null;
    roundtrip::<ChangeDetailsResult>(&value);
    roundtrip::<ChangeDetailsResult>(&f["changeDetailsResults"]["commitWithReview"]);
}

#[test]
fn change_diff_patch_cross_field() {
    let f = fixtures();
    let text = f["changeDiffResult"].clone();
    let mut value = text.clone();
    value["patch"] = Value::Null;
    assert!(serde_json::from_value::<ChangeDiffResult>(value).is_err());
    let mut binary = text.clone();
    binary["status"] = json!("binary");
    assert!(serde_json::from_value::<ChangeDiffResult>(binary.clone()).is_err());
    binary["patch"] = Value::Null;
    roundtrip::<ChangeDiffResult>(&binary);

    let mut result: ChangeDiffResult = serde_json::from_value(text).unwrap();
    result.status = DiffStatus::Binary;
    assert!(serde_json::to_value(result).is_err());
    let mut result: ChangeDiffResult = serde_json::from_value(binary).unwrap();
    result.status = DiffStatus::Text;
    assert!(serde_json::to_value(result).is_err());
}

#[test]
fn exact_enum_values_sp2() {
    for value in ["date", "authorDate", "topo"] {
        roundtrip::<GraphOrder>(&json!(value));
    }
    for bad in ["Date", "author_date", "authordate", "topological"] {
        assert!(serde_json::from_value::<GraphOrder>(json!(bad)).is_err(), "accepted {bad}");
    }
    for value in ["author", "commit"] {
        roundtrip::<GraphDateType>(&json!(value));
    }
    for bad in ["Author", "Commit", "authordate"] {
        assert!(serde_json::from_value::<GraphDateType>(json!(bad)).is_err(), "accepted {bad}");
    }
    for value in ["A", "M", "D", "R", "T", "U"] {
        roundtrip::<ChangeFileStatus>(&json!(value));
    }
    for bad in ["a", "X", "M ", ""] {
        assert!(serde_json::from_value::<ChangeFileStatus>(json!(bad)).is_err(), "accepted {bad}");
    }
    for value in ["mixed", "hard"] {
        roundtrip::<UncommittedResetMode>(&json!(value));
    }
    for bad in ["soft", "Mixed", "Hard", ""] {
        assert!(serde_json::from_value::<UncommittedResetMode>(json!(bad)).is_err(), "accepted {bad}");
    }
    for value in ["stash", "stashApply", "stashPop", "stashDrop", "stashBranch", "clean", "resetFile"] {
        roundtrip::<StepKind>(&json!(value));
        assert!(serde_json::from_value::<StepKind>(json!(value.to_uppercase())).is_err(), "accepted {}", value.to_uppercase());
    }
    assert!(serde_json::from_value::<StepKind>(json!("stash_push")).is_err());
    assert!(serde_json::from_value::<StepKind>(json!("reset_file")).is_err());
}

#[test]
fn sp2_js_numbers_are_safe() {
    let f = fixtures();
    let unsafe_number = 9_007_199_254_740_992i64;
    let mut graph = f["graphResult"].clone();
    graph["commits"][0]["date"] = json!(unsafe_number);
    assert!(serde_json::from_value::<GraphResult>(graph).is_err());
    let mut graph = f["graphResult"].clone();
    graph["requestedCount"] = json!(unsafe_number);
    assert!(serde_json::from_value::<GraphResult>(graph).is_err());
    let mut graph = f["graphResult"].clone();
    graph["uncommitted"]["changeCount"] = json!(unsafe_number);
    assert!(serde_json::from_value::<GraphResult>(graph).is_err());

    let mut commit = f["changeDetailsResults"]["commit"].clone();
    commit["commit"]["authorDate"] = json!(unsafe_number);
    assert!(serde_json::from_value::<ChangeDetailsResult>(commit).is_err());
    let mut commit = f["changeDetailsResults"]["commit"].clone();
    commit["commit"]["committerDate"] = json!(unsafe_number);
    assert!(serde_json::from_value::<ChangeDetailsResult>(commit).is_err());

    let mut uncommitted = f["changeDetailsResults"]["uncommitted"].clone();
    uncommitted["files"][0]["additions"] = json!(unsafe_number);
    assert!(serde_json::from_value::<ChangeDetailsResult>(uncommitted).is_err());

    let mut graph = f["graphResult"].clone();
    graph["requestedCount"] = json!(9_007_199_254_740_991i64);
    roundtrip::<GraphResult>(&graph);
}

#[test]
fn sp3_samples_roundtrip() {
    let f = fixtures();
    for sample in f["runActionRequestsSp3"].as_array().unwrap() {
        roundtrip::<RunActionRequest>(sample);
    }
    roundtrip::<ActionResult>(&f["actionResultsSp3"]["pushTagCommitNotOnRemote"]);
    roundtrip::<ActionResult>(&f["actionResultsSp3"]["succeeded33"]);
    roundtrip::<GetPromptRequest>(&f["getPromptRequest"]);
    for name in ["pending", "none"] {
        roundtrip::<PromptState>(&f["promptStates"][name]);
    }
    for name in ["answer", "cancel"] {
        roundtrip::<AnswerPromptRequest>(&f["answerPromptRequests"][name]);
    }
    roundtrip::<AnswerPromptResult>(&f["answerPromptResult"]);
    roundtrip::<RepoConfigRequest>(&f["repoConfigRequest"]);
    roundtrip::<RepoConfig>(&f["repoConfig"]);
}

#[test]
fn sp3_limits_rejected() {
    let remotes = |n: usize| (0..n).map(|i| format!("r{i}")).collect::<Vec<_>>();
    let mut push = request_sp3("pushBranch");
    push["action"]["remotes"] = json!(remotes(16));
    roundtrip::<RunActionRequest>(&push);
    for count in [0usize, 17] {
        push["action"]["remotes"] = json!(remotes(count));
        assert!(serde_json::from_value::<RunActionRequest>(push.clone()).is_err(), "accepted {count} push remotes");
    }
    let mut tag = request_sp3("pushTag");
    tag["action"]["remotes"] = json!(remotes(0));
    assert!(serde_json::from_value::<RunActionRequest>(tag.clone()).is_err(), "accepted 0 tag remotes");
    tag["action"]["remotes"] = json!(remotes(17));
    assert!(serde_json::from_value::<RunActionRequest>(tag.clone()).is_err(), "accepted 17 tag remotes");

    let f = fixtures();
    for text in [json!("x".repeat(4096)), json!("x".repeat(4097))] {
        let mut state = f["promptStates"]["pending"].clone();
        state["prompt"]["text"] = text.clone();
        if text.as_str().unwrap().len() == 4096 { roundtrip::<PromptState>(&state); }
        else { assert!(serde_json::from_value::<PromptState>(state).is_err(), "accepted 4097-byte prompt"); }
    }
    let mut state: PromptState = serde_json::from_value(f["promptStates"]["pending"].clone()).unwrap();
    state.prompt.as_mut().unwrap().text = "x".repeat(4097);
    assert!(serde_json::to_value(state).is_err(), "serialized 4097-byte prompt");
    for answer in [json!("x".repeat(4096)), json!("x".repeat(4097))] {
        let mut request = f["answerPromptRequests"]["answer"].clone();
        request["answer"] = answer.clone();
        if answer.as_str().unwrap().len() == 4096 { roundtrip::<AnswerPromptRequest>(&request); }
        else { assert!(serde_json::from_value::<AnswerPromptRequest>(request).is_err(), "accepted 4097-byte answer"); }
    }
    let mut request: AnswerPromptRequest = serde_json::from_value(f["answerPromptRequests"]["answer"].clone()).unwrap();
    request.answer = Some("x".repeat(4097));
    assert!(serde_json::to_value(request).is_err(), "serialized 4097-byte answer");

    let mut config = f["repoConfig"].clone();
    let remote = config["remotes"][0].clone();
    config["remotes"] = json!(vec![remote.clone(); 1000]);
    roundtrip::<RepoConfig>(&config);
    config["remotes"] = json!(vec![remote; 1001]);
    assert!(serde_json::from_value::<RepoConfig>(config).is_err(), "accepted 1001 remotes");
    let mut config: RepoConfig = serde_json::from_value(f["repoConfig"].clone()).unwrap();
    config.remotes = vec![config.remotes[0].clone(); 1001];
    assert!(serde_json::to_value(config).is_err(), "serialized 1001 remotes");
}

#[test]
fn sp3_required_nulls_explicit() {
    let f = fixtures();
    let mut fetch = request_sp3("fetch");
    fetch["action"].as_object_mut().unwrap().remove("remote");
    assert!(serde_json::from_value::<RunActionRequest>(fetch).is_err(), "accepted missing fetch.remote");
    for name in ["pushUrl", "url"] {
        let mut edit = request_sp3("editRemote");
        edit["action"].as_object_mut().unwrap().remove(name);
        assert!(serde_json::from_value::<RunActionRequest>(edit).is_err(), "accepted missing editRemote.{name}");
    }
    let mut add = request_sp3("addRemote");
    add["action"].as_object_mut().unwrap().remove("pushUrl");
    assert!(serde_json::from_value::<RunActionRequest>(add).is_err(), "accepted missing addRemote.pushUrl");
    let mut answer = f["answerPromptRequests"]["cancel"].clone();
    answer.as_object_mut().unwrap().remove("answer");
    assert!(serde_json::from_value::<AnswerPromptRequest>(answer).is_err(), "accepted missing answer");
    let mut state = f["promptStates"]["none"].clone();
    state.as_object_mut().unwrap().remove("prompt");
    assert!(serde_json::from_value::<PromptState>(state).is_err(), "accepted missing prompt");
}

#[test]
fn sp3_url_intents_are_exact() {
    for intent in [
        json!({"op":"unchanged"}),
        json!({"op":"clear"}),
        json!({"op":"replace","value":"https://example.invalid/r.git"}),
    ] {
        roundtrip::<UrlIntent>(&intent);
    }
    for bad in [
        json!({"op":"unchanged","extra":1}),
        json!({"op":"clear","value":"x"}),
        json!({"op":"replace"}),
        json!({"op":"replace","value":""}),
        json!({"op":"replace","value":"-x"}),
        json!({"op":"replace","value":"a\nb"}),
        json!({"op":"sideways"}),
        json!("unchanged"),
        json!(null),
    ] {
        assert!(serde_json::from_value::<UrlIntent>(bad.clone()).is_err(), "accepted {bad}");
    }
}

#[test]
fn sp3_remote_delete_and_prune_require_revision_tokens() {
    for kind in ["deleteRemote", "pruneRemote"] {
        let fixture = request_sp3(kind);
        roundtrip::<RunActionRequest>(&fixture);

        let mut missing = fixture.clone();
        missing["action"].as_object_mut().unwrap().remove("expectedRevision");
        assert!(serde_json::from_value::<RunActionRequest>(missing).is_err(), "accepted missing {kind}.expectedRevision");

        for bad in [
            json!(null), json!(7), json!(""), json!("rev/one"), json!("rev one"),
            json!("rév"), json!("x".repeat(129)),
        ] {
            let mut action = fixture.clone();
            action["action"]["expectedRevision"] = bad.clone();
            assert!(serde_json::from_value::<RunActionRequest>(action).is_err(), "accepted {kind}.expectedRevision {bad}");
        }

        let mut max = fixture.clone();
        max["action"]["expectedRevision"] = json!("A".repeat(128));
        roundtrip::<RunActionRequest>(&max);

        let mut parsed: RunActionRequest = serde_json::from_value(fixture.clone()).unwrap();
        match &mut parsed.action {
            Action::DeleteRemote { expected_revision, .. }
            | Action::PruneRemote { expected_revision, .. } => *expected_revision = "rev/one".into(),
            _ => unreachable!("{kind} must decode to its own action"),
        }
        assert!(serde_json::to_value(parsed).is_err(), "serialized invalid {kind}.expectedRevision");

        let mut extra = fixture.clone();
        extra["action"]["extra"] = json!(true);
        assert!(serde_json::from_value::<RunActionRequest>(extra).is_err(), "accepted {kind} extra field");

        let mut no_name = fixture.clone();
        no_name["action"].as_object_mut().unwrap().remove("name");
        assert!(serde_json::from_value::<RunActionRequest>(no_name).is_err(), "accepted missing {kind}.name");
        let mut wrong_name = fixture.clone();
        wrong_name["action"]["name"] = json!(7);
        assert!(serde_json::from_value::<RunActionRequest>(wrong_name).is_err(), "accepted non-string {kind}.name");
    }

    // The settled addRemote and editRemote wire shapes stay unchanged.
    for kind in ["addRemote", "editRemote"] {
        roundtrip::<RunActionRequest>(&request_sp3(kind));
    }
    let mut add = request_sp3("addRemote");
    add["action"]["expectedRevision"] = json!("rr_0123456789abcdef");
    assert!(serde_json::from_value::<RunActionRequest>(add).is_err(), "accepted addRemote.expectedRevision");
    for bad in [json!(""), json!("rev/one")] {
        let mut edit = request_sp3("editRemote");
        edit["action"]["expectedRevision"] = bad.clone();
        assert!(serde_json::from_value::<RunActionRequest>(edit).is_err(), "accepted editRemote.expectedRevision {bad}");
    }
}

#[test]
fn sp3_remote_revision_is_required_and_bounded() {
    let f = fixtures();
    let mut remote = f["repoConfig"]["remotes"][0].clone();
    remote.as_object_mut().unwrap().remove("revision");
    assert!(serde_json::from_value::<RemoteConfig>(remote).is_err(), "accepted missing revision");
    let mut remote = f["repoConfig"]["remotes"][0].clone();
    remote["revision"] = json!(null);
    roundtrip::<RemoteConfig>(&remote);
    remote["revision"] = json!("rr_0123456789abcdef");
    roundtrip::<RemoteConfig>(&remote);
    remote["revision"] = json!("");
    assert!(serde_json::from_value::<RemoteConfig>(remote.clone()).is_err(), "accepted empty revision");
    remote["revision"] = json!("x".repeat(129));
    assert!(serde_json::from_value::<RemoteConfig>(remote).is_err(), "accepted oversized revision");
}

#[test]
fn sp4_samples_roundtrip() {
    let f = fixtures();
    roundtrip::<GetSettingsRequest>(&f["settingsRequests"]["get"]);
    roundtrip::<UpdateSettingsRequest>(&f["settingsRequests"]["update"]);
    roundtrip::<SettingsResult>(&f["settingsResult"]);
    for name in ["default", "withIssue"] {
        roundtrip::<UiState>(&f["uiStates"][name]);
    }
    assert_eq!(serde_json::to_value(UiState::default()).unwrap(), f["uiStates"]["default"]);
    roundtrip::<AvatarsRequest>(&f["avatarsRequest"]);
    roundtrip::<AvatarsResult>(&f["avatarsResult"]);
    roundtrip::<ClearAvatarCacheRequest>(&f["clearAvatarCache"]["request"]);
    roundtrip::<ClearAvatarCacheResult>(&f["clearAvatarCache"]["result"]);
    roundtrip::<AboutRequest>(&f["about"]["request"]);
    roundtrip::<AboutResult>(&f["about"]["result"]);
}

#[test]
fn sp4_limits_rejected() {
    let f = fixtures();
    let mut request = f["avatarsRequest"].clone();
    for (good, bad) in [(1usize, 0usize), (200, 201)] {
        request["emails"] = json!(vec!["a@example.invalid".to_string(); good]);
        roundtrip::<AvatarsRequest>(&request);
        request["emails"] = json!(vec!["a@example.invalid".to_string(); bad]);
        assert!(serde_json::from_value::<AvatarsRequest>(request.clone()).is_err(), "accepted {bad} emails");
    }
    for (good, bad) in [(320usize, 321usize)] {
        request["emails"] = json!(["x".repeat(good)]);
        roundtrip::<AvatarsRequest>(&request);
        request["emails"] = json!(["x".repeat(bad)]);
        assert!(serde_json::from_value::<AvatarsRequest>(request.clone()).is_err(), "accepted {bad}-byte email");
    }
    request["emails"] = json!(["a\nb"]);
    assert!(serde_json::from_value::<AvatarsRequest>(request.clone()).is_err(), "accepted email with newline");
    request["emails"] = json!([""]);
    assert!(serde_json::from_value::<AvatarsRequest>(request.clone()).is_err(), "accepted empty email");

    let mut update = f["settingsRequests"]["update"].clone();
    update["changes"] = json!((0..77).map(|n| (format!("k{n}"), json!(true))).collect::<serde_json::Map<String, Value>>());
    roundtrip::<UpdateSettingsRequest>(&update);
    update["changes"] = json!((0..78).map(|n| (format!("k{n}"), json!(true))).collect::<serde_json::Map<String, Value>>());
    assert!(serde_json::from_value::<UpdateSettingsRequest>(update).is_err(), "accepted 78 changes");

    for (good, bad) in [(1024usize, 1025usize)] {
        let mut state = f["uiStates"]["withIssue"].clone();
        state["issueLinkingConfig"]["issue"] = json!("x".repeat(good));
        roundtrip::<UiState>(&state);
        state["issueLinkingConfig"]["issue"] = json!("x".repeat(bad));
        assert!(serde_json::from_value::<UiState>(state).is_err(), "accepted {bad}-byte issue");
    }
    for (good, bad) in [(2048usize, 2049usize)] {
        let mut state = f["uiStates"]["withIssue"].clone();
        state["issueLinkingConfig"]["url"] = json!("x".repeat(good));
        roundtrip::<UiState>(&state);
        state["issueLinkingConfig"]["url"] = json!("x".repeat(bad));
        assert!(serde_json::from_value::<UiState>(state).is_err(), "accepted {bad}-byte url");
    }
    let mut state = f["uiStates"]["withIssue"].clone();
    state["issueLinkingConfig"]["url"] = json!("https://example.invalid/\u{7}");
    assert!(serde_json::from_value::<UiState>(state).is_err(), "accepted url with ASCII control");
    for key in ["issue", "url"] {
        let mut state = f["uiStates"]["withIssue"].clone();
        state["issueLinkingConfig"][key] = json!("");
        assert!(serde_json::from_value::<UiState>(state).is_err(), "accepted empty {key}");
        let mut state = f["uiStates"]["withIssue"].clone();
        state["issueLinkingConfig"][key] = json!("a\u{0}b");
        assert!(serde_json::from_value::<UiState>(state).is_err(), "accepted {key} with NUL");
    }

    for (good, bad) in [(1_048_576usize, 1_048_577usize)] {
        let mut result = f["avatarsResult"].clone();
        let data_url = format!("data:image/png;base64,{}", "A".repeat(good - 22));
        assert_eq!(data_url.len(), good);
        result["avatars"][0]["dataUrl"] = json!(data_url);
        roundtrip::<AvatarsResult>(&result);
        let data_url = format!("data:image/png;base64,{}", "A".repeat(bad - 22));
        assert_eq!(data_url.len(), bad);
        result["avatars"][0]["dataUrl"] = json!(data_url);
        assert!(serde_json::from_value::<AvatarsResult>(result).is_err(), "accepted {bad}-byte dataUrl");
    }
    let mut result = f["avatarsResult"].clone();
    result["avatars"][0]["dataUrl"] = json!("https://x");
    assert!(serde_json::from_value::<AvatarsResult>(result).is_err(), "accepted non-data dataUrl");

    let mut result = f["avatarsResult"].clone();
    let avatar = result["avatars"][0].clone();
    result["avatars"] = json!(vec![avatar.clone(); 1000]);
    roundtrip::<AvatarsResult>(&result);
    result["avatars"] = json!(vec![avatar; 1001]);
    assert!(serde_json::from_value::<AvatarsResult>(result).is_err(), "accepted 1001 avatars");
}

#[test]
fn sp4_limits_rejected_on_serialize() {
    let f = fixtures();
    let mut request: AvatarsRequest = serde_json::from_value(f["avatarsRequest"].clone()).unwrap();
    request.emails = vec!["a@example.invalid".into()];
    assert!(serde_json::to_value(&request).is_ok());
    request.emails = vec!["a@example.invalid".into(); 201];
    assert!(serde_json::to_value(&request).is_err(), "serialized 201 emails");
    request.emails = vec!["x".repeat(321)];
    assert!(serde_json::to_value(&request).is_err(), "serialized 321-byte email");

    let mut update: UpdateSettingsRequest = serde_json::from_value(f["settingsRequests"]["update"].clone()).unwrap();
    update.changes = (0..77).map(|n| (format!("k{n}"), json!(true))).collect();
    assert!(serde_json::to_value(&update).is_ok());
    update.changes = (0..78).map(|n| (format!("k{n}"), json!(true))).collect();
    assert!(serde_json::to_value(&update).is_err(), "serialized 78 changes");

    let mut state: UiState = serde_json::from_value(f["uiStates"]["withIssue"].clone()).unwrap();
    state.issue_linking_config.as_mut().unwrap().issue = "x".repeat(1025);
    assert!(serde_json::to_value(&state).is_err(), "serialized 1025-byte issue");
    state.issue_linking_config.as_mut().unwrap().issue = "#123".into();
    state.issue_linking_config.as_mut().unwrap().url = "x".repeat(2049);
    assert!(serde_json::to_value(&state).is_err(), "serialized 2049-byte url");
    state.issue_linking_config.as_mut().unwrap().url = "https://example.invalid/\u{7}".into();
    assert!(serde_json::to_value(&state).is_err(), "serialized url with ASCII control");

    let mut result: AvatarsResult = serde_json::from_value(f["avatarsResult"].clone()).unwrap();
    result.avatars[0].data_url = format!("data:image/png;base64,{}", "A".repeat(1_048_577 - 22));
    assert!(serde_json::to_value(&result).is_err(), "serialized oversized dataUrl");
    result.avatars[0].data_url = "https://x".into();
    assert!(serde_json::to_value(&result).is_err(), "serialized non-data dataUrl");

    let mut result: AvatarsResult = serde_json::from_value(f["avatarsResult"].clone()).unwrap();
    result.avatars = vec![result.avatars[0].clone(); 1000];
    assert!(serde_json::to_value(&result).is_ok());
    result.avatars = vec![result.avatars[0].clone(); 1001];
    assert!(serde_json::to_value(&result).is_err(), "serialized 1001 avatars");

    let mut result: SettingsResult = serde_json::from_value(f["settingsResult"].clone()).unwrap();
    result.values = (0..78).map(|n| (format!("k{n}"), json!(true))).collect();
    assert!(serde_json::to_value(&result).is_err(), "serialized 78 values");
    result.values = (0..77).map(|n| (format!("k{n}"), json!(true))).collect();
    result.explicit = vec!["markdown".into(), "date.format".into()];
    assert!(serde_json::to_value(&result).is_err(), "serialized unsorted explicit");
    result.explicit = (0..78).map(|n| format!("k{n:03}")).collect();
    assert!(serde_json::to_value(&result).is_err(), "serialized 78 explicit");
}

#[test]
fn sp4_required_nulls_explicit() {
    let f = fixtures();
    let mut update = f["settingsRequests"]["update"].clone();
    update.as_object_mut().unwrap().remove("uiState");
    assert!(serde_json::from_value::<UpdateSettingsRequest>(update).is_err(), "accepted missing uiState");
    let mut state = f["uiStates"]["default"].clone();
    state.as_object_mut().unwrap().remove("issueLinkingConfig");
    assert!(serde_json::from_value::<UiState>(state).is_err(), "accepted missing issueLinkingConfig");
    let mut about = f["about"]["result"].clone();
    about.as_object_mut().unwrap().remove("gitVersion");
    assert!(serde_json::from_value::<AboutResult>(about).is_err(), "accepted missing gitVersion");
    let mut about = f["about"]["result"].clone();
    about.as_object_mut().unwrap().remove("displayGitPath");
    assert!(serde_json::from_value::<AboutResult>(about).is_err(), "accepted missing displayGitPath");
    let mut about = f["about"]["result"].clone();
    about["gitVersion"] = Value::Null;
    about["displayGitPath"] = Value::Null;
    roundtrip::<AboutResult>(&about);
}

#[test]
fn sp4_unknown_fields_rejected() {
    let f = fixtures();
    let mut value = f["settingsRequests"]["get"].clone();
    value["extra"] = json!(1);
    assert!(serde_json::from_value::<GetSettingsRequest>(value).is_err());
    let mut value = f["settingsRequests"]["update"].clone();
    value["extra"] = json!(1);
    assert!(serde_json::from_value::<UpdateSettingsRequest>(value).is_err());
    let mut value = f["settingsResult"].clone();
    value["extra"] = json!(1);
    assert!(serde_json::from_value::<SettingsResult>(value).is_err());
    let mut value = f["uiStates"]["withIssue"].clone();
    value["extra"] = json!(1);
    assert!(serde_json::from_value::<UiState>(value).is_err());
    let mut value = f["uiStates"]["withIssue"].clone();
    value["issueLinkingConfig"]["extra"] = json!(1);
    assert!(serde_json::from_value::<UiState>(value).is_err());
    let mut value = f["avatarsRequest"].clone();
    value["extra"] = json!(1);
    assert!(serde_json::from_value::<AvatarsRequest>(value).is_err());
    let mut value = f["avatarsResult"].clone();
    value["avatars"][0]["extra"] = json!(1);
    assert!(serde_json::from_value::<AvatarsResult>(value).is_err());
    let mut value = f["clearAvatarCache"]["request"].clone();
    value["extra"] = json!(1);
    assert!(serde_json::from_value::<ClearAvatarCacheRequest>(value).is_err());
    let mut value = f["clearAvatarCache"]["result"].clone();
    value["extra"] = json!(1);
    assert!(serde_json::from_value::<ClearAvatarCacheResult>(value).is_err());
    let mut value = f["about"]["result"].clone();
    value["extra"] = json!(1);
    assert!(serde_json::from_value::<AboutResult>(value).is_err());

    let duplicate = r#"{"requestId":"settings1","requestId":"settings2"}"#;
    assert!(serde_json::from_str::<GetSettingsRequest>(duplicate).is_err());
    let duplicate = r#"{"alwaysAcceptCheckoutCommit":false,"alwaysAcceptCheckoutCommit":true,"issueLinkingConfig":null,"pushTagSkipRemoteCheck":false,"findCaseSensitive":false,"findRegex":false,"findOpenCommitDetails":false}"#;
    assert!(serde_json::from_str::<UiState>(duplicate).is_err());
}

#[test]
fn sp4_settings_result_limits() {
    let f = fixtures();
    // `values` is validated against the SETTINGS table in both directions by
    // the settings module (spec 3.1); the all-77-accept and unknown/invalid
    // rejection cases live in `settings::tests`. The contract layer still
    // enforces the sorted-unique `explicit` and the 32-warning cap.
    let mut result = f["settingsResult"].clone();
    result["explicit"] = json!(["date.format", "date.format"]);
    assert!(serde_json::from_value::<SettingsResult>(result).is_err(), "accepted duplicate explicit");
    let mut result = f["settingsResult"].clone();
    result["explicit"] = json!(["markdown", "date.format"]);
    assert!(serde_json::from_value::<SettingsResult>(result).is_err(), "accepted unsorted explicit");
    let mut result = f["settingsResult"].clone();
    result["explicit"] = json!((0..77).map(|n| format!("k{n:03}")).collect::<Vec<_>>());
    roundtrip::<SettingsResult>(&result);
    result["explicit"] = json!((0..78).map(|n| format!("k{n:03}")).collect::<Vec<_>>());
    assert!(serde_json::from_value::<SettingsResult>(result).is_err(), "accepted 78 explicit");

    let mut result = f["settingsResult"].clone();
    result["warnings"] = json!(vec![json!({"code":"c","message":"m"}); 32]);
    roundtrip::<SettingsResult>(&result);
    result["warnings"] = json!(vec![json!({"code":"c","message":"m"}); 33]);
    assert!(serde_json::from_value::<SettingsResult>(result).is_err(), "accepted 33 warnings");
}

#[test]
fn sp4_settings_values_rejected_both_directions() {
    let f = fixtures();
    // Unknown key rejected in both directions.
    let mut result = f["settingsResult"].clone();
    result["values"].as_object_mut().unwrap().insert("unknown.setting".into(), json!(true));
    assert!(serde_json::from_value::<SettingsResult>(result).is_err(), "accepted unknown value key");
    let mut parsed: SettingsResult = serde_json::from_value(f["settingsResult"].clone()).unwrap();
    parsed.values.insert("unknown.setting".into(), json!(true));
    assert!(serde_json::to_value(&parsed).is_err(), "serialized unknown value key");
    // Invalid value rejected in both directions.
    let mut result = f["settingsResult"].clone();
    result["values"].as_object_mut().unwrap().insert("markdown".into(), json!("yes"));
    assert!(serde_json::from_value::<SettingsResult>(result).is_err(), "accepted invalid value");
    let mut parsed: SettingsResult = serde_json::from_value(f["settingsResult"].clone()).unwrap();
    parsed.values.insert("markdown".into(), json!("yes"));
    assert!(serde_json::to_value(&parsed).is_err(), "serialized invalid value");
}

#[test]
fn sp4_safe_numbers_both_directions() {
    let f = fixtures();
    let max = 9_007_199_254_740_991u64;
    let unsafe_number = 9_007_199_254_740_992u64;

    let mut result = f["clearAvatarCache"]["result"].clone();
    result["removed"] = json!(max);
    roundtrip::<ClearAvatarCacheResult>(&result);
    result["removed"] = json!(unsafe_number);
    assert!(serde_json::from_value::<ClearAvatarCacheResult>(result).is_err(), "accepted unsafe removed");

    let mut result: ClearAvatarCacheResult = serde_json::from_value(f["clearAvatarCache"]["result"].clone()).unwrap();
    result.removed = unsafe_number;
    assert!(serde_json::to_value(&result).is_err(), "serialized unsafe removed");
    result.removed = max;
    assert_eq!(serde_json::to_value(&result).unwrap(), json!({"removed": max}));

    let mut result = f["avatarsResult"].clone();
    result["pending"] = json!(max);
    roundtrip::<AvatarsResult>(&result);
    result["pending"] = json!(unsafe_number);
    assert!(serde_json::from_value::<AvatarsResult>(result).is_err(), "accepted unsafe pending");
    let mut result: AvatarsResult = serde_json::from_value(f["avatarsResult"].clone()).unwrap();
    result.pending = max as usize;
    assert_eq!(serde_json::to_value(&result).unwrap()["pending"], json!(max));
    result.pending = unsafe_number as usize;
    assert!(serde_json::to_value(&result).is_err(), "serialized unsafe pending");
}

#[test]
fn exact_enum_values_sp3() {
    for mode in ["normal", "force", "forceWithLease"] {
        roundtrip::<PushMode>(&json!(mode));
    }
    for bad in ["Normal", "forcewithlease", "force_with_lease", "ForceWithLease", ""] {
        assert!(serde_json::from_value::<PushMode>(json!(bad)).is_err(), "accepted {bad}");
    }
    let kinds = [
        "fetch", "fetchIntoLocalBranch", "pull", "pushBranch", "pushTag",
        "deleteRemoteBranch", "deleteTrackingBranch", "deleteRemoteTag",
        "addRemote", "setUrl", "setPushUrl", "renameRemote", "deleteRemote", "pruneRemote",
    ];
    assert_eq!(kinds.len(), 14);
    for kind in kinds {
        roundtrip::<StepKind>(&json!(kind));
        assert!(serde_json::from_value::<StepKind>(json!(kind.to_uppercase())).is_err(), "accepted {}", kind.to_uppercase());
    }
    assert!(serde_json::from_value::<StepKind>(json!("deleteRemoteBranches")).is_err());
    roundtrip::<Confirmation>(&json!({"kind":"pushTagCommitNotOnRemote","tag":"v1","remotes":["origin"],"objectOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}));
    assert!(serde_json::from_value::<Confirmation>(json!({"kind":"PushTagCommitNotOnRemote","tag":"v1","remotes":["origin"],"objectOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"})).is_err());
    assert!(serde_json::from_value::<Confirmation>(json!({"kind":"pushTagCommitNotOnRemote","tag":"v1","remotes":["origin"],"extra":1})).is_err());
    assert!(serde_json::from_value::<Confirmation>(json!({"kind":"pushTagCommitNotOnRemote","tag":"v1","remotes":["origin"]})).is_err());
    assert!(serde_json::from_value::<Confirmation>(json!({"kind":"pushTagCommitNotOnRemote","tag":"v1","remotes":(0..17).map(|n|format!("r{n}")).collect::<Vec<_>>()})).is_err());
}

#[test]
fn sp5_samples_roundtrip() {
    let f = fixtures();
    for sample in f["compareTargets"].as_array().unwrap() {
        roundtrip::<ChangeTarget>(sample);
    }
    roundtrip::<ResolvedChangeTarget>(&f["resolvedCompareTarget"]);
    for sample in f["codeReviewOps"].as_array().unwrap() {
        roundtrip::<UpdateCodeReviewRequest>(sample);
    }
    for name in ["record", "none"] {
        roundtrip::<CodeReviewResult>(&f["codeReviewResults"][name]);
    }
    roundtrip::<CodeReviewList>(&f["codeReviewList"]);
    roundtrip::<FileContentRequest>(&f["fileContentRequest"]);
    for name in ["text", "binary"] {
        roundtrip::<FileContentResult>(&f["fileContentResults"][name]);
    }
    for name in ["modified", "renamed", "deleted", "unchanged"] {
        roundtrip::<WorkingFileDiffResult>(&f["workingFileDiffResults"][name]);
    }
    roundtrip::<OpenFileRequest>(&f["openFileRequest"]);
    roundtrip::<OpenedResult>(&f["openedResult"]);
    roundtrip::<FilePathRequest>(&f["filePathRequest"]);
    for name in ["normal", "special", "escaped"] {
        roundtrip::<FilePathResult>(&f["filePathResults"][name]);
    }
    roundtrip::<ChangeDetailsResult>(&f["changeDetailsResults"]["commitWithReview"]);

    let special = f["filePathResults"]["special"]["path"].as_str().unwrap();
    assert_eq!(special.as_bytes(), "dir\\slash\nline\ttab.txt".as_bytes(), "special path must stay literal");
    let decoded: FilePathResult = serde_json::from_value(f["filePathResults"]["special"].clone()).unwrap();
    assert_eq!(decoded.path.as_bytes(), "dir\\slash\nline\ttab.txt".as_bytes());
    let encoded = serde_json::to_string(&decoded).unwrap();
    let reparsed: FilePathResult = serde_json::from_str(&encoded).unwrap();
    assert_eq!(reparsed.path, decoded.path, "JSON roundtrip must not unescape the raw path");
}

#[test]
fn sp5_limits_rejected() {
    let f = fixtures();
    let mut path = f["filePathResults"]["normal"].clone();
    for bad in [json!(""), json!("x".repeat(4097))] {
        path["path"] = bad;
        assert!(serde_json::from_value::<FilePathResult>(path.clone()).is_err(), "accepted path {:?}", path["path"]);
    }
    path["path"] = json!("x".repeat(4096));
    roundtrip::<FilePathResult>(&path);

    let mut mark = f["codeReviewOps"][1].clone();
    for bad in [json!([]), json!((0..10001).map(|n| format!("p{n}")).collect::<Vec<_>>())] {
        mark["op"]["paths"] = bad;
        assert!(serde_json::from_value::<UpdateCodeReviewRequest>(mark.clone()).is_err(), "accepted paths {:?}", mark["op"]["paths"]);
    }
    mark["op"]["paths"] = json!((0..10000).map(|n| format!("p{n}")).collect::<Vec<_>>());
    roundtrip::<UpdateCodeReviewRequest>(&mark);
    mark["op"]["paths"] = json!([]);
    assert!(serde_json::from_value::<UpdateCodeReviewRequest>(mark.clone()).is_err());
    let parsed: UpdateCodeReviewRequest = serde_json::from_value(f["codeReviewOps"][1].clone()).unwrap();
    let mut empty = parsed.clone();
    if let CodeReviewOp::Mark { paths, .. } = &mut empty.op {
        *paths = vec![];
    } else {
        panic!("mark fixture must decode to Mark");
    }
    assert!(serde_json::to_value(&empty).is_err(), "serialized empty paths");
    let mut too_many = parsed;
    if let CodeReviewOp::Mark { paths, .. } = &mut too_many.op {
        *paths = (0..10001).map(|n| format!("p{n}")).collect();
    }
    assert!(serde_json::to_value(&too_many).is_err(), "serialized 10001 paths");

    let mut record = f["codeReviewResults"]["record"].clone();
    record["review"]["remainingFiles"] = json!((0..10001).map(|n| format!("p{n}")).collect::<Vec<_>>());
    assert!(serde_json::from_value::<CodeReviewResult>(record).is_err(), "accepted 10001 remainingFiles");
    let mut record: CodeReviewResult = serde_json::from_value(f["codeReviewResults"]["record"].clone()).unwrap();
    record.review.as_mut().unwrap().remaining_files = (0..10001).map(|n| format!("p{n}")).collect();
    assert!(serde_json::to_value(&record).is_err(), "serialized 10001 remainingFiles");

    let mut list = f["codeReviewList"].clone();
    let summary = list["reviews"][0].clone();
    list["reviews"] = json!(vec![summary.clone(); 1000]);
    roundtrip::<CodeReviewList>(&list);
    list["reviews"] = json!(vec![summary; 1001]);
    assert!(serde_json::from_value::<CodeReviewList>(list).is_err(), "accepted 1001 reviews");
    let mut list: CodeReviewList = serde_json::from_value(f["codeReviewList"].clone()).unwrap();
    list.reviews = vec![list.reviews[0].clone(); 1001];
    assert!(serde_json::to_value(&list).is_err(), "serialized 1001 reviews");

    let mut parsed: FilePathResult = serde_json::from_value(f["filePathResults"]["normal"].clone()).unwrap();
    parsed.path = String::new();
    assert!(serde_json::to_value(&parsed).is_err(), "serialized empty path");
    parsed.path = "x".repeat(4097);
    assert!(serde_json::to_value(&parsed).is_err(), "serialized 4097-byte path");

    let bad_ids = [
        "abc".to_owned(),
        format!("{}-{}", "a".repeat(40), "b".repeat(64)),
        "A".repeat(40),
        "g".repeat(40),
        format!("{}-{}-{}", "a".repeat(40), "b".repeat(40), "c".repeat(40)),
    ];
    for id in &bad_ids {
        let mut record = f["codeReviewResults"]["record"].clone();
        record["review"]["reviewId"] = json!(id);
        assert!(serde_json::from_value::<CodeReviewResult>(record).is_err(), "accepted reviewId {id}");
        let mut list = f["codeReviewList"].clone();
        list["reviews"][0]["reviewId"] = json!(id);
        assert!(serde_json::from_value::<CodeReviewList>(list).is_err(), "accepted summary reviewId {id}");
        let mut mark = f["codeReviewOps"][1].clone();
        mark["op"]["reviewId"] = json!(id);
        assert!(serde_json::from_value::<UpdateCodeReviewRequest>(mark).is_err(), "accepted op reviewId {id}");
    }
    let sha = format!("{}-{}", "a".repeat(64), "b".repeat(64));
    assert_eq!(sha.len(), 129);
    let mut list = f["codeReviewList"].clone();
    list["reviews"][1]["reviewId"] = json!(sha);
    roundtrip::<CodeReviewList>(&list);

    let mut opened = f["openedResult"].clone();
    opened["opened"] = json!(false);
    assert!(serde_json::from_value::<OpenedResult>(opened).is_err(), "accepted opened=false");
    let mut value: OpenedResult = serde_json::from_value(f["openedResult"].clone()).unwrap();
    value.opened = false;
    assert!(serde_json::to_value(&value).is_err(), "serialized opened=false");

    let mut content = f["fileContentResults"]["text"].clone();
    content["content"] = Value::Null;
    assert!(serde_json::from_value::<FileContentResult>(content).is_err(), "accepted text without content");
    let mut content = f["fileContentResults"]["binary"].clone();
    content["content"] = json!("x");
    assert!(serde_json::from_value::<FileContentResult>(content).is_err(), "accepted binary with content");
    let mut value: FileContentResult = serde_json::from_value(f["fileContentResults"]["text"].clone()).unwrap();
    value.content = None;
    assert!(serde_json::to_value(&value).is_err(), "serialized text without content");
    let mut value: FileContentResult = serde_json::from_value(f["fileContentResults"]["binary"].clone()).unwrap();
    value.content = Some("x".into());
    assert!(serde_json::to_value(&value).is_err(), "serialized binary with content");

    let mut deleted = f["workingFileDiffResults"]["deleted"].clone();
    deleted["workingPath"] = json!("a.txt");
    assert!(serde_json::from_value::<WorkingFileDiffResult>(deleted).is_err(), "accepted deleted with path");
    let mut modified = f["workingFileDiffResults"]["modified"].clone();
    modified["workingPath"] = Value::Null;
    assert!(serde_json::from_value::<WorkingFileDiffResult>(modified).is_err(), "accepted modified without path");
    let mut value: WorkingFileDiffResult = serde_json::from_value(f["workingFileDiffResults"]["deleted"].clone()).unwrap();
    value.working_path = Some("a.txt".into());
    assert!(serde_json::to_value(&value).is_err(), "serialized deleted with path");
    let mut value: WorkingFileDiffResult = serde_json::from_value(f["workingFileDiffResults"]["modified"].clone()).unwrap();
    value.working_path = None;
    assert!(serde_json::to_value(&value).is_err(), "serialized modified without path");
    let mut modified = f["workingFileDiffResults"]["modified"].clone();
    modified["patch"] = Value::Null;
    assert!(serde_json::from_value::<WorkingFileDiffResult>(modified).is_err(), "accepted text without patch");
    let mut modified = f["workingFileDiffResults"]["modified"].clone();
    modified["status"] = json!("binary");
    assert!(serde_json::from_value::<WorkingFileDiffResult>(modified).is_err(), "accepted binary with patch");
}

#[test]
fn sp5_required_nulls_explicit() {
    let f = fixtures();
    let mut record = f["codeReviewResults"]["record"].clone();
    record["review"].as_object_mut().unwrap().remove("lastViewedFile");
    assert!(serde_json::from_value::<CodeReviewResult>(record).is_err(), "accepted missing lastViewedFile");
    let mut set = f["codeReviewOps"][2].clone();
    set["op"].as_object_mut().unwrap().remove("path");
    assert!(serde_json::from_value::<UpdateCodeReviewRequest>(set).is_err(), "accepted missing path");
    let mut content = f["fileContentResults"]["text"].clone();
    content.as_object_mut().unwrap().remove("objectOid");
    assert!(serde_json::from_value::<FileContentResult>(content).is_err(), "accepted missing objectOid");
    let mut working = f["workingFileDiffResults"]["modified"].clone();
    working.as_object_mut().unwrap().remove("workingPath");
    assert!(serde_json::from_value::<WorkingFileDiffResult>(working).is_err(), "accepted missing workingPath");
    let mut details = f["changeDetailsResults"]["commitWithReview"].clone();
    details.as_object_mut().unwrap().remove("codeReview");
    assert!(serde_json::from_value::<ChangeDetailsResult>(details).is_err(), "accepted missing codeReview");
    let mut details = f["changeDetailsResults"]["commitWithReview"].clone();
    details["codeReview"].as_object_mut().unwrap().remove("reviewId");
    assert!(serde_json::from_value::<ChangeDetailsResult>(details).is_err(), "accepted missing reviewId");
    let mut details = f["changeDetailsResults"]["commitWithReview"].clone();
    details["codeReview"].as_object_mut().unwrap().remove("remainingFiles");
    assert!(serde_json::from_value::<ChangeDetailsResult>(details).is_err(), "accepted missing remainingFiles");
    let mut none = f["codeReviewResults"]["none"].clone();
    none.as_object_mut().unwrap().remove("review");
    assert!(serde_json::from_value::<CodeReviewResult>(none).is_err(), "accepted missing review");

    let mut set = f["codeReviewOps"][2].clone();
    set["op"]["path"] = Value::Null;
    roundtrip::<UpdateCodeReviewRequest>(&set);
    let mut record = f["codeReviewResults"]["record"].clone();
    record["review"]["lastViewedFile"] = Value::Null;
    roundtrip::<CodeReviewResult>(&record);
}

#[test]
fn sp5_unknown_fields_rejected() {
    let f = fixtures();
    let mut target = f["compareTargets"][0].clone();
    target["extra"] = json!(1);
    assert!(serde_json::from_value::<ChangeTarget>(target).is_err());
    let mut target = f["compareTargets"][0].clone();
    target["from"]["extra"] = json!(1);
    assert!(serde_json::from_value::<ChangeTarget>(target).is_err());
    let mut target = f["compareTargets"][0].clone();
    target["to"]["extra"] = json!(1);
    assert!(serde_json::from_value::<ChangeTarget>(target).is_err());
    let mut target = f["resolvedCompareTarget"].clone();
    target["extra"] = json!(1);
    assert!(serde_json::from_value::<ResolvedChangeTarget>(target).is_err());

    for (kind, path) in [("request", ""), ("op", "op")] {
        let mut request = f["codeReviewOps"][0].clone();
        if path.is_empty() { request["extra"] = json!(1); } else { request["op"]["extra"] = json!(1); }
        assert!(serde_json::from_value::<UpdateCodeReviewRequest>(request).is_err(), "accepted extra in {kind}");
    }
    let mut request = f["codeReviewOps"][1].clone();
    request["op"]["paths"] = json!([{"path":"a.txt"}]);
    assert!(serde_json::from_value::<UpdateCodeReviewRequest>(request).is_err());

    let mut record = f["codeReviewResults"]["record"].clone();
    record["extra"] = json!(1);
    assert!(serde_json::from_value::<CodeReviewResult>(record).is_err());
    let mut record = f["codeReviewResults"]["record"].clone();
    record["review"]["extra"] = json!(1);
    assert!(serde_json::from_value::<CodeReviewResult>(record).is_err());
    let mut list = f["codeReviewList"].clone();
    list["reviews"][0]["extra"] = json!(1);
    assert!(serde_json::from_value::<CodeReviewList>(list).is_err());
    let mut request = f["fileContentRequest"].clone();
    request["extra"] = json!(1);
    assert!(serde_json::from_value::<FileContentRequest>(request).is_err());
    let mut result = f["fileContentResults"]["text"].clone();
    result["extra"] = json!(1);
    assert!(serde_json::from_value::<FileContentResult>(result).is_err());
    let mut result = f["workingFileDiffResults"]["modified"].clone();
    result["extra"] = json!(1);
    assert!(serde_json::from_value::<WorkingFileDiffResult>(result).is_err());
    let mut request = f["openFileRequest"].clone();
    request["extra"] = json!(1);
    assert!(serde_json::from_value::<OpenFileRequest>(request).is_err());
    let mut result = f["openedResult"].clone();
    result["extra"] = json!(1);
    assert!(serde_json::from_value::<OpenedResult>(result).is_err());
    let mut request = f["filePathRequest"].clone();
    request["extra"] = json!(1);
    assert!(serde_json::from_value::<FilePathRequest>(request).is_err());
    let mut result = f["filePathResults"]["normal"].clone();
    result["extra"] = json!(1);
    assert!(serde_json::from_value::<FilePathResult>(result).is_err());
    let mut details = f["changeDetailsResults"]["commitWithReview"].clone();
    details["codeReview"]["extra"] = json!(1);
    assert!(serde_json::from_value::<ChangeDetailsResult>(details).is_err());

    let duplicate = r#"{"kind":"commit","oid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","kind":"uncommitted"}"#;
    assert!(serde_json::from_str::<CompareEnd>(duplicate).is_err());
    let duplicate = r#"{"kind":"endAll","kind":"endAll"}"#;
    assert!(serde_json::from_str::<CodeReviewOp>(duplicate).is_err());
    for bad in [json!({"kind":"endAll","extra":1}), json!({"kind":"endAll","paths":[]})] {
        assert!(serde_json::from_value::<CodeReviewOp>(bad.clone()).is_err(), "accepted {bad}");
    }
    let mut resolved = f["resolvedCompareTarget"].clone();
    resolved["from"]["extra"] = json!(1);
    assert!(serde_json::from_value::<ResolvedChangeTarget>(resolved).is_err());
    let mut details = f["changeDetailsResults"]["commitWithReview"].clone();
    details["codeReview"]["remainingFiles"][0] = json!({"path":"b.txt"});
    assert!(serde_json::from_value::<ChangeDetailsResult>(details).is_err());
}

#[test]
fn sp5_safe_numbers_both_directions() {
    let f = fixtures();
    let max = 9_007_199_254_740_991u64;
    let unsafe_number = max + 1;

    let mut record = f["codeReviewResults"]["record"].clone();
    record["review"]["lastActive"] = json!(max);
    roundtrip::<CodeReviewResult>(&record);
    record["review"]["lastActive"] = json!(unsafe_number);
    assert!(serde_json::from_value::<CodeReviewResult>(record).is_err(), "accepted unsafe lastActive");
    let mut value: CodeReviewResult = serde_json::from_value(f["codeReviewResults"]["record"].clone()).unwrap();
    value.review.as_mut().unwrap().last_active = max;
    assert_eq!(serde_json::to_value(&value).unwrap()["review"]["lastActive"], json!(max));
    value.review.as_mut().unwrap().last_active = unsafe_number;
    assert!(serde_json::to_value(&value).is_err(), "serialized unsafe lastActive");

    let mut list = f["codeReviewList"].clone();
    list["reviews"][0]["lastActive"] = json!(max);
    list["reviews"][0]["remaining"] = json!(max);
    roundtrip::<CodeReviewList>(&list);
    list["reviews"][0]["lastActive"] = json!(unsafe_number);
    assert!(serde_json::from_value::<CodeReviewList>(list.clone()).is_err(), "accepted unsafe summary lastActive");
    list["reviews"][0]["lastActive"] = json!(1700000003);
    list["reviews"][0]["remaining"] = json!(unsafe_number);
    assert!(serde_json::from_value::<CodeReviewList>(list).is_err(), "accepted unsafe remaining");
    let mut value: CodeReviewList = serde_json::from_value(f["codeReviewList"].clone()).unwrap();
    value.reviews[0].last_active = max;
    value.reviews[0].remaining = max;
    assert_eq!(serde_json::to_value(&value).unwrap()["reviews"][0]["lastActive"], json!(max));
    assert_eq!(serde_json::to_value(&value).unwrap()["reviews"][0]["remaining"], json!(max));
    value.reviews[0].last_active = unsafe_number;
    assert!(serde_json::to_value(&value).is_err(), "serialized unsafe summary lastActive");
    value.reviews[0].last_active = 1700000003;
    value.reviews[0].remaining = unsafe_number;
    assert!(serde_json::to_value(&value).is_err(), "serialized unsafe remaining");
}

#[test]
fn exact_enum_values_sp5() {
    for value in ["from", "to"] {
        roundtrip::<FileSideKind>(&json!(value));
    }
    for bad in ["From", "TO", "both", ""] {
        assert!(serde_json::from_value::<FileSideKind>(json!(bad)).is_err(), "accepted {bad}");
    }
    for value in ["modified", "renamed", "deleted", "unchanged"] {
        roundtrip::<WorkingFileState>(&json!(value));
    }
    for bad in ["Modified", "deleted ", "new", ""] {
        assert!(serde_json::from_value::<WorkingFileState>(json!(bad)).is_err(), "accepted {bad}");
    }
    roundtrip::<CompareEnd>(&json!({"kind":"commit","oid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}));
    roundtrip::<CompareEnd>(&json!({"kind":"uncommitted"}));
    for bad in ["Commit", "UNCOMMITTED", "compare", "emptyTree"] {
        assert!(serde_json::from_value::<CompareEnd>(json!({"kind":bad})).is_err(), "accepted {bad}");
    }
    for bad in [json!({"kind":"commit"}), json!({"kind":"uncommitted","oid":"a"}), json!({"kind":"commit","oid":"a","extra":1})] {
        assert!(serde_json::from_value::<CompareEnd>(bad.clone()).is_err(), "accepted {bad}");
    }
}

#[test]
fn sp6_samples_roundtrip() {
    let f = fixtures();
    for name in ["default", "custom"] {
        roundtrip::<RepoState>(&f["repoState"][name]);
    }
    assert_eq!(serde_json::to_value(RepoState::default()).unwrap(), f["repoState"]["default"]);
    roundtrip::<GetRepoStateRequest>(&f["repoStateRequests"]["get"]);
    roundtrip::<UpdateRepoStateRequest>(&f["repoStateRequests"]["update"]);
    roundtrip::<RepoStateResult>(&f["repoStateResult"]);
    roundtrip::<ExportRepoConfigRequest>(&f["exportRepoConfig"]["request"]);
    roundtrip::<ExportRepoConfigResult>(&f["exportRepoConfig"]["result"]);
    roundtrip::<ApplyRepoConfigImportRequest>(&f["applyRepoConfigImport"]);
    roundtrip::<OpenUrlRequest>(&f["openUrlRequest"]);
    for name in ["null", "ref", "commit"] {
        roundtrip::<OpenTerminalRequest>(&f["openTerminalRequests"][name]);
    }
    for name in ["launched", "failed"] {
        roundtrip::<DirDiffResult>(&f["dirDiffResults"][name]);
    }
    roundtrip::<CreateArchiveRequest>(&f["createArchiveRequest"]);
    roundtrip::<OpenDirDiffRequest>(&f["openDirDiffRequest"]);
    for name in ["created", "cancelled", "failed"] {
        roundtrip::<ArchiveResult>(&f["archiveResults"][name]);
    }
    for sample in f["runActionRequestsSp6"].as_array().unwrap() {
        roundtrip::<RunActionRequest>(sample);
    }

    let unknown = |value: &Value, path: &[&str]| {
        let mut bad = value.clone();
        let mut at = &mut bad;
        for key in path { at = &mut at[key]; }
        at["extra"] = json!(1);
        bad
    };
    assert!(serde_json::from_value::<RepoState>(unknown(&f["repoState"]["custom"], &[])).is_err(), "accepted RepoState extra");
    assert!(serde_json::from_value::<RepoState>(unknown(&f["repoState"]["custom"], &["view"])).is_ok(), "view keys are opaque");
    assert!(serde_json::from_value::<PullRequestConfig>(unknown(&f["repoState"]["custom"]["pullRequestConfig"], &[])).is_err());
    assert!(serde_json::from_value::<CustomPullRequestTemplate>(unknown(&f["repoState"]["custom"]["pullRequestConfig"]["custom"], &[])).is_err());
    assert!(serde_json::from_value::<GetRepoStateRequest>(unknown(&f["repoStateRequests"]["get"], &[])).is_err());
    assert!(serde_json::from_value::<UpdateRepoStateRequest>(unknown(&f["repoStateRequests"]["update"], &[])).is_err());
    assert!(serde_json::from_value::<RepoStateResult>(unknown(&f["repoStateResult"], &[])).is_err());
    assert!(serde_json::from_value::<RepoStateResult>(unknown(&f["repoStateResult"], &["state"])).is_err());
    assert!(serde_json::from_value::<PendingImport>(unknown(&f["repoStateResult"]["pendingImport"], &[])).is_err());
    assert!(serde_json::from_value::<ExportRepoConfigRequest>(unknown(&f["exportRepoConfig"]["request"], &[])).is_err());
    assert!(serde_json::from_value::<ExportRepoConfigResult>(unknown(&f["exportRepoConfig"]["result"], &[])).is_err());
    assert!(serde_json::from_value::<ApplyRepoConfigImportRequest>(unknown(&f["applyRepoConfigImport"], &[])).is_err());
    assert!(serde_json::from_value::<OpenUrlRequest>(unknown(&f["openUrlRequest"], &[])).is_err());
    assert!(serde_json::from_value::<OpenTerminalRequest>(unknown(&f["openTerminalRequests"]["ref"], &[])).is_err());
    assert!(serde_json::from_value::<OpenTerminalRequest>(unknown(&f["openTerminalRequests"]["ref"], &["command"])).is_err());
    assert!(serde_json::from_value::<TerminalCommand>(unknown(&f["openTerminalRequests"]["ref"]["command"], &[])).is_err());
    assert!(serde_json::from_value::<DirDiffResult>(unknown(&f["dirDiffResults"]["launched"], &[])).is_err());
    assert!(serde_json::from_value::<CreateArchiveRequest>(unknown(&f["createArchiveRequest"], &[])).is_err());
    assert!(serde_json::from_value::<ArchiveResult>(unknown(&f["archiveResults"]["created"], &[])).is_err());
    for sample in f["runActionRequestsSp6"].as_array().unwrap() {
        assert!(serde_json::from_value::<RunActionRequest>(unknown(sample, &["action"])).is_err(), "accepted action extra");
    }
    let duplicate = r#"{"kind":"rebaseInteractive","queryId":"graph_9","kind":"rebaseInteractive","target":{"kind":"ref","refId":"ref_7"}}"#;
    assert!(serde_json::from_str::<TerminalCommand>(duplicate).is_err(), "accepted duplicate TerminalCommand.kind");



}

#[test]
fn sp6_limits_rejected() {
    let f = fixtures();
    let mut state = f["repoState"]["default"].clone();
    state["hideRemotes"] = json!((0..64).map(|n| format!("r{n}")).collect::<Vec<_>>());
    roundtrip::<RepoState>(&state);
    state["hideRemotes"] = json!((0..65).map(|n| format!("r{n}")).collect::<Vec<_>>());
    assert!(serde_json::from_value::<RepoState>(state.clone()).is_err(), "accepted 65 hideRemotes");
    state["hideRemotes"] = json!([]);
    state["name"] = json!("x".repeat(255));
    roundtrip::<RepoState>(&state);
    state["name"] = json!("x".repeat(256));
    assert!(serde_json::from_value::<RepoState>(state.clone()).is_err(), "accepted 256-byte name");
    state["name"] = json!("a\u{7}b");
    assert!(serde_json::from_value::<RepoState>(state.clone()).is_err(), "accepted control in name");
    state["name"] = json!("");
    assert!(serde_json::from_value::<RepoState>(state.clone()).is_err(), "accepted empty name");
    state["name"] = Value::Null;

    let mut state = f["repoState"]["default"].clone();
    state["onRepoLoadShowSpecificBranches"] = json!((0..65).map(|n| format!("b{n}")).collect::<Vec<_>>());
    assert!(serde_json::from_value::<RepoState>(state).is_err(), "accepted 65 specific branches");

    let mut state = f["repoState"]["default"].clone();
    state["view"] = json!({"nested":{"nested":{"nested":{"nested":{"leaf":1}}}}});
    assert!(serde_json::from_value::<RepoState>(state).is_err(), "accepted 5 view layers");

    let mut state = f["repoState"]["default"].clone();
    state["view"] = json!({"a":{"b":{"c":{"d":1}}}});
    roundtrip::<RepoState>(&state);

    let mut state = f["repoState"]["default"].clone();
    state["view"] = json!({"arr":(0..64).collect::<Vec<_>>()});
    roundtrip::<RepoState>(&state);
    state["view"] = json!({"arr":(0..65).collect::<Vec<_>>()});
    assert!(serde_json::from_value::<RepoState>(state).is_err(), "accepted 65 view items");

    let mut state = f["repoState"]["default"].clone();
    state["view"] = json!({("k".repeat(64)):1});
    roundtrip::<RepoState>(&state);
    state["view"] = json!({("k".repeat(65)):1});
    assert!(serde_json::from_value::<RepoState>(state).is_err(), "accepted 65-byte view key");

    let mut state = f["repoState"]["default"].clone();
    state["view"] = json!({"text":"x".repeat(1024)});
    roundtrip::<RepoState>(&state);
    state["view"] = json!({"text":"x".repeat(1025)});
    assert!(serde_json::from_value::<RepoState>(state).is_err(), "accepted 1025-byte view string");

    let max = 9_007_199_254_740_991i64;
    let mut state = f["repoState"]["default"].clone();
    state["view"] = json!({"n":max, "m":-max, "f":false, "z":Value::Null});
    roundtrip::<RepoState>(&state);

    for bad in [json!(1.5), json!(9_007_199_254_740_992i64), json!(-9_007_199_254_740_992i64)] {
        let mut state = f["repoState"]["default"].clone();
        state["view"] = json!({"columns": bad});
        assert!(serde_json::from_value::<RepoState>(state).is_err(), "accepted unsafe view number {}", bad);
    }
    let mut state = f["repoState"]["default"].clone();
    state["view"] = json!({"a b":1});
    assert!(serde_json::from_value::<RepoState>(state).is_err(), "accepted view key with space");

    let mut state = f["repoState"]["default"].clone();
    let mut view: serde_json::Map<String, Value> = (0..15)
        .map(|n| (format!("k{n:02}"), json!("x".repeat(1000))))
        .collect();
    view.insert("pad".into(), json!("x".repeat(1024)));
    view.insert("x".into(), json!("x".repeat(208)));
    let mut at_limit = view.clone();
    at_limit.insert("x".into(), json!("x".repeat(209)));
    state["view"] = Value::Object(view);
    assert_eq!(serde_json::to_vec(&state["view"]).unwrap().len(), 16 * 1024, "fixture must sit exactly at the 16 KiB limit");
    roundtrip::<RepoState>(&state);
    state["view"] = Value::Object(at_limit.clone());
    assert_eq!(serde_json::to_vec(&state["view"]).unwrap().len(), 16 * 1024 + 1);
    assert!(serde_json::from_value::<RepoState>(state.clone()).is_err(), "accepted view over 16 KiB");
    let mut parsed: RepoState = serde_json::from_value(f["repoState"]["default"].clone()).unwrap();
    parsed.view = ViewState(at_limit);
    assert!(serde_json::to_value(&parsed).is_err(), "serialized view over 16 KiB");
    let mut view: serde_json::Map<String, Value> = (0..15)
        .map(|n| (format!("k{n:02}"), json!("x".repeat(1000))))
        .collect();
    view.insert("pad".into(), json!("x".repeat(1024)));
    view.insert("x".into(), json!("x".repeat(208)));
    parsed.view = ViewState(view);
    assert!(serde_json::to_value(&parsed).is_ok(), "16 KiB view must serialize");

    for url in ["ftp://h", "https://h/a b", "https://h/\u{7}", ""] {
        let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
        config["hostRootUrl"] = json!(url);
        assert!(serde_json::from_value::<PullRequestConfig>(config).is_err(), "accepted hostRootUrl {url:?}");
    }
    let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
    config["hostRootUrl"] = json!("x".repeat(1025));
    assert!(serde_json::from_value::<PullRequestConfig>(config).is_err(), "accepted 1025-byte hostRootUrl");

    let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
    config["provider"] = json!("github");
    assert!(serde_json::from_value::<PullRequestConfig>(config).is_err(), "accepted github with custom");
    let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
    config["custom"] = Value::Null;
    assert!(serde_json::from_value::<PullRequestConfig>(config).is_err(), "accepted custom provider without template");

    let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
    config["provider"] = json!("github");
    config["custom"] = Value::Null;
    roundtrip::<PullRequestConfig>(&config);
    let mut custom = f["repoState"]["custom"]["pullRequestConfig"].clone();
    custom["custom"]["templateUrl"] = json!(format!("https://t.example.invalid/{}", "x".repeat(2048 - 26)));
    roundtrip::<PullRequestConfig>(&custom);
    custom["custom"]["templateUrl"] = json!(format!("https://t.example.invalid/{}", "x".repeat(2049 - 26)));
    assert!(serde_json::from_value::<PullRequestConfig>(custom.clone()).is_err(), "accepted 2049-byte templateUrl");
    custom["custom"] = json!({"name":"x".repeat(65),"templateUrl":"https://t.example.invalid/"});
    assert!(serde_json::from_value::<PullRequestConfig>(custom.clone()).is_err(), "accepted 65-byte custom name");
    custom["custom"] = json!({"name":"n","templateUrl":"https://t.example.invalid/","extra":1});
    assert!(serde_json::from_value::<PullRequestConfig>(custom).is_err(), "accepted custom extra");
    let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
    config["destRemote"] = json!("");
    assert!(serde_json::from_value::<PullRequestConfig>(config).is_err(), "accepted empty destRemote");
    let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
    config["sourceOwner"] = json!("a\nb");
    assert!(serde_json::from_value::<PullRequestConfig>(config).is_err(), "accepted control in sourceOwner");
    let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
    config["sourceOwner"] = json!("x".repeat(256));
    assert!(serde_json::from_value::<PullRequestConfig>(config).is_err(), "accepted 256-byte sourceOwner");
    let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
    config["sourceOwner"] = json!("");
    roundtrip::<PullRequestConfig>(&config);

    let mut failed = f["dirDiffResults"]["failed"].clone();
    failed["message"] = Value::Null;
    assert!(serde_json::from_value::<DirDiffResult>(failed).is_err(), "accepted failed dirDiff without message");
    let mut launched = f["dirDiffResults"]["launched"].clone();
    launched["message"] = json!("x");
    assert!(serde_json::from_value::<DirDiffResult>(launched).is_err(), "accepted launched dirDiff with message");
    let mut failed = f["dirDiffResults"]["failed"].clone();
    failed["message"] = json!("x".repeat(4097));
    assert!(serde_json::from_value::<DirDiffResult>(failed).is_err(), "accepted 4097-byte dirDiff message");

    let mut cancelled = f["archiveResults"]["cancelled"].clone();
    cancelled["path"] = json!("/tmp/a.tar");
    assert!(serde_json::from_value::<ArchiveResult>(cancelled).is_err(), "accepted cancelled archive with path");
    let mut created = f["archiveResults"]["created"].clone();
    created["path"] = Value::Null;
    assert!(serde_json::from_value::<ArchiveResult>(created).is_err(), "accepted created archive without path");
    let mut created = f["archiveResults"]["created"].clone();
    created["message"] = json!("x");
    assert!(serde_json::from_value::<ArchiveResult>(created).is_err(), "accepted created archive with message");
    let mut failed = f["archiveResults"]["failed"].clone();
    failed["message"] = Value::Null;
    assert!(serde_json::from_value::<ArchiveResult>(failed).is_err(), "accepted failed archive without message");

    let mut request = f["openUrlRequest"].clone();
    request["url"] = json!("x".repeat(2049));
    assert!(serde_json::from_value::<OpenUrlRequest>(request).is_err(), "accepted 2049-byte url");
    let mut request = f["openUrlRequest"].clone();
    request["url"] = json!("");
    assert!(serde_json::from_value::<OpenUrlRequest>(request).is_err(), "accepted empty url");

    let mut state: RepoState = serde_json::from_value(f["repoState"]["default"].clone()).unwrap();
    state.hide_remotes = (0..65).map(|n| format!("r{n}")).collect();
    assert!(serde_json::to_value(&state).is_err(), "serialized 65 hideRemotes");
    state.hide_remotes = vec![];
    state.name = Some("x".repeat(256));
    assert!(serde_json::to_value(&state).is_err(), "serialized 256-byte name");
    let mut created: ArchiveResult = serde_json::from_value(f["archiveResults"]["created"].clone()).unwrap();
    created.path = None;
    assert!(serde_json::to_value(&created).is_err(), "serialized created archive without path");
    let mut failed: DirDiffResult = serde_json::from_value(f["dirDiffResults"]["failed"].clone()).unwrap();
    failed.message = None;
    assert!(serde_json::to_value(&failed).is_err(), "serialized failed dirDiff without message");
}

#[test]
fn sp6_view_depth_counts_empty_containers() {
    let f = fixtures();
    for bad in [
        json!({"a":[[[[]]]]}),
        json!({"a":{"b":{"c":{"d":[]}}}}),
        json!({"a":{"b":{"c":{"d":{}}}}}),
    ] {
        let mut state = f["repoState"]["default"].clone();
        state["view"] = bad.clone();
        assert!(serde_json::from_value::<RepoState>(state.clone()).is_err(), "accepted 5-container view {bad}");
        let mut parsed: RepoState = serde_json::from_value(f["repoState"]["default"].clone()).unwrap();
        parsed.view = ViewState(bad.as_object().unwrap().clone());
        assert!(serde_json::to_value(&parsed).is_err(), "serialized 5-container view {bad}");
    }
    for good in [
        json!({"a":{"b":{"c":1}}}),
        json!({"a":{"b":{"c":{"d":1}}}}),
        json!({"a":{"b":{"c":{}}}}),
        json!({"a":{"b":{"c":[]}}}),
        json!({"a":{"b":{"c":[1]}}}),
        json!({"a":[[[]]]}),
        json!({"a":[[[1]]]}),
        json!({"leaf":1}),
    ] {
        let mut state = f["repoState"]["default"].clone();
        state["view"] = good.clone();
        roundtrip::<RepoState>(&state);
    }
}

#[test]
fn sp6_required_nulls_explicit() {
    let f = fixtures();
    for key in ["name", "onRepoLoadShowSpecificBranches", "issueLinkingConfig", "pullRequestConfig"] {
        let mut state = f["repoState"]["custom"].clone();
        state.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<RepoState>(state).is_err(), "accepted missing RepoState.{key}");
    }
    let mut config = f["repoState"]["custom"]["pullRequestConfig"].clone();
    config.as_object_mut().unwrap().remove("destRemote");
    assert!(serde_json::from_value::<PullRequestConfig>(config).is_err(), "accepted missing destRemote");
    let mut result = f["repoStateResult"].clone();
    result.as_object_mut().unwrap().remove("pendingImport");
    assert!(serde_json::from_value::<RepoStateResult>(result).is_err(), "accepted missing pendingImport");
    let mut import = f["repoStateResult"]["pendingImport"].clone();
    import.as_object_mut().unwrap().remove("invalidField");
    assert!(serde_json::from_value::<PendingImport>(import).is_err(), "accepted missing invalidField");
    let mut terminal = f["openTerminalRequests"]["null"].clone();
    terminal.as_object_mut().unwrap().remove("command");
    assert!(serde_json::from_value::<OpenTerminalRequest>(terminal).is_err(), "accepted missing command");
    let mut launched = f["dirDiffResults"]["launched"].clone();
    launched.as_object_mut().unwrap().remove("message");
    assert!(serde_json::from_value::<DirDiffResult>(launched).is_err(), "accepted missing message");
    let mut cancelled = f["archiveResults"]["cancelled"].clone();
    cancelled.as_object_mut().unwrap().remove("pathEncoding");
    assert!(serde_json::from_value::<ArchiveResult>(cancelled).is_err(), "accepted missing pathEncoding");
    let mut actions = f["runActionRequestsSp6"][2].clone();
    actions["action"].as_object_mut().unwrap().remove("refId");
    assert!(serde_json::from_value::<RunActionRequest>(actions).is_err(), "accepted missing createPullRequest.refId");
    let mut actions = f["runActionRequestsSp6"][0].clone();
    actions["action"].as_object_mut().unwrap().remove("deleteLocalOverride");
    assert!(serde_json::from_value::<RunActionRequest>(actions).is_err(), "accepted missing deleteLocalOverride");

    let mut state = f["repoState"]["default"].clone();
    state["name"] = Value::Null;
    roundtrip::<RepoState>(&state);
    let mut result = f["repoStateResult"].clone();
    result["pendingImport"] = Value::Null;
    roundtrip::<RepoStateResult>(&result);
    let mut terminal = f["openTerminalRequests"]["null"].clone();
    terminal["command"] = Value::Null;
    roundtrip::<OpenTerminalRequest>(&terminal);
}

#[test]
fn exact_enum_values_sp6() {
    for value in ["default", "enabled", "disabled"] { roundtrip::<Override>(&json!(value)); }
    for bad in ["Default", "ENABLED", ""] { assert!(serde_json::from_value::<Override>(json!(bad)).is_err(), "Override accepted {bad}"); }
    for value in ["default", "date", "authorDate", "topo"] { roundtrip::<RepoCommitOrdering>(&json!(value)); }
    for bad in ["author-date", "AuthorDate", "topological"] {
        assert!(serde_json::from_value::<RepoCommitOrdering>(json!(bad)).is_err(), "RepoCommitOrdering accepted {bad}");
    }
    for value in ["default", "tree", "list"] { roundtrip::<FileViewType>(&json!(value)); }
    for bad in ["Tree", "LIST", ""] { assert!(serde_json::from_value::<FileViewType>(json!(bad)).is_err(), "FileViewType accepted {bad}"); }
    for value in ["bitbucket", "custom", "github", "gitlab"] { roundtrip::<PullRequestProvider>(&json!(value)); }
    for bad in ["GitHub", "gitLab", "bitBucket"] {
        assert!(serde_json::from_value::<PullRequestProvider>(json!(bad)).is_err(), "PullRequestProvider accepted {bad}");
    }
    for value in ["global", "local"] { roundtrip::<ConfigLocation>(&json!(value)); }
    for bad in ["Global", "LOCAL", ""] { assert!(serde_json::from_value::<ConfigLocation>(json!(bad)).is_err(), "ConfigLocation accepted {bad}"); }
    for value in ["gui", "terminal"] { roundtrip::<DirDiffMode>(&json!(value)); }
    for bad in ["GUI", "Terminal", ""] { assert!(serde_json::from_value::<DirDiffMode>(json!(bad)).is_err(), "DirDiffMode accepted {bad}"); }
    for value in ["launched", "failed"] { roundtrip::<LaunchStatus>(&json!(value)); }
    for bad in ["Launched", "launch", ""] { assert!(serde_json::from_value::<LaunchStatus>(json!(bad)).is_err(), "LaunchStatus accepted {bad}"); }
    for value in ["created", "cancelled", "failed"] { roundtrip::<ArchiveStatus>(&json!(value)); }
    for bad in ["Created", "Canceled", ""] { assert!(serde_json::from_value::<ArchiveStatus>(json!(bad)).is_err(), "ArchiveStatus accepted {bad}"); }
    for value in ["setConfig", "unsetConfig", "openUrl"] {
        roundtrip::<StepKind>(&json!(value));
        assert!(serde_json::from_value::<StepKind>(json!(value.to_uppercase())).is_err(), "StepKind accepted {}", value.to_uppercase());
    }
    assert!(serde_json::from_value::<StepKind>(json!("set_config")).is_err());
    assert!(serde_json::from_value::<StepKind>(json!("open-uri")).is_err());
}

#[test]
fn native_menu_contract_is_closed() {
    let f = fixtures();
    for request in f["nativeMenuRequests"].as_object().unwrap().values() {
        roundtrip::<SyncNativeMenuRequest>(request);
    }
    for result in f["nativeMenuResults"].as_object().unwrap().values() {
        roundtrip::<NativeMenuSyncResult>(result);
    }

    let expected = [
        ("about", 1u8), ("settings", 2), ("addProject", 3), ("refresh", 4),
        ("find", 5), ("head", 6), ("stashNext", 7), ("stashPrevious", 8),
        ("repoSettings", 9), ("remotes", 10), ("fetch", 11), ("openTerminal", 12),
    ];
    for (name, code) in expected {
        let action: NativeMenuAction = serde_json::from_value(json!(name)).unwrap();
        assert_eq!(action.code(), code, "wrong code for {name}");
        assert_eq!(serde_json::to_value(action).unwrap(), json!(name));
    }
    for bad in [json!("unknown"), json!("About"), json!("OPEN_TERMINAL"), json!(13), json!(null)] {
        assert!(serde_json::from_value::<NativeMenuAction>(bad.clone()).is_err(), "NativeMenuAction accepted {bad}");
    }

    let attach = f["nativeMenuRequests"]["attach"].clone();
    let mut bad = attach.clone();
    bad["extra"] = json!(1);
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err());
    let mut bad = attach.clone();
    bad["operation"]["pageId"] = json!(1);
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err());
    let mut bad = attach.clone();
    bad["operation"]["extra"] = json!(1);
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err());
    let mut bad = attach.clone();
    bad.as_object_mut().unwrap().remove("operation");
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err());
    for operation in [json!({}), json!(null), json!([]), json!("attach")] {
        let mut bad = attach.clone();
        bad["operation"] = operation.clone();
        assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted operation {operation}");
    }
    let mut bad = attach.clone();
    bad.as_object_mut().unwrap().remove("requestId");
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err());
    for request_id in [json!(""), json!("x".repeat(65)), json!("id with space")] {
        let mut bad = attach.clone();
        bad["requestId"] = request_id.clone();
        assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted requestId {request_id}");
    }

    let duplicated = r#"{"requestId":"menu1","operation":{"kind":"attach","kind":"replace","pageId":1,"revision":1,"enabled":[]}}"#;
    assert!(serde_json::from_str::<SyncNativeMenuRequest>(duplicated).is_err(), "accepted duplicate kind");
    let duplicated = r#"{"requestId":"menu1","operation":{"kind":"replace","pageId":1,"pageId":2,"revision":1,"enabled":[]}}"#;
    assert!(serde_json::from_str::<SyncNativeMenuRequest>(duplicated).is_err(), "accepted duplicate pageId");

    let replace = f["nativeMenuRequests"]["replaceEmpty"].clone();
    for key in ["pageId", "revision", "enabled", "kind"] {
        let mut bad = replace.clone();
        bad["operation"].as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted missing operation.{key}");
    }
    let mut bad = replace.clone();
    bad["operation"]["kind"] = json!("unknown");
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err());
    let mut bad = replace.clone();
    bad["operation"]["extra"] = json!(1);
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err());
    let mut bad = replace.clone();
    bad["extra"] = json!(1);
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err());
    for page in [json!(0), json!(9_007_199_254_740_992u64), json!(-1), json!(1.5), json!("1"), json!(null)] {
        let mut bad = replace.clone();
        bad["operation"]["pageId"] = page.clone();
        assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted pageId {page}");
    }
    for revision in [json!(0), json!(9_007_199_254_740_992u64), json!(-1), json!(1.5), json!("1"), json!(null)] {
        let mut bad = replace.clone();
        bad["operation"]["revision"] = revision.clone();
        assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted revision {revision}");
    }
    let mut bad = replace.clone();
    bad["operation"]["enabled"] = json!(["about", "about"]);
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted duplicate actions");
    let mut bad = replace.clone();
    bad["operation"]["enabled"] = json!(vec!["about"; 13]);
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted 13 actions");
    let mut bad = replace.clone();
    bad["operation"]["enabled"] = json!(["about", 13]);
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted unknown action");
    let mut bad = replace.clone();
    bad["operation"]["enabled"] = json!(null);
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted null enabled");
    let mut bad = replace.clone();
    bad["operation"]["enabled"] = json!("about");
    assert!(serde_json::from_value::<SyncNativeMenuRequest>(bad).is_err(), "accepted string enabled");

    let result = f["nativeMenuResults"]["initial"].clone();
    for key in ["pageId", "revision"] {
        let mut bad = result.clone();
        bad.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<NativeMenuSyncResult>(bad).is_err(), "accepted missing result.{key}");
    }
    let mut bad = result.clone();
    bad["extra"] = json!(1);
    assert!(serde_json::from_value::<NativeMenuSyncResult>(bad).is_err());
    for page in [json!(0), json!(9_007_199_254_740_992u64), json!(-1), json!(1.5)] {
        let mut bad = result.clone();
        bad["pageId"] = page.clone();
        assert!(serde_json::from_value::<NativeMenuSyncResult>(bad).is_err(), "accepted result pageId {page}");
    }
    for revision in [json!(9_007_199_254_740_992u64), json!(-1), json!(1.5), json!(null)] {
        let mut bad = result.clone();
        bad["revision"] = revision.clone();
        assert!(serde_json::from_value::<NativeMenuSyncResult>(bad).is_err(), "accepted result revision {revision}");
    }

    assert!(serde_json::to_value(NativeMenuOperation::Replace {
        page_id: 0, revision: 1, enabled: vec![NativeMenuAction::About]
    }).is_err());
    assert!(serde_json::to_value(NativeMenuOperation::Replace {
        page_id: 9_007_199_254_740_992u64, revision: 1, enabled: vec![NativeMenuAction::About]
    }).is_err());
    assert!(serde_json::to_value(NativeMenuOperation::Replace {
        page_id: 1, revision: 0, enabled: vec![NativeMenuAction::About]
    }).is_err());
    assert!(serde_json::to_value(NativeMenuOperation::Replace {
        page_id: 1, revision: 1, enabled: vec![NativeMenuAction::About, NativeMenuAction::About]
    }).is_err());
    assert!(serde_json::to_value(NativeMenuOperation::Replace {
        page_id: 1, revision: 1, enabled: vec![NativeMenuAction::About; 13]
    }).is_err());
    assert!(serde_json::to_value(NativeMenuSyncResult { page_id: 0, revision: 0 }).is_err());
    assert!(serde_json::to_value(NativeMenuSyncResult { page_id: 1, revision: 9_007_199_254_740_992u64 }).is_err());
    assert!(serde_json::to_value(NativeMenuSyncResult { page_id: 9_007_199_254_740_992u64, revision: 0 }).is_err());
}

#[test]
fn repo_names_contract_bounds() {
    let f = fixtures();
    for request in f["repoNamesRequests"].as_object().unwrap().values() {
        roundtrip::<GetRepoNamesRequest>(request);
    }
    for result in f["repoNamesResults"].as_object().unwrap().values() {
        roundtrip::<RepoNamesResult>(result);
    }

    let keys = |count: usize| (0..count).map(|n| format!("{n:04x}")).collect::<Vec<_>>();
    let valid_key = |text: &str| RepoKey::new(text).unwrap();
    for good in ["00".to_owned(), "2f61".to_owned(), "a".repeat(130), "b".repeat(8192)] {
        let key = valid_key(&good);
        assert_eq!(serde_json::to_value(&key).unwrap(), json!(good));
        roundtrip::<RepoKey>(&json!(good));
    }
    for bad in [
        String::new(), "a".to_owned(), "abc".to_owned(), "AA".to_owned(),
        "0g".to_owned(), "a".repeat(8194), "A".repeat(2), format!("{}a", "b".repeat(8192)), "c".repeat(8191),
    ] {
        assert!(RepoKey::new(&bad).is_err(), "RepoKey::new accepted {bad:?}");
        assert!(serde_json::from_value::<RepoKey>(json!(bad)).is_err(), "RepoKey accepted {bad:?}");
    }
    assert_eq!(RepoKey::new("2f61").unwrap().as_str(), "2f61");

    let request = f["repoNamesRequests"]["empty"].clone();
    for key in ["repoKeys", "requestId"] {
        let mut bad = request.clone();
        bad.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<GetRepoNamesRequest>(bad).is_err(), "accepted missing request.{key}");
    }
    let mut bad = request.clone();
    bad["extra"] = json!(1);
    assert!(serde_json::from_value::<GetRepoNamesRequest>(bad).is_err());
    for request_id in [json!(""), json!("x".repeat(65)), json!("id with space"), json!(7), json!(null)] {
        let mut bad = request.clone();
        bad["requestId"] = request_id.clone();
        assert!(serde_json::from_value::<GetRepoNamesRequest>(bad).is_err(), "accepted requestId {request_id}");
    }
    for repo_keys in [json!({"0":1}), json!("00ff"), json!(1), json!(true)] {
        let mut bad = request.clone();
        bad["repoKeys"] = repo_keys.clone();
        assert!(serde_json::from_value::<GetRepoNamesRequest>(bad).is_err(), "accepted repoKeys {repo_keys}");
    }
    let mut bad = request.clone();
    bad["repoKeys"] = json!(keys(201));
    assert!(serde_json::from_value::<GetRepoNamesRequest>(bad).is_err(), "accepted 201 requested keys");
    let mut bad = request.clone();
    bad["repoKeys"] = json!(["00ff", "00ff"]);
    assert!(serde_json::from_value::<GetRepoNamesRequest>(bad).is_err(), "accepted duplicate requested keys");
    let mut bad = request.clone();
    bad["repoKeys"] = json!(["00ff", "AA"]);
    assert!(serde_json::from_value::<GetRepoNamesRequest>(bad).is_err(), "accepted invalid requested key");

    let mut full = request.clone();
    full["repoKeys"] = json!(keys(200));
    roundtrip::<GetRepoNamesRequest>(&full);
    let parsed: GetRepoNamesRequest = serde_json::from_value(full).unwrap();
    assert!(serde_json::to_value(GetRepoNamesRequest {
        request_id: "r".into(), repo_keys: Some(keys(201).into_iter().map(|k| valid_key(&k)).collect()),
    }).is_err(), "serialized 201 requested keys");
    assert!(serde_json::to_value(GetRepoNamesRequest {
        request_id: "r".into(), repo_keys: Some(vec![valid_key("00ff"), valid_key("00ff")]),
    }).is_err(), "serialized duplicate requested keys");
    let mut invalid_request = parsed.clone();
    invalid_request.request_id = String::new();
    assert!(serde_json::to_value(invalid_request).is_err(), "serialized empty requestId");

    let name_null = f["repoNamesResults"]["nullName"]["names"][0].clone();
    assert_eq!(serde_json::from_value::<RepoName>(name_null.clone()).unwrap().name, None);
    for key in ["repoKey", "name"] {
        let mut bad = name_null.clone();
        bad.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<RepoName>(bad).is_err(), "accepted missing RepoName.{key}");
    }
    let mut bad = name_null.clone();
    bad["extra"] = json!(1);
    assert!(serde_json::from_value::<RepoName>(bad).is_err());
    let mut bad = name_null.clone();
    bad["repoKey"] = json!("AA");
    assert!(serde_json::from_value::<RepoName>(bad).is_err(), "accepted invalid RepoName.repoKey");
    for name in [json!(""), json!("x".repeat(256)), json!("a\u{7}b"), json!(7), json!(true)] {
        let mut bad = name_null.clone();
        bad["name"] = name.clone();
        assert!(serde_json::from_value::<RepoName>(bad).is_err(), "accepted RepoName.name {name}");
    }
    for (name, accepted) in [
        ("x".repeat(255), true), ("é".repeat(127).to_string(), true),
        ("é".repeat(128).to_string(), false), ("x".repeat(256), false),
    ] {
        let mut value = name_null.clone();
        value["name"] = json!(name);
        assert_eq!(serde_json::from_value::<RepoName>(value.clone()).is_ok(), accepted, "RepoName.name {} bytes", name.len());
        if accepted { roundtrip::<RepoName>(&value); }
    }
    let key = valid_key("2f61");
    assert!(serde_json::to_value(RepoName { repo_key: key.clone(), name: Some("x".repeat(256)) }).is_err(), "serialized 256-byte RepoName.name");
    assert!(serde_json::to_value(RepoName { repo_key: key.clone(), name: Some(String::new()) }).is_err(), "serialized empty RepoName.name");
    assert!(serde_json::to_value(RepoName { repo_key: key.clone(), name: Some("a\u{7}b".into()) }).is_err(), "serialized control RepoName.name");

    let binding = json!({"projectId":"p1","repoKey":"00ff"});
    for key in ["projectId", "repoKey"] {
        let mut bad = binding.clone();
        bad.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<RepoNameBinding>(bad).is_err(), "accepted missing RepoNameBinding.{key}");
    }
    let mut bad = binding.clone();
    bad["extra"] = json!(1);
    assert!(serde_json::from_value::<RepoNameBinding>(bad).is_err());
    for project_id in [json!(""), json!(129), json!("x".repeat(129)), json!("id with space"), json!(null)] {
        let mut bad = binding.clone();
        bad["projectId"] = project_id.clone();
        assert!(serde_json::from_value::<RepoNameBinding>(bad).is_err(), "accepted binding projectId {project_id}");
    }
    let mut bad = binding.clone();
    bad["repoKey"] = json!("AA");
    assert!(serde_json::from_value::<RepoNameBinding>(bad).is_err());
    let mut long_binding = binding.clone();
    long_binding["projectId"] = json!("p".repeat(128));
    roundtrip::<RepoNameBinding>(&long_binding);
    assert!(serde_json::to_value(RepoNameBinding { project_id: "p".repeat(129), repo_key: key.clone() }).is_err());
    assert!(serde_json::to_value(RepoNameBinding { project_id: String::new(), repo_key: key.clone() }).is_err());

    let result = f["repoNamesResults"]["named"].clone();
    for key in ["projectRevision", "bindings", "names", "warnings"] {
        let mut bad = result.clone();
        bad.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted missing result.{key}");
    }
    let mut bad = result.clone();
    bad["extra"] = json!(1);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err());
    for revision in [json!(-1), json!(9_007_199_254_740_992u64), json!(1.5), json!("1"), json!(null)] {
        let mut bad = result.clone();
        bad["projectRevision"] = revision.clone();
        assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted projectRevision {revision}");
    }
    let mut bad = result.clone();
    bad["projectRevision"] = json!(0);
    roundtrip::<RepoNamesResult>(&bad);
    bad["projectRevision"] = json!(9_007_199_254_740_991u64);
    roundtrip::<RepoNamesResult>(&bad);
    for field in ["bindings", "names", "warnings"] {
        for value in [json!(null), json!({}), json!("x")] {
            let mut bad = result.clone();
            bad[field] = value.clone();
            assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted {field} {value}");
        }
    }

    let sorted_names = (0..200).map(|n| json!({"repoKey":format!("{n:04x}"),"name":null})).collect::<Vec<_>>();
    let mut accepted = result.clone();
    accepted["names"] = json!(sorted_names);
    accepted["bindings"] = json!([]);
    accepted["warnings"] = json!([]);
    roundtrip::<RepoNamesResult>(&accepted);
    let mut bad = accepted.clone();
    bad["names"] = json!(keys(201).iter().map(|k| json!({"repoKey":k,"name":null})).collect::<Vec<_>>());
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted 201 names");

    let mut bad = accepted.clone();
    bad["names"] = json!([{"repoKey":"2f61","name":null},{"repoKey":"00ff","name":null}]);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted unsorted names");
    let mut bad = accepted.clone();
    bad["names"] = json!([{"repoKey":"2f61","name":null},{"repoKey":"2f61","name":"a"}]);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted duplicate names key");
    let mut bad = accepted.clone();
    bad["names"] = json!([{"repoKey":"2f61","name":null}]);
    bad["bindings"] = json!([{"projectId":"p1","repoKey":"00ff"}]);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted binding to a key absent from names");
    let mut bad = accepted.clone();
    bad["names"] = json!([{"repoKey":"00ff","name":null}]);
    bad["bindings"] = json!([{"projectId":"p1","repoKey":"00ff"},{"projectId":"p1","repoKey":"00ff"}]);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted duplicate binding projectId");
    let many_bindings = (0..200).map(|n| json!({"projectId":format!("p{n}"),"repoKey":"00ff"})).collect::<Vec<_>>();
    let mut accepted_many = accepted.clone();
    accepted_many["names"] = json!([{"repoKey":"00ff","name":null}]);
    accepted_many["bindings"] = json!(many_bindings);
    roundtrip::<RepoNamesResult>(&accepted_many);
    let mut bad = accepted_many.clone();
    bad["bindings"] = json!((0..201).map(|n| json!({"projectId":format!("p{n}"),"repoKey":"00ff"})).collect::<Vec<_>>());
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted 201 bindings");
    let mut bad = accepted.clone();
    bad["names"] = json!([{"repoKey":"00ff","name":null},{"repoKey":"2f61","name":null}]);
    bad["bindings"] = json!([{"projectId":"p1","repoKey":"00ff"}]);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted names key not covered by non-empty bindings");

    let warnings = (0..33).map(|_| json!({"code":"invalidRepoState","message":"x"})).collect::<Vec<_>>();
    let mut bad = accepted.clone();
    bad["names"] = json!([]);
    bad["warnings"] = json!(warnings);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted 33 warnings");
    let mut bad = accepted.clone();
    bad["warnings"] = json!([{"code":"invalidRepoState","message":"x".repeat(4097)}]);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted 4097-byte warning message");
    let mut accepted_warning = accepted.clone();
    accepted_warning["warnings"] = json!([{"code":"invalidRepoState","message":"x".repeat(4096)}]);
    roundtrip::<RepoNamesResult>(&accepted_warning);
    let mut bad = accepted.clone();
    bad["warnings"] = json!([{"code":"invalidRepoState","message":"x","extra":1}]);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted unknown warning field");
    let mut bad = accepted.clone();
    bad["names"] = json!([{"repoKey":"00ff","name":null,"extra":1}]);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted unknown RepoName field");
    let mut bad = accepted.clone();
    bad["names"] = json!([{"repoKey":"00ff","name":null}]);
    bad["bindings"] = json!([{"projectId":"p1","repoKey":"00ff","extra":1}]);
    assert!(serde_json::from_value::<RepoNamesResult>(bad).is_err(), "accepted unknown binding field");

    let mut parsed: RepoNamesResult = serde_json::from_value(f["repoNamesResults"]["named"].clone()).unwrap();
    parsed.names = vec![
        RepoName { repo_key: valid_key("2f61"), name: None },
        RepoName { repo_key: valid_key("00ff"), name: None },
    ];
    assert!(serde_json::to_value(&parsed).is_err(), "serialized unsorted names");
    parsed.names = vec![RepoName { repo_key: valid_key("00ff"), name: None }; 201];
    assert!(serde_json::to_value(&parsed).is_err(), "serialized 201 names");
    parsed.names = vec![RepoName { repo_key: valid_key("00ff"), name: None }];
    parsed.bindings = vec![RepoNameBinding { project_id: "p1".into(), repo_key: valid_key("2f61") }];
    assert!(serde_json::to_value(&parsed).is_err(), "serialized binding without a matching name");
    parsed.bindings = vec![RepoNameBinding { project_id: "p1".into(), repo_key: valid_key("00ff") }; 201];
    assert!(serde_json::to_value(&parsed).is_err(), "serialized 201 bindings");
    parsed.bindings = vec![
        RepoNameBinding { project_id: "p1".into(), repo_key: valid_key("00ff") },
        RepoNameBinding { project_id: "p1".into(), repo_key: valid_key("00ff") },
    ];
    assert!(serde_json::to_value(&parsed).is_err(), "serialized duplicate binding projectId");
    parsed.bindings = vec![RepoNameBinding { project_id: "p1".into(), repo_key: valid_key("00ff") }];
    parsed.names = vec![
        RepoName { repo_key: valid_key("00ff"), name: None },
        RepoName { repo_key: valid_key("2f61"), name: None },
    ];
    assert!(serde_json::to_value(&parsed).is_err(), "serialized names key not covered by non-empty bindings");
    parsed.names = vec![RepoName { repo_key: valid_key("00ff"), name: None }];
    parsed.warnings = (0..33).map(|_| Warning { code: "invalidRepoState".into(), message: "x".into() }).collect();
    assert!(serde_json::to_value(&parsed).is_err(), "serialized 33 warnings");
    parsed.warnings = vec![Warning { code: "invalidRepoState".into(), message: "x".repeat(4097) }];
    assert!(serde_json::to_value(&parsed).is_err(), "serialized 4097-byte warning message");
    parsed.warnings = Vec::new();
    parsed.project_revision = 9_007_199_254_740_992u64;
    assert!(serde_json::to_value(&parsed).is_err(), "serialized unsafe projectRevision");
}

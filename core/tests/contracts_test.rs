use treering_core::types::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

macro_rules! reject_raw {
    ($name:ident, $ty:ty, $raw:expr) => {
        #[test]
        fn $name() {
            assert!(serde_json::from_str::<$ty>($raw).is_err(), "accepted {}", $raw);
            for raw in ["null", "true", "1", r#""r""#, "[]"] {
                assert!(serde_json::from_str::<$ty>(raw).is_err(), "accepted {raw}");
            }
        }
    };
}
reject_raw!(request_empty_rejects_array, EmptyRequest, r#"["r"]"#);
reject_raw!(request_details_rejects_array, DetailsRequest, r#"["r","p","q","a"]"#);
reject_raw!(request_diff_rejects_array, DiffRequest, r#"["r","p","q","d","f"]"#);
reject_raw!(request_more_rejects_array, LoadHistoryRequest, r#"["more","r","p","q"]"#);
reject_raw!(request_initial_rejects_array, LoadHistoryRequest, r#"["initial","r","p",null,true]"#);
reject_raw!(request_refresh_rejects_array, LoadHistoryRequest, r#"["refresh","r","p",null,true]"#);
reject_raw!(unit_empty_tree_rejects_extra, ComparisonFrom, r#"{"kind":"emptyTree","oid":"x"}"#);
reject_raw!(unit_cancelled_rejects_extra, AddProjectResult, r#"{"outcome":"cancelled","repo":{}}"#);

macro_rules! scalar_string_only {
    ($name:ident, $ty:ty, $wire:expr, $wrong:expr) => {
        #[test]
        fn $name() {
            roundtrip::<$ty>(&json!($wire));
            assert!(serde_json::from_value::<$ty>(json!($wrong)).is_err());
            for bad in [json!({$wire:null}), json!([$wire]), Value::Null, json!(1), json!(true)] {
                assert!(serde_json::from_value::<$ty>(bad.clone()).is_err(), "accepted {bad}");
            }
        }
    };
}
scalar_string_only!(scalar_object_format, ObjectFormat, "sha1", "Sha1");
scalar_string_only!(scalar_object_kind, ObjectKind, "blob", "Blob");
scalar_string_only!(scalar_path_encoding, PathEncoding, "utf8", "Utf8");
scalar_string_only!(scalar_ref_type, RefType, "head", "Head");
scalar_string_only!(scalar_branch_type, BranchType, "remote", "Remote");
scalar_string_only!(scalar_change_status, ChangeStatus, "A", "a");
scalar_string_only!(scalar_diff_status, DiffStatus, "text", "Text");
scalar_string_only!(scalar_history_mode, HistoryMode, "initial", "Initial");
scalar_string_only!(scalar_head_kind, HeadKind, "attached", "Attached");
scalar_string_only!(scalar_history_state, HistoryState, "emptyRepository", "EmptyRepository");
scalar_string_only!(scalar_git_state, GitState, "ready", "Ready");
scalar_string_only!(scalar_graph_style, GraphStyle, "rounded", "Rounded");
scalar_string_only!(scalar_date_format, DateFormat, "Date & Time", "date & time");
scalar_string_only!(scalar_error_code, ErrorCode, "invalidRequest", "InvalidRequest");

fn reject_duplicate<T: DeserializeOwned>(raw: &str) {
    let error = serde_json::from_str::<T>(raw).err().expect("duplicate accepted");
    assert!(error.to_string().contains("duplicate field"), "{error}");
}

#[test]
fn raw_duplicate_fields_are_rejected() {
    reject_duplicate::<EmptyRequest>(r#"{"requestId":"r","requestId":"s"}"#);
    reject_duplicate::<DetailsRequest>(r#"{"requestId":"r","repoId":"p","queryId":"q","commitOid":"a","commitOid":"b"}"#);
    reject_duplicate::<DiffRequest>(r#"{"requestId":"r","repoId":"p","queryId":"q","detailsId":"d","fileId":"f","fileId":"g"}"#);
    for mode in ["initial", "refresh"] {
        reject_duplicate::<LoadHistoryRequest>(&format!(r#"{{"mode":"{mode}","requestId":"r","repoId":"p","filterRefId":null,"filterRefId":"f","showRemoteBranches":true}}"#));
    }
    reject_duplicate::<LoadHistoryRequest>(r#"{"mode":"more","requestId":"r","repoId":"p","queryId":"q","queryId":"s"}"#);
    reject_duplicate::<LoadHistoryRequest>(r#"{"mode":"more","mode":"more","requestId":"r","repoId":"p","queryId":"q"}"#);
    reject_duplicate::<ComparisonFrom>(r#"{"kind":"commit","oid":"a","oid":"b"}"#);
    reject_duplicate::<ComparisonFrom>(r#"{"kind":"emptyTree","kind":"emptyTree"}"#);
    reject_duplicate::<AddProjectResult>(r#"{"outcome":"cancelled","outcome":"cancelled"}"#);
}

#[test]
fn public_unit_variants_keep_exact_wire() {
    assert_eq!(serde_json::to_value(ComparisonFrom::EmptyTree).unwrap(), json!({"kind":"emptyTree"}));
    assert_eq!(serde_json::from_str::<ComparisonFrom>(r#"{"kind":"emptyTree"}"#).unwrap(), ComparisonFrom::EmptyTree);
    assert_eq!(serde_json::to_value(AddProjectResult::Cancelled {}).unwrap(), json!({"outcome":"cancelled"}));
    assert_eq!(serde_json::from_str::<AddProjectResult>(r#"{"outcome":"cancelled"}"#).unwrap(), AddProjectResult::Cancelled {});
}

#[test]
fn more_rejects_web_limits_and_paths() {
    let good = r#"{"requestId":"r1","repoId":"repo1","mode":"more","queryId":"q1"}"#;
    assert!(serde_json::from_str::<LoadHistoryRequest>(good).is_ok());
    for extra in [r#", "maxCommits":9000"#, r#", "path":"/etc/passwd"#,
        r#", "filterRefId":null"#, r#", "showRemoteBranches":true"#, r#", "args":[]"#] {
        let bad = format!("{}{}{}", &good[..good.len()-1], extra, "}");
        assert!(serde_json::from_str::<LoadHistoryRequest>(&bad).is_err());
    }
    assert!(serde_json::from_str::<DiffRequest>(
        r#"{"requestId":"r","repoId":"p","queryId":"q","detailsId":"d","fileId":"f","oldPath":"x"}"#
    ).is_err());
}

#[test]
fn missing_null_field_is_rejected() {
    for mode in ["initial", "refresh"] {
        let mut value = json!({"requestId":"r","repoId":"p","mode":mode,"showRemoteBranches":true});
        assert!(serde_json::from_value::<LoadHistoryRequest>(value.clone()).is_err());
        value["filterRefId"] = Value::Null;
        assert!(serde_json::from_value::<LoadHistoryRequest>(value.clone()).is_ok());
        value["queryId"] = json!("q");
        assert!(serde_json::from_value::<LoadHistoryRequest>(value).is_err());
    }
}

fn reject_mutations<T: DeserializeOwned>(good: Value) {
    assert!(serde_json::from_value::<T>(good.clone()).is_ok());
    let object = good.as_object().unwrap();
    for key in object.keys() {
        let mut bad = good.clone();
        bad.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<T>(bad).is_err(), "missing {key}");
        let mut bad = good.clone();
        bad[key] = json!(7);
        assert!(serde_json::from_value::<T>(bad).is_err(), "wrong type {key}");
    }
    for key in ["path", "executable", "args", "limit"] {
        let mut bad = good.clone();
        bad[key] = json!("x");
        assert!(serde_json::from_value::<T>(bad).is_err(), "unknown {key}");
    }
}

#[test]
fn all_requests_are_strict() {
    reject_mutations::<EmptyRequest>(json!({"requestId":"r"}));
    reject_mutations::<DetailsRequest>(json!({"requestId":"r","repoId":"p","queryId":"q","commitOid":"a"}));
    reject_mutations::<DiffRequest>(json!({"requestId":"r","repoId":"p","queryId":"q","detailsId":"d","fileId":"f"}));
    reject_mutations::<LoadHistoryRequest>(json!({"requestId":"r","repoId":"p","mode":"more","queryId":"q"}));
    for mode in ["initial", "refresh"] {
        reject_mutations::<LoadHistoryRequest>(json!({"requestId":"r","repoId":"p","mode":mode,"filterRefId":"f","showRemoteBranches":true}));
    }
    // Structural decoding does not imply value validation.
    assert!(serde_json::from_value::<EmptyRequest>(json!({"requestId":"!"})).is_ok());
}

#[test]
fn ids_are_bounded_ascii() {
    for max in [64, 128] {
        assert_eq!(validate_id(&"a".repeat(max), max), Ok(()));
        assert_eq!(validate_id("AZaz09_-", max), Ok(()));
        for bad in ["".to_owned(), "a".repeat(max+1), "é".into(), "a/b".into(), "a b".into(), "a\n".into(), "a.b".into()] {
            assert_eq!(validate_id(&bad, max), Err(ErrorCode::InvalidRequest));
        }
    }
}

#[test]
fn oid_width_follows_format() {
    for (format, width) in [(ObjectFormat::Sha1, 40), (ObjectFormat::Sha256, 64)] {
        assert_eq!(validate_oid(&"a".repeat(width), format), Ok(()));
        assert_eq!(validate_oid(&"F".repeat(width), format), Ok(()));
        for bad in ["a".repeat(width-1), "a".repeat(width+1), "g".repeat(width), "HEAD^".into(), "é".repeat(width/2)] {
            assert_eq!(validate_oid(&bad, format), Err(ErrorCode::InvalidOid));
        }
    }
}

#[test]
fn error_is_camel_case_and_bounded() {
    assert_eq!(serde_json::to_value(AppError::new("r", ErrorCode::InvalidRequest, "bad", false)).unwrap(),
        json!({"requestId":"r","code":"invalidRequest","message":"bad","retryable":false,"diagnosticTruncated":false}));
    for message in ["x".repeat(4096), "x".repeat(4097), format!("{}😀", "x".repeat(4095)), "界".repeat(2000)] {
        let error = AppError::new("r", ErrorCode::GitFailed, &message, true);
        assert!(error.message.len() <= 4096);
        assert!(message.starts_with(&error.message));
        assert_eq!(error.diagnostic_truncated, message.len() > 4096);
        assert!(error.retryable);
    }
}

fn roundtrip<T: Serialize + DeserializeOwned>(value: &Value) {
    let decoded: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), *value);
}

#[test]
fn fixtures_roundtrip_and_defaults_match() {
    let fixtures: Value = serde_json::from_str(include_str!("../../tests/fixtures/contracts.json")).unwrap();
    roundtrip::<LoadHistoryRequest>(&fixtures["initial"]);
    roundtrip::<LoadHistoryRequest>(&fixtures["refresh"]);
    roundtrip::<LoadHistoryRequest>(&fixtures["more"]);
    roundtrip::<HistoryResult>(&fixtures["emptyHistory"]);
    roundtrip::<HistoryResult>(&fixtures["readyHistory"]);
    roundtrip::<DetailsResult>(&fixtures["rootDetails"]);
    roundtrip::<DiffResult>(&fixtures["binaryDiff"]);
    roundtrip::<DiffResult>(&fixtures["textDiff"]);
    roundtrip::<AppError>(&fixtures["error"]);
    roundtrip::<Bootstrap>(&fixtures["bootstrap"]);
    roundtrip::<AddProjectResult>(&fixtures["cancelled"]);
    roundtrip::<Reply<HistoryResult>>(&fixtures["reply"]);
    assert_eq!(serde_json::to_value(Defaults::default()).unwrap(), fixtures["bootstrap"]["defaults"]);
}

#[test]
fn old_project_wire_is_rejected_and_new_snapshot_is_strict() {
    let old:Value=serde_json::from_str(include_str!("../../tests/fixtures/contracts.json")).unwrap();
    let new:Value=serde_json::from_str(include_str!("../../tests/fixtures/contracts-project-tree.json")).unwrap();
    // The deprecated flat shapes must not decode into the product tree wire.
    assert!(serde_json::from_value::<ProjectInfo>(old["project"].clone()).is_err());
    assert!(serde_json::from_value::<TreeDropSummary>(old["drop"].clone()).is_err());
    assert!(serde_json::from_value::<ProjectList>(old["projectList"].clone()).is_err());
    assert!(serde_json::from_value::<OpenProjectRequest>(old["openProjectRequest"].clone()).is_err());
    assert!(serde_json::from_value::<ReorderProjectsRequest>(old["reorderRequest"].clone()).is_err());
    assert!(serde_json::from_value::<OpenProjectResult>(old["projectOpened"].clone()).is_err());
    assert!(serde_json::from_value::<AddProjectResult>(old["addedOpened"].clone()).is_err());
    // The unchanged remove request and cancelled union remain legal.
    roundtrip::<RemoveProjectRequest>(&old["projectIdRequest"]);
    roundtrip::<AddProjectResult>(&old["cancelled"]);
    // The new fixture is the product authority and round-trips exactly.
    roundtrip::<ProjectSnapshot>(&new["snapshots"][0]);
    roundtrip::<AddProjectResult>(&new["addResults"][1]);
    roundtrip::<OpenProjectResult>(&new["openResults"][0]);
    let mut list=new["snapshots"][0]["list"].clone();
    list["activeRepoId"]=json!("repo_1");list["activeProjectIds"]=json!(["proj_1"]);roundtrip::<ProjectList>(&list);
    list["activeRepoId"]=Value::Null;assert!(serde_json::from_value::<ProjectList>(list).is_err(),"active project without repo must fail");
}

#[test]
fn enums_use_exact_wire_values() {
    let codes = ["gitMissing","gitUnsupported","gitUnavailable","notRepository","unsupportedRepo","repoUnavailable","repositoryChanged","staleSession","invalidRequest","invalidRef","invalidOid","invalidFile","missingObject","gitFailed","parseError","diffMismatch","busy","timeout","outputLimit","staleRequest","readOnly","permissionDenied"];
    for code in codes { roundtrip::<ErrorCode>(&json!(code)); }
    assert!(serde_json::from_value::<ErrorCode>(json!("noRepo")).is_err());
    assert!(serde_json::from_value::<ErrorCode>(json!("GitMissing")).is_err());
    for value in ["sha1","sha256"] { roundtrip::<ObjectFormat>(&json!(value)); }
    for value in ["blob","gitlink"] { roundtrip::<ObjectKind>(&json!(value)); }
    for value in ["utf8","escapedBytes"] { roundtrip::<PathEncoding>(&json!(value)); }
    for value in ["head","tag","remote"] { roundtrip::<RefType>(&json!(value)); }
    for value in ["A","M","D","R","T"] { roundtrip::<ChangeStatus>(&json!(value)); }
    for value in ["text","binary","tooLarge","unsupportedEncoding","submodule"] { roundtrip::<DiffStatus>(&json!(value)); }
    for value in ["initial","refresh","more"] { roundtrip::<HistoryMode>(&json!(value)); }
    assert!(serde_json::from_value::<ChangeStatus>(json!("a")).is_err());
    assert!(serde_json::from_value::<ObjectFormat>(json!("Sha1")).is_err());
}

#[test]
fn js_numbers_are_safe_and_diff_patch_is_status_bound() {
    let mut f: Value = serde_json::from_str(include_str!("../../tests/fixtures/contracts.json")).unwrap();
    let mut history: HistoryResult = serde_json::from_value(f["emptyHistory"].clone()).unwrap();
    history.requested_count = 9_007_199_254_740_992;
    assert!(serde_json::to_value(history).is_err());
    f["emptyHistory"]["requestedCount"] = json!(9_007_199_254_740_992u64);
    assert!(serde_json::from_value::<HistoryResult>(f["emptyHistory"].clone()).is_err());
    f["binaryDiff"]["patch"] = json!("not text");
    assert!(serde_json::from_value::<DiffResult>(f["binaryDiff"].clone()).is_err());
    let mut diff: DiffResult = serde_json::from_value(f["textDiff"].clone()).unwrap();
    diff.status = DiffStatus::Binary;
    assert!(serde_json::to_value(diff).is_err());
    f["textDiff"]["patch"] = Value::Null;
    assert!(serde_json::from_value::<DiffResult>(f["textDiff"].clone()).is_err());
    let mut details: DetailsResult = serde_json::from_value(f["rootDetails"].clone()).unwrap();
    details.file_changes[0].additions = Some(9_007_199_254_740_992);
    assert!(serde_json::to_value(details).is_err());
}

#[test]
fn palette_and_warning_lists_are_bounded_at_runtime() {
    let mut defaults = Defaults::default();
    defaults.graph_colours.pop();
    assert!(serde_json::to_value(&defaults).is_err());
    let mut value = json!({"git":"missing","gitVersion":null,"displayGitPath":null,
        "defaults":Defaults::default(),"activeRepo":null,"diagnostics":[]});
    value["defaults"]["graphColours"] = json!(["red"]);
    assert!(serde_json::from_value::<Bootstrap>(value).is_err());
    let mut history: HistoryResult = serde_json::from_str::<Value>(include_str!("../../tests/fixtures/contracts.json"))
        .and_then(|v| serde_json::from_value(v["emptyHistory"].clone())).unwrap();
    history.warnings = vec![Warning { code:"c".into(), message:"m".into() }; 32];
    assert!(serde_json::to_value(&history).is_ok());
    history.warnings.push(Warning { code:"x".into(), message:"m".into() });
    assert!(serde_json::to_value(&history).is_err());
}

#[test]
fn required_output_nulls_and_number_boundaries() {
    let f: Value = serde_json::from_str(include_str!("../../tests/fixtures/contracts.json")).unwrap();
    for (value, key) in [(&f["emptyHistory"],"effectiveFilter"), (&f["emptyHistory"]["head"],"oid"),
        (&f["readyHistory"]["refs"][0],"symbolicTarget"), (&f["rootDetails"]["fileChanges"][0],"from"),
        (&f["rootDetails"]["fileChanges"][0],"similarity"), (&f["binaryDiff"],"patch")] {
        let mut bad = value.clone(); bad.as_object_mut().unwrap().remove(key);
        match key {
            "effectiveFilter" => assert!(serde_json::from_value::<HistoryResult>(bad).is_err()),
            "oid" => assert!(serde_json::from_value::<HeadState>(bad).is_err()),
            "symbolicTarget" => assert!(serde_json::from_value::<CatalogRef>(bad).is_err()),
            "from" | "similarity" => assert!(serde_json::from_value::<FileChange>(bad).is_err()),
            "patch" => assert!(serde_json::from_value::<DiffResult>(bad).is_err()),
            _ => unreachable!(),
        }
    }
    for date in [-9_007_199_254_740_991i64, 9_007_199_254_740_991] {
        let mut node = f["readyHistory"]["commits"][0].clone(); node["date"] = json!(date);
        roundtrip::<GitCommitNode>(&node);
        node["date"] = json!(if date < 0 { date-1 } else { date+1 });
        assert!(serde_json::from_value::<GitCommitNode>(node).is_err());
    }
    for key in ["additions", "deletions", "similarity"] {
        let mut change = f["rootDetails"]["fileChanges"][0].clone();
        change[key] = json!(9_007_199_254_740_991u64); roundtrip::<FileChange>(&change);
        change[key] = json!(9_007_199_254_740_992u64);
        assert!(serde_json::from_value::<FileChange>(change.clone()).is_err());
        change[key] = json!(-1); assert!(serde_json::from_value::<FileChange>(change).is_err());
    }
    let mut comparison = f["rootDetails"]["comparison"].clone();
    comparison["parentIndex"] = json!(1);
    assert!(serde_json::from_value::<Comparison>(comparison).is_err());
    let mut branch = f["readyHistory"]["branchOptions"][0].clone(); branch["type"] = json!("tag");
    assert!(serde_json::from_value::<BranchOption>(branch).is_err());
}

fn strict_object<T:Serialize+DeserializeOwned>(good:&Value) {
    roundtrip::<T>(good);
    for key in good.as_object().unwrap().keys() {
        let mut bad=good.clone(); bad.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<T>(bad).is_err(),"missing {key}");
    }
    let mut extra=good.clone(); extra["extra"]=json!(true); assert!(serde_json::from_value::<T>(extra).is_err());
    for bad in [Value::Null,json!(true),json!(0),json!("x"),json!([]),Value::Array(good.as_object().unwrap().values().cloned().collect())] { assert!(serde_json::from_value::<T>(bad).is_err()); }
    let raw=serde_json::to_string(good).unwrap();
    for (key,value) in good.as_object().unwrap() {
        let duplicate=format!("{},{}:{}}}",&raw[..raw.len()-1],serde_json::to_string(key).unwrap(),value);
        assert!(serde_json::from_str::<T>(&duplicate).is_err(),"accepted {duplicate}");
    }
}
#[test]
fn sidebar_objects_are_deep_strict_and_roundtrip() {
    let new:Value=serde_json::from_str(include_str!("../../tests/fixtures/contracts-project-tree.json")).unwrap();
    let list=&new["snapshots"][0]["list"];
    let project=&list["projects"][0];
    let tree=&new["snapshots"][0]["tree"];
    let node=&tree["repositories"][0];
    for (ty,value) in [
        ("project",project),("tree",tree),("node",node),("list",list),("snapshot",&new["snapshots"][0]),
    ] {
        let mut bad=value.clone();bad["extra"]=json!(1);
        let result=match ty {"project"=>serde_json::from_value::<ProjectInfo>(bad).map(|_|()),"tree"=>serde_json::from_value::<ProjectTree>(bad).map(|_|()),"node"=>serde_json::from_value::<RepositoryNode>(bad).map(|_|()),"list"=>serde_json::from_value::<ProjectList>(bad).map(|_|()),_=>serde_json::from_value::<ProjectSnapshot>(bad).map(|_|())};
        assert!(result.is_err(),"{ty} accepted an unknown field");
        let mut missing=value.clone();let first_key=missing.as_object().unwrap().keys().next().unwrap().clone();missing.as_object_mut().unwrap().remove(&first_key);
        let result=match ty {"project"=>serde_json::from_value::<ProjectInfo>(missing).map(|_|()),"tree"=>serde_json::from_value::<ProjectTree>(missing).map(|_|()),"node"=>serde_json::from_value::<RepositoryNode>(missing).map(|_|()),"list"=>serde_json::from_value::<ProjectList>(missing).map(|_|()),_=>serde_json::from_value::<ProjectSnapshot>(missing).map(|_|())};
        assert!(result.is_err(),"{ty} accepted a missing required field");
    }
    roundtrip::<ProjectTree>(tree);
    roundtrip::<RepositoryNode>(node);
    strict_object::<ProjectInfo>(project);
    roundtrip::<Reply<ProjectSnapshot>>(&json!({"requestId":"r","data":new["snapshots"][0]}));
    roundtrip::<ErrorCode>(&json!("storageFailed"));
}
#[test]
fn sidebar_safe_numbers_ids_counts_and_arrays() {
    let new:Value=serde_json::from_str(include_str!("../../tests/fixtures/contracts-project-tree.json")).unwrap();
    for bad in [json!(-1),json!(1.5),json!(9_007_199_254_740_992u64),json!("1")] {
        let mut list=new["snapshots"][0]["list"].clone();list["revision"]=bad.clone();
        assert!(serde_json::from_value::<ProjectList>(list).is_err());
        let mut node=new["snapshots"][0]["tree"]["repositories"][0].clone();node["hidden"]=bad;
        assert!(serde_json::from_value::<RepositoryNode>(node).is_err());
    }
    let too_many=json!((0..201).map(|n|format!("project_{n}")).collect::<Vec<_>>());
    let mut request=json!({"requestId":"r","projectId":null,"order":[]});request["order"]=too_many;
    assert!(serde_json::from_value::<ReorderProjectsRequest>(request).is_err());
    let mut leaf=json!({"requestId":"r","projectId":"p","order":[]});
    leaf["order"]=json!((0..1001).map(|n|format!("repository_{n}")).collect::<Vec<_>>());
    assert!(serde_json::from_value::<ReorderProjectsRequest>(leaf).is_err());
}
#[test]
fn sidebar_nested_layers_and_serializer_boundaries() {
    let old:Value=serde_json::from_str(include_str!("../../tests/fixtures/contracts.json")).unwrap();
    // Old nested unions are gone; only the common cancelled branch survives.
    let mut cancelled=old["addedOpened"].clone();cancelled["outcome"]=json!("cancelled");
    for key in ["project","repo","list"] {let mut bad=cancelled.clone();bad[key]=json!({});assert!(serde_json::from_value::<AddProjectResult>(bad).is_err());}
    roundtrip::<AddProjectResult>(&old["cancelled"]);
}
#[test]
fn sidebar_reply_ids_are_strict_in_both_directions() {
    let new:Value=serde_json::from_str(include_str!("../../tests/fixtures/contracts-project-tree.json")).unwrap();
    for id in ["", "!", &"r".repeat(65)] {let reply=json!({"requestId":id,"data":new["snapshots"][0]});assert!(serde_json::from_value::<Reply<ProjectSnapshot>>(reply).is_err());}
    let reply=Reply {request_id:"!".into(),data:serde_json::from_value::<ProjectSnapshot>(new["snapshots"][0].clone()).unwrap()};assert!(serde_json::to_value(reply).is_err());
}

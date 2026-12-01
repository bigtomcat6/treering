use treering_core::types::project_tree::*;
use treering_core::types::{ObjectFormat, PathEncoding, RepoInfo, RepoKey, Warning};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn fixtures() -> Value {
    serde_json::from_str(include_str!("../../tests/fixtures/contracts-project-tree.json")).unwrap()
}

fn roundtrip<T: Serialize + DeserializeOwned>(value: &Value) {
    let decoded: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), *value);
}

fn rejected<T: DeserializeOwned>(value: &Value, what: &str) {
    assert!(serde_json::from_value::<T>(value.clone()).is_err(), "accepted {what}");
}

fn request_roundtrip(kind: &str, value: &Value) {
    match kind {
        "listProjects" => roundtrip::<ListProjectsRequest>(value),
        "addProject" => roundtrip::<AddProjectRequest>(value),
        "openProject" => roundtrip::<OpenProjectRequest>(value),
        "removeProject" => roundtrip::<RemoveProjectRequest>(value),
        "reorderProjects" => roundtrip::<ReorderProjectsRequest>(value),
        "refreshProjectTree" => roundtrip::<RefreshProjectTreeRequest>(value),
        "cancelProjectScan" => roundtrip::<CancelProjectScanRequest>(value),
        "updateProjectTreeState" => roundtrip::<UpdateProjectTreeStateRequest>(value),
        other => panic!("unrouted request fixture {other}"),
    }
}

fn request_rejected(kind: &str, value: &Value, what: &str) {
    match kind {
        "listProjects" => rejected::<ListProjectsRequest>(value, what),
        "addProject" => rejected::<AddProjectRequest>(value, what),
        "openProject" => rejected::<OpenProjectRequest>(value, what),
        "removeProject" => rejected::<RemoveProjectRequest>(value, what),
        "reorderProjects" => rejected::<ReorderProjectsRequest>(value, what),
        "refreshProjectTree" => rejected::<RefreshProjectTreeRequest>(value, what),
        "cancelProjectScan" => rejected::<CancelProjectScanRequest>(value, what),
        "updateProjectTreeState" => rejected::<UpdateProjectTreeStateRequest>(value, what),
        other => panic!("unrouted request fixture {other}"),
    }
}

fn request_group(f: &Value) -> &serde_json::Map<String, Value> {
    f["requests"].as_object().unwrap()
}

fn duplicate_first_key(value: &Value) -> String {
    let raw = serde_json::to_string(value).unwrap();
    let key = value.as_object().unwrap().keys().next().unwrap();
    let field = serde_json::to_string(&value[key]).unwrap();
    format!("{{\"{key}\":{field},{}", &raw[1..])
}

#[test]
fn fixture_groups_are_exact_and_every_entry_roundtrips() {
    let f = fixtures();
    let mut top: Vec<_> = f.as_object().unwrap().keys().cloned().collect();
    top.sort();
    assert_eq!(top, ["addResults", "cancelResults", "openResults", "requests", "snapshots"]);

    let requests = request_group(&f);
    let mut kinds: Vec<_> = requests.keys().cloned().collect();
    kinds.sort();
    assert_eq!(
        kinds,
        [
            "addProject", "cancelProjectScan", "listProjects", "openProject", "refreshProjectTree",
            "removeProject", "reorderProjects", "updateProjectTreeState"
        ]
    );

    let mut request_count = 0;
    for (kind, samples) in requests {
        let samples = samples.as_array().unwrap();
        assert!(!samples.is_empty(), "empty request fixture group {kind}");
        for sample in samples {
            request_roundtrip(kind, sample);
            if kind == "updateProjectTreeState" {
                roundtrip::<TreeStateChange>(&sample["change"]);
            }
            request_count += 1;
        }
    }
    assert_eq!(request_count, 13);

    let snapshots = f["snapshots"].as_array().unwrap();
    assert_eq!(snapshots.len(), 4);
    for sample in snapshots {
        roundtrip::<ProjectSnapshot>(sample);
    }

    let adds = f["addResults"].as_array().unwrap();
    assert_eq!(adds.len(), 2);
    for sample in adds {
        roundtrip::<AddProjectResult>(sample);
    }

    let opens = f["openResults"].as_array().unwrap();
    assert_eq!(opens.len(), 1);
    for sample in opens {
        roundtrip::<OpenProjectResult>(sample);
    }

    let cancels = f["cancelResults"].as_array().unwrap();
    assert_eq!(cancels.len(), 2);
    for sample in cancels {
        roundtrip::<CancelProjectScanResult>(sample);
    }
}

#[test]
fn tree_contract_is_closed() {
    let f = fixtures();

    // Requests: no unknown field, every field required, map-only.
    for (kind, samples) in request_group(&f) {
        for sample in samples.as_array().unwrap() {
            let mut unknown = sample.clone();
            unknown["unexpected"] = json!(1);
            request_rejected(kind, &unknown, &format!("unknown top-level field for {kind}"));

            for field in sample.as_object().unwrap().keys() {
                let mut missing = sample.clone();
                missing.as_object_mut().unwrap().remove(field);
                request_rejected(kind, &missing, &format!("missing {field} for {kind}"));
            }

            for scalar in [json!(null), json!([]), json!("x"), json!(1), json!(true)] {
                request_rejected(kind, &scalar, &format!("scalar {scalar} for {kind}"));
            }

            assert!(
                serde_json::from_str::<serde_json::Value>(&duplicate_first_key(sample)).is_ok(),
                "fixture duplicate probe must remain valid JSON"
            );
            let raw = duplicate_first_key(sample);
            let bad = match kind.as_str() {
                "listProjects" => serde_json::from_str::<ListProjectsRequest>(&raw).map(|_| ()),
                "addProject" => serde_json::from_str::<AddProjectRequest>(&raw).map(|_| ()),
                "openProject" => serde_json::from_str::<OpenProjectRequest>(&raw).map(|_| ()),
                "removeProject" => serde_json::from_str::<RemoveProjectRequest>(&raw).map(|_| ()),
                "reorderProjects" => serde_json::from_str::<ReorderProjectsRequest>(&raw).map(|_| ()),
                "refreshProjectTree" => serde_json::from_str::<RefreshProjectTreeRequest>(&raw).map(|_| ()),
                "cancelProjectScan" => serde_json::from_str::<CancelProjectScanRequest>(&raw).map(|_| ()),
                "updateProjectTreeState" => serde_json::from_str::<UpdateProjectTreeStateRequest>(&raw).map(|_| ()),
                other => panic!("unrouted request fixture {other}"),
            };
            assert!(bad.is_err(), "accepted raw duplicate for {kind}");
        }
    }

    // Old open request dropId is not part of the new wire.
    for drop_id in [json!(null), json!(1)] {
        let mut old = f["requests"]["openProject"][0].clone();
        old["dropId"] = drop_id;
        rejected::<OpenProjectRequest>(&old, "old open dropId");
    }

    // IDs and enums are exact and bounded.
    let mut open = f["requests"]["openProject"][0].clone();
    open["projectId"] = json!("proj/1");
    rejected::<OpenProjectRequest>(&open, "project ID with slash");
    open["projectId"] = json!("p".repeat(129));
    rejected::<OpenProjectRequest>(&open, "project ID over 128 bytes");
    open["projectId"] = json!("p".repeat(128));
    roundtrip::<OpenProjectRequest>(&open);
    open["projectId"] = json!("proj_1");
    open["repositoryId"] = json!("r".repeat(129));
    rejected::<OpenProjectRequest>(&open, "repository ID over 128 bytes");
    open["repositoryId"] = json!("repository:1");
    rejected::<OpenProjectRequest>(&open, "repository ID with colon");
    open = f["requests"]["openProject"][0].clone();
    open["requestId"] = json!("r".repeat(65));
    rejected::<OpenProjectRequest>(&open, "request ID over 64 bytes");

    let mut list_request = f["requests"]["listProjects"][0].clone();
    list_request["projectId"] = json!(1);
    rejected::<ListProjectsRequest>(&list_request, "scalar list projectId");
    let mut reorder_request = f["requests"]["reorderProjects"][0].clone();
    reorder_request["projectId"] = json!(1);
    rejected::<ReorderProjectsRequest>(&reorder_request, "scalar reorder projectId");

    let mut cancel = f["requests"]["cancelProjectScan"][0].clone();
    cancel["scanRequestId"] = json!("s".repeat(65));
    rejected::<CancelProjectScanRequest>(&cancel, "scan request ID over 64 bytes");
    cancel = f["requests"]["cancelProjectScan"][0].clone();
    cancel["generation"] = json!(9_007_199_254_740_992u64);
    rejected::<CancelProjectScanRequest>(&cancel, "unsafe cancel generation");

    let mut refresh = f["requests"]["refreshProjectTree"][0].clone();
    refresh["expectedGeneration"] = json!(9_007_199_254_740_991u64);
    roundtrip::<RefreshProjectTreeRequest>(&refresh);
    refresh["expectedGeneration"] = json!(9_007_199_254_740_992u64);
    rejected::<RefreshProjectTreeRequest>(&refresh, "unsafe expected generation");
    refresh["expectedGeneration"] = json!(-1);
    rejected::<RefreshProjectTreeRequest>(&refresh, "negative expected generation");

    // Response maps: unknown, missing required-null fields, map-only and raw duplicates.
    let full = f["snapshots"][0].clone();
    let mut bad = full.clone();
    bad["unexpected"] = json!(1);
    rejected::<ProjectSnapshot>(&bad, "unknown snapshot field");
    for field in ["list", "tree"] {
        let mut bad = full.clone();
        bad.as_object_mut().unwrap().remove(field);
        rejected::<ProjectSnapshot>(&bad, &format!("missing snapshot {field}"));
    }
    for scalar in [json!(null), json!([]), json!("x"), json!(1), json!(true)] {
        rejected::<ProjectSnapshot>(&scalar, &format!("snapshot scalar {scalar}"));
    }
    let raw = serde_json::to_string(&full).unwrap().replacen("\"revision\":7", "\"revision\":7,\"revision\":7", 1);
    assert!(serde_json::from_str::<ProjectSnapshot>(&raw).is_err(), "accepted duplicate list revision");

    for path in [
        vec!["list", "activeRepoId"],
        vec!["list", "activeRepoKey"],
        vec!["list", "lastDrop"],
        vec!["list", "projects", "0", "alias"],
        vec!["list", "projects", "0", "scan", "maxDepth"],
        vec!["list", "projects", "0", "scan", "reason"],
        vec!["list", "migration", "entries", "0", "reason"],
        vec!["tree"],
    ] {
        let mut bad = full.clone();
        let (last, parents) = path.split_last().unwrap();
        let mut here = &mut bad;
        for part in parents {
            here = if let Ok(index) = part.parse::<usize>() {
                &mut here.as_array_mut().unwrap()[index]
            } else {
                &mut here[*part]
            };
        }
        here.as_object_mut().unwrap().remove(*last);
        rejected::<ProjectSnapshot>(&bad, &format!("missing required-null {path:?}"));
    }

    for path in [
        vec!["list"],
        vec!["list", "projects", "0"],
        vec!["list", "projects", "0", "scan"],
        vec!["list", "lastDrop"],
        vec!["list", "migration"],
        vec!["list", "migration", "entries", "0"],
        vec!["tree"],
        vec!["tree", "repositories", "0"],
    ] {
        let mut bad = full.clone();
        let mut here = &mut bad;
        for part in &path {
            here = if let Ok(index) = part.parse::<usize>() {
                &mut here.as_array_mut().unwrap()[index]
            } else {
                &mut here[*part]
            };
        }
        *here = json!([]);
        rejected::<ProjectSnapshot>(&bad, &format!("array nested object {path:?}"));
    }

    let mut bad = full.clone();
    bad["list"]["projects"] = json!(1);
    rejected::<ProjectSnapshot>(&bad, "scalar project");
    let mut bad = full.clone();
    bad["tree"]["repositories"] = json!("x");
    rejected::<ProjectSnapshot>(&bad, "scalar repositories");
    let mut bad = full.clone();
    bad["list"]["migration"] = json!(true);
    rejected::<ProjectSnapshot>(&bad, "scalar migration");
    let mut bad = full.clone();
    bad["tree"]["warnings"] = json!(false);
    rejected::<ProjectSnapshot>(&bad, "scalar warnings");

    let mut bad = full.clone();
    bad["list"]["projects"][0]["projectId"] = json!("bad/id");
    rejected::<ProjectSnapshot>(&bad, "invalid project ID");
    let mut bad = full.clone();
    bad["tree"]["repositories"][0]["repositoryId"] = json!("bad/id");
    rejected::<ProjectSnapshot>(&bad, "invalid repository node ID");
    let mut bad = full.clone();
    bad["tree"]["repositories"][0]["isProjectRoot"] = json!(false);
    rejected::<ProjectSnapshot>(&bad, "root leaf without dot relative path");
    let mut bad = full.clone();
    bad["tree"]["repositories"][1]["relativePath"] = json!(".");
    rejected::<ProjectSnapshot>(&bad, "non-root leaf with dot relative path");
    let mut bad = full.clone();
    bad["tree"]["repositories"][1]["relativePath"] = json!("r".repeat(16385));
    rejected::<ProjectSnapshot>(&bad, "relativePath over 16384 bytes");
    let mut bad = full.clone();
    let duplicate = bad["list"]["projects"][0].clone();
    bad["list"]["projects"].as_array_mut().unwrap().push(duplicate);
    rejected::<ProjectSnapshot>(&bad, "duplicate project ID");
    let mut bad = full.clone();
    let duplicate = bad["tree"]["repositories"][0].clone();
    bad["tree"]["repositories"].as_array_mut().unwrap().push(duplicate);
    bad["list"]["projects"][0]["scan"]["cachedCount"] = json!(3);
    rejected::<ProjectSnapshot>(&bad, "duplicate repository ID");
    let mut bad = full.clone();
    bad["list"]["projects"][0]["displayName"] = json!("n".repeat(4097));
    rejected::<ProjectSnapshot>(&bad, "displayName over 4096 bytes");
    let mut bad = full.clone();
    bad["list"]["projects"][0]["displayPath"] = json!("p".repeat(16385));
    rejected::<ProjectSnapshot>(&bad, "displayPath over 16384 bytes");
    let mut bad = full.clone();
    bad["list"]["projects"][0]["alias"] = json!("a".repeat(256));
    rejected::<ProjectSnapshot>(&bad, "alias over 255 bytes");
    let mut bad = full.clone();
    bad["list"]["projects"][0]["alias"] = json!("line\nbreak");
    rejected::<ProjectSnapshot>(&bad, "alias control character");
    let mut bad = full.clone();
    bad["list"]["projects"][0]["alias"] = json!("");
    rejected::<ProjectSnapshot>(&bad, "empty alias");
    let mut good = full.clone();
    good["list"]["projects"][0]["alias"] = json!("a".repeat(255));
    roundtrip::<ProjectSnapshot>(&good);

    let mut bad = full.clone();
    bad["list"]["revision"] = json!(9_007_199_254_740_992u64);
    rejected::<ProjectSnapshot>(&bad, "unsafe list revision");
    let mut bad = full.clone();
    bad["list"]["projects"][0]["scan"]["generation"] = json!(9_007_199_254_740_992u64);
    rejected::<ProjectSnapshot>(&bad, "unsafe scan generation");
    let mut bad = full.clone();
    bad["list"]["projects"][0]["scan"]["cachedCount"] = json!(9_007_199_254_740_992u64);
    rejected::<ProjectSnapshot>(&bad, "unsafe cachedCount");
    let mut bad = full.clone();
    bad["tree"]["revision"] = json!(9_007_199_254_740_992u64);
    rejected::<ProjectSnapshot>(&bad, "unsafe tree revision");

    for (path, wrong) in [
        (vec!["list", "projects", "0", "scan", "state"], json!("Complete")),
        (vec!["list", "projects", "0", "scan", "reason"], json!("time_limit")),
        (vec!["list", "projects", "0", "status"], json!("Available")),
        (vec!["list", "projects", "0", "pathEncoding"], json!("UTF8")),
        (vec!["list", "migration", "source"], json!("projectsV1")),
        (vec!["list", "migration", "entries", "0", "outcome"], json!("Imported")),
        (vec!["list", "migration", "entries", "1", "reason"], json!("linkedworktree")),
        (vec!["tree", "repositories", "0", "pathEncoding"], json!("escapedbytes")),
    ] {
        let mut bad = full.clone();
        let mut here = &mut bad;
        let (last, parents) = path.split_last().unwrap();
        for part in parents {
            here = if let Ok(index) = part.parse::<usize>() {
                &mut here.as_array_mut().unwrap()[index]
            } else {
                &mut here[*part]
            };
        }
        here[*last] = wrong.clone();
        rejected::<ProjectSnapshot>(&bad, &format!("wrong enum at {path:?}"));
    }

    // Nested unknown fields are rejected at every object layer.
    for path in [
        vec!["list"],
        vec!["list", "projects", "0"],
        vec!["list", "projects", "0", "scan"],
        vec!["list", "lastDrop"],
        vec!["list", "migration"],
        vec!["list", "migration", "entries", "0"],
        vec!["tree"],
        vec!["tree", "repositories", "0"],
        vec!["list", "warnings", "0"],
    ] {
        let mut bad = full.clone();
        let mut here = &mut bad;
        for part in &path {
            here = if let Ok(index) = part.parse::<usize>() {
                &mut here.as_array_mut().unwrap()[index]
            } else {
                &mut here[*part]
            };
        }
        here["unexpected"] = json!(1);
        rejected::<ProjectSnapshot>(&bad, &format!("unknown nested field at {path:?}"));
    }

    // Add/open/cancel results are closed too.
    let add = f["addResults"][1].clone();
    let mut bad = add.clone();
    bad["unexpected"] = json!(1);
    rejected::<AddProjectResult>(&bad, "unknown add result field");
    let mut bad = add.clone();
    bad.as_object_mut().unwrap().remove("snapshot");
    rejected::<AddProjectResult>(&bad, "missing add snapshot");
    let mut bad = add.clone();
    bad["existing"] = json!("false");
    rejected::<AddProjectResult>(&bad, "string add existing");
    for scalar in [json!(null), json!([]), json!("x")] {
        rejected::<AddProjectResult>(&scalar, &format!("add result scalar {scalar}"));
    }
    let raw = serde_json::to_string(&add).unwrap();
    let duplicate = raw.replacen("\"outcome\":\"added\"", "\"outcome\":\"added\",\"outcome\":\"added\"", 1);
    assert!(serde_json::from_str::<AddProjectResult>(&duplicate).is_err(), "accepted duplicate add outcome");

    let open_result = f["openResults"][0].clone();
    let mut bad = open_result.clone();
    bad["unexpected"] = json!(1);
    rejected::<OpenProjectResult>(&bad, "unknown open result field");
    let mut bad = open_result.clone();
    bad["repo"]["unexpected"] = json!(1);
    rejected::<OpenProjectResult>(&bad, "unknown repo field");
    for field in ["projectId", "repositoryId", "repoKey", "repo"] {
        let mut bad = open_result.clone();
        bad.as_object_mut().unwrap().remove(field);
        rejected::<OpenProjectResult>(&bad, &format!("missing open result {field}"));
    }
    let mut bad = open_result.clone();
    bad["repoKey"] = json!("AB");
    rejected::<OpenProjectResult>(&bad, "uppercase repoKey");
    let mut bad = open_result.clone();
    bad["repoKey"] = json!("abc");
    rejected::<OpenProjectResult>(&bad, "odd repoKey");
    let mut bad = open_result.clone();
    bad["repoKey"] = json!("zz");
    rejected::<OpenProjectResult>(&bad, "non-hex repoKey");
    let mut bad = open_result.clone();
    bad["repoKey"] = json!("a".repeat(8193));
    rejected::<OpenProjectResult>(&bad, "repoKey over 8192 bytes");
    let mut good = open_result.clone();
    good["repoKey"] = json!("a".repeat(8192));
    roundtrip::<OpenProjectResult>(&good);
    let mut bad = open_result.clone();
    bad["repo"]["displayName"] = json!("n".repeat(4097));
    rejected::<OpenProjectResult>(&bad, "repo displayName over 4096 bytes");

    let cancel_result = f["cancelResults"][0].clone();
    let mut bad = cancel_result.clone();
    bad["unexpected"] = json!(1);
    rejected::<CancelProjectScanResult>(&bad, "unknown cancel result field");
    let mut bad = cancel_result.clone();
    bad.as_object_mut().unwrap().remove("cancelled");
    rejected::<CancelProjectScanResult>(&bad, "missing cancelled");
    let mut bad = cancel_result.clone();
    bad["cancelled"] = json!(1);
    rejected::<CancelProjectScanResult>(&bad, "non-bool cancelled");
}

#[test]
fn scan_states_are_exact() {
    let f = fixtures();
    let mut base = f["snapshots"][0].clone();
    base["tree"] = Value::Null;

    let valid = [
        ("unscanned", Value::Null, Value::Null),
        ("scanning", json!(3), Value::Null),
        ("complete", json!(0), Value::Null),
        ("partial", json!(16), json!("timeLimit")),
        ("failed", json!(3), json!("rootUnavailable")),
        ("cancelled", json!(3), json!("cancelled")),
    ];
    for (state, depth, reason) in valid {
        let mut sample = base.clone();
        sample["list"]["projects"][0]["scan"]["state"] = json!(state);
        sample["list"]["projects"][0]["scan"]["maxDepth"] = depth;
        sample["list"]["projects"][0]["scan"]["reason"] = reason;
        roundtrip::<ProjectSnapshot>(&sample);
    }

    let invalid = [
        ("unscanned", json!(3), Value::Null),
        ("unscanned", Value::Null, json!("timeLimit")),
        ("scanning", Value::Null, Value::Null),
        ("scanning", json!(3), json!("timeLimit")),
        ("complete", Value::Null, Value::Null),
        ("complete", json!(3), json!("rootUnavailable")),
        ("partial", Value::Null, json!("timeLimit")),
        ("partial", json!(3), Value::Null),
        ("partial", json!(3), json!("cancelled")),
        ("failed", json!(3), Value::Null),
        ("failed", json!(3), json!("cancelled")),
        ("cancelled", json!(3), Value::Null),
        ("cancelled", json!(3), json!("timeLimit")),
        ("complete", json!(17), Value::Null),
    ];
    for (state, depth, reason) in invalid {
        let mut sample = base.clone();
        sample["list"]["projects"][0]["scan"]["state"] = json!(state);
        sample["list"]["projects"][0]["scan"]["maxDepth"] = depth;
        sample["list"]["projects"][0]["scan"]["reason"] = reason;
        rejected::<ProjectSnapshot>(&sample, &format!("invalid scan state {state}"));
    }
    let mut sample = base.clone();
    sample["list"]["projects"][0]["scan"]["maxDepth"] = json!(-1);
    rejected::<ProjectSnapshot>(&sample, "negative maxDepth");
    sample["list"]["projects"][0]["scan"]["maxDepth"] = json!("3");
    rejected::<ProjectSnapshot>(&sample, "string maxDepth");
    sample["list"]["projects"][0]["scan"]["maxDepth"] = json!(3);
    sample["list"]["projects"][0]["scan"]["cachedCount"] = json!(1001u64);
    rejected::<ProjectSnapshot>(&sample, "cachedCount over 1000");
}

#[test]
fn blocked_fixture_is_zero_leaf() {
    let f = fixtures();
    let blocked = &f["snapshots"][2];
    assert_eq!(blocked["list"]["projects"][0]["status"], json!("blocked"));
    assert_eq!(blocked["list"]["projects"][0]["scan"]["cachedCount"], json!(0));
    assert!(
        blocked["tree"]["repositories"].as_array().unwrap().is_empty(),
        "blocked parent must not retain leaves"
    );
    roundtrip::<ProjectSnapshot>(blocked);

    // A partial scan may retain its previous cache while the parent stays available.
    let partial = &f["snapshots"][3];
    assert_eq!(partial["list"]["projects"][0]["scan"]["state"], json!("partial"));
    assert_eq!(partial["list"]["projects"][0]["scan"]["cachedCount"], json!(1));
    assert_eq!(partial["tree"]["repositories"].as_array().unwrap().len(), 1);
    roundtrip::<ProjectSnapshot>(partial);
}

#[test]
fn blocked_parent_requires_zero_cache_and_cannot_be_active() {
    let f = fixtures();

    // Blocked with a retained cache is not a legal DTO, active or not.
    let mut blocked_with_leaves = f["snapshots"][0].clone();
    blocked_with_leaves["list"]["projects"][0]["status"] = json!("blocked");
    blocked_with_leaves["list"]["activeRepoId"] = Value::Null;
    blocked_with_leaves["list"]["activeRepoKey"] = Value::Null;
    blocked_with_leaves["list"]["activeProjectIds"] = json!([]);
    rejected::<ProjectSnapshot>(&blocked_with_leaves, "blocked project with cached leaves");

    let mut blocked_active = f["snapshots"][0].clone();
    blocked_active["list"]["projects"][0]["status"] = json!("blocked");
    rejected::<ProjectSnapshot>(&blocked_active, "blocked project in active list");

    // An active parent must have at least one cached repository.
    let mut active_without_cache = f["snapshots"][1].clone();
    active_without_cache["list"]["projects"][0]["status"] = json!("available");
    active_without_cache["list"]["projects"][0]["scan"] =
        json!({"generation": 2, "state": "complete", "maxDepth": 3, "cachedCount": 0, "reason": null});
    active_without_cache["list"]["activeRepoId"] = json!("repo_2");
    active_without_cache["list"]["activeRepoKey"] = json!("aa");
    active_without_cache["list"]["activeProjectIds"] = json!(["proj_2"]);
    rejected::<ProjectSnapshot>(&active_without_cache, "active project without a cached repository");

    let list: ProjectList = serde_json::from_value(f["snapshots"][0]["list"].clone()).unwrap();
    let mut encoded_blocked = list.clone();
    encoded_blocked.projects[0].status = ProjectStatus::Blocked;
    assert!(
        serde_json::to_value(&encoded_blocked).is_err(),
        "encoded blocked project with cached leaves"
    );
    let mut encoded_active = list;
    encoded_active.projects[0].scan = complete_scan(0);
    assert!(
        serde_json::to_value(&encoded_active).is_err(),
        "encoded active project without a cached repository"
    );
}

#[test]
fn active_tree_association_is_bidirectional() {
    let f = fixtures();

    // A list without a tree cannot prove that the active project has no leaf
    // matching the active key; the DTO must not guess unreturned tree content.
    let mut without_tree = f["snapshots"][0].clone();
    without_tree["tree"] = Value::Null;
    roundtrip::<ProjectSnapshot>(&without_tree);

    // The active parent is absent from activeProjectIds although the returned
    // tree contains an unhidden leaf for the active key.
    let mut unlisted = f["snapshots"][0].clone();
    unlisted["list"]["activeProjectIds"] = json!([]);
    rejected::<ProjectSnapshot>(&unlisted, "active tree missing from activeProjectIds");

    let mut encoded: ProjectSnapshot = serde_json::from_value(f["snapshots"][0].clone()).unwrap();
    encoded.list.active_project_ids.clear();
    assert!(
        serde_json::to_value(&encoded).is_err(),
        "encoded active tree missing from activeProjectIds"
    );
}

#[test]
fn project_tree_revision_is_bounded_for_every_parent() {
    let f = fixtures();

    let mut null_tree = f["snapshots"][0].clone();
    null_tree["tree"] = Value::Null;
    null_tree["list"]["projects"][0]["treeRevision"] = json!(8);
    rejected::<ProjectSnapshot>(&null_tree, "future parent tree revision with null tree");

    let mut other_tree = f["snapshots"][0].clone();
    let mut extra = f["snapshots"][1]["list"]["projects"][0].clone();
    extra["projectId"] = json!("proj_extra");
    extra["treeRevision"] = json!(8);
    other_tree["list"]["projects"].as_array_mut().unwrap().push(extra);
    rejected::<ProjectSnapshot>(&other_tree, "future tree revision on a parent without its tree");

    let mut encoded: ProjectSnapshot = serde_json::from_value(f["snapshots"][0].clone()).unwrap();
    encoded.list.projects[0].tree_revision = 8;
    assert!(
        serde_json::to_value(&encoded).is_err(),
        "encoded future parent tree revision"
    );
}

#[test]
fn added_project_result_requires_a_matching_tree() {
    let f = fixtures();
    let add = f["addResults"][1].clone();

    let mut null_tree = add.clone();
    null_tree["snapshot"]["tree"] = Value::Null;
    rejected::<AddProjectResult>(&null_tree, "added result without a tree");

    let mut mismatch = add.clone();
    mismatch["projectId"] = json!("proj_x");
    rejected::<AddProjectResult>(&mismatch, "added outer project does not match tree");

    let mut unknown = add.clone();
    unknown["projectId"] = json!("proj_x");
    unknown["snapshot"]["tree"]["projectId"] = json!("proj_x");
    rejected::<AddProjectResult>(&unknown, "added tree project absent from list");

    let snapshot: ProjectSnapshot = serde_json::from_value(f["snapshots"][0].clone()).unwrap();
    let valid = AddProjectResult::Added {
        project_id: "proj_1".into(),
        existing: false,
        snapshot: snapshot.clone(),
    };
    assert!(serde_json::to_value(&valid).is_ok(), "valid added result must encode");

    let mut no_tree = snapshot.clone();
    no_tree.tree = None;
    let bad = AddProjectResult::Added { project_id: "proj_1".into(), existing: false, snapshot: no_tree };
    assert!(serde_json::to_value(&bad).is_err(), "encoded added result without a tree");

    let bad = AddProjectResult::Added {
        project_id: "proj_x".into(),
        existing: false,
        snapshot: snapshot.clone(),
    };
    assert!(serde_json::to_value(&bad).is_err(), "encoded added result with mismatched project");

    let mut unknown_tree = snapshot;
    unknown_tree.tree.as_mut().unwrap().project_id = "proj_x".into();
    let bad = AddProjectResult::Added {
        project_id: "proj_x".into(),
        existing: false,
        snapshot: unknown_tree,
    };
    assert!(serde_json::to_value(&bad).is_err(), "encoded added tree absent from list");
}

#[test]
fn tree_state_changes_are_exact() {
    let f = fixtures();
    for sample in f["requests"]["updateProjectTreeState"].as_array().unwrap() {
        roundtrip::<TreeStateChange>(&sample["change"]);
    }

    for change in [
        json!({"kind":"alias","alias":"a".repeat(255)}),
        json!({"kind":"alias","alias":null}),
        json!({"kind":"expanded","expanded":false}),
        json!({"kind":"hidden","repositoryId":"repo_2","hidden":false}),
    ] {
        roundtrip::<TreeStateChange>(&change);
    }
    for (change, what) in [
        (json!({"kind":"alias","alias":""}), "empty alias"),
        (json!({"kind":"alias","alias":"a".repeat(256)}), "alias over 255 bytes"),
        (json!({"kind":"alias","alias":"line\nbreak"}), "alias control char"),
        (json!({"kind":"alias"}), "missing alias"),
        (json!({"kind":"alias","alias":1}), "scalar alias"),
        (json!({"kind":"expanded"}), "missing expanded"),
        (json!({"kind":"expanded","expanded":"true"}), "string expanded"),
        (json!({"kind":"hidden","hidden":true}), "missing repositoryId"),
        (json!({"kind":"hidden","repositoryId":"repo_2"}), "missing hidden"),
        (json!({"kind":"hidden","repositoryId":"bad/id","hidden":true}), "bad repositoryId"),
        (json!({"kind":"alias","alias":null,"expanded":true}), "alias with expanded field"),
        (json!({"kind":"expanded","expanded":true,"alias":null}), "expanded with alias field"),
        (json!({"kind":"hidden","repositoryId":"repo_2","hidden":true,"expanded":false}), "hidden cross field"),
        (json!({"kind":"Alias","alias":null}), "wrong kind case"),
        (json!({"kind":"unknown"}), "unknown kind"),
        (json!("alias"), "scalar change"),
        (json!([]), "array change"),
    ] {
        rejected::<TreeStateChange>(&change, what);
    }
    let raw = r#"{"kind":"alias","alias":null,"alias":null}"#;
    assert!(serde_json::from_str::<TreeStateChange>(raw).is_err(), "accepted duplicate alias");
}

fn reorder(project_id: Value, order: Vec<String>) -> Value {
    json!({"requestId":"req_reorder","projectId":project_id,"order":order})
}

fn ids(prefix: &str, count: usize) -> Vec<String> {
    (0..count).map(|index| format!("{prefix}{index}")).collect()
}

#[test]
fn reorder_is_two_level_and_bounded() {
    roundtrip::<ReorderProjectsRequest>(&reorder(Value::Null, ids("p", 200)));
    rejected::<ReorderProjectsRequest>(&reorder(Value::Null, ids("p", 201)), "201 parent IDs");
    roundtrip::<ReorderProjectsRequest>(&reorder(json!("proj_1"), ids("r", 1000)));
    rejected::<ReorderProjectsRequest>(&reorder(json!("proj_1"), ids("r", 1001)), "1001 leaf IDs");
    roundtrip::<ReorderProjectsRequest>(&reorder(json!("proj_1"), ids("r", 201)));
    rejected::<ReorderProjectsRequest>(&reorder(Value::Null, ids("p", 1000)), "parent list over 200");
    rejected::<ReorderProjectsRequest>(&reorder(Value::Null, vec!["p0".into(), "p0".into()]), "duplicate parent ID");
    rejected::<ReorderProjectsRequest>(&reorder(json!("proj_1"), vec!["r0".into(), "r0".into()]), "duplicate leaf ID");
    rejected::<ReorderProjectsRequest>(&reorder(Value::Null, vec!["bad/id".into()]), "invalid parent ID");
    roundtrip::<ReorderProjectsRequest>(&reorder(Value::Null, vec![]));
    roundtrip::<ReorderProjectsRequest>(&reorder(json!("proj_1"), vec![]));
    rejected::<ReorderProjectsRequest>(&json!({"requestId":"req","order":[]}), "missing reorder projectId");
}

fn unscanned() -> ScanInfo {
    ScanInfo { generation: 1, state: ScanState::Unscanned, max_depth: None, cached_count: 0, reason: None }
}

fn project(id: &str, scan: ScanInfo, tree_revision: u64) -> ProjectInfo {
    ProjectInfo {
        project_id: id.into(),
        display_name: "p".into(),
        display_path: format!("/fixture/{id}"),
        path_encoding: PathEncoding::Utf8,
        alias: None,
        expanded: true,
        status: ProjectStatus::Available,
        tree_revision,
        scan,
    }
}

fn empty_list(revision: u64) -> ProjectList {
    ProjectList {
        revision,
        projects: vec![],
        active_repo_id: None,
        active_repo_key: None,
        active_project_ids: vec![],
        last_drop: None,
        migration: MigrationReport { source: MigrationSource::None, entries: vec![] },
        warnings: vec![],
    }
}

fn node(index: usize) -> RepositoryNode {
    RepositoryNode {
        repository_id: format!("repo_{index}"),
        repo_key: RepoKey::new(&format!("{:04x}", index)).unwrap(),
        display_name: format!("repo{index}"),
        display_path: format!("/fixture/repo{index}"),
        relative_path: format!("repo{index}"),
        path_encoding: PathEncoding::Utf8,
        is_project_root: false,
        hidden: false,
    }
}

fn complete_scan(cached: u64) -> ScanInfo {
    ScanInfo { generation: 1, state: ScanState::Complete, max_depth: Some(3), cached_count: cached, reason: None }
}

#[test]
fn tree_joint_byte_limits() {
    // 200 parents, 1000 leaves, not merely array lengths.
    let mut list = empty_list(1);
    list.projects = (0..200).map(|index| project(&format!("proj_{index}"), unscanned(), 1)).collect();
    assert!(serde_json::to_value(&list).is_ok());
    list.projects.push(project("proj_200", unscanned(), 1));
    assert!(serde_json::to_value(&list).is_err(), "accepted 201 projects");

    let tree = ProjectTree {
        project_id: "proj_0".into(),
        revision: 1,
        generation: 1,
        repositories: (0..1000).map(node).collect(),
        warnings: vec![],
    };
    assert!(serde_json::to_value(&tree).is_ok());
    let mut over = tree.clone();
    over.repositories.push(node(1000));
    assert!(serde_json::to_value(&over).is_err(), "accepted 1001 leaves");

    let mut list = empty_list(1);
    list.projects = vec![project("proj_0", complete_scan(1000), 1)];
    let snapshot = ProjectSnapshot { list, tree: Some(tree) };
    assert!(serde_json::to_value(&snapshot).is_ok(), "1000 leaves must fit");

    // Escaped display text pushes ProjectList past 8 MiB.
    let escaped = "\\".repeat(16_384);
    let mut oversized = empty_list(1);
    oversized.projects = (0..200)
        .map(|index| {
            let mut project = project(&format!("proj_{index}"), unscanned(), 1);
            project.display_name = "n".repeat(4096);
            project.display_path = escaped.clone();
            project.path_encoding = PathEncoding::EscapedBytes;
            project.alias = Some("a".repeat(255));
            project
        })
        .collect();
    oversized.migration = MigrationReport {
        source: MigrationSource::ProjectsV1,
        entries: (0..200)
            .map(|_| MigrationEntry {
                display_path: escaped.clone(),
                path_encoding: PathEncoding::EscapedBytes,
                outcome: MigrationOutcome::Imported,
                reason: None,
            })
            .collect(),
    };
    assert!(serde_json::to_value(&oversized).is_err(), "accepted ProjectList over 8 MiB");

    // Long repoKeys make a ProjectTree exceed 16 MiB even with valid field bounds.
    let mut big_tree = ProjectTree {
        project_id: "proj_0".into(),
        revision: 1,
        generation: 1,
        repositories: vec![],
        warnings: vec![],
    };
    big_tree.repositories = (0..1000)
        .map(|index| {
            let mut node = node(index);
            node.repo_key = RepoKey::new(&format!("{:0>8192x}", index)).unwrap();
            node.display_name = "n".repeat(4096);
            node.display_path = "p".repeat(8192);
            node
        })
        .collect();
    // Long repoKeys and display fields together push the tree past 16 MiB.
    assert!(serde_json::to_value(&big_tree).is_err(), "accepted ProjectTree over 16 MiB");

    // 32 MiB joint snapshot guard: both children remain under their own limits.
    let mut list = empty_list(1);
    list.projects = vec![project("proj_0", complete_scan(1000), 1)];
    let mut near = ProjectTree {
        project_id: "proj_0".into(),
        revision: 1,
        generation: 1,
        repositories: (0..1000)
            .map(|index| {
                let mut node = node(index);
                node.repo_key = RepoKey::new(&format!("{:0>8192x}", index)).unwrap();
                node.display_name = "n".repeat(4096);
                node
            })
            .collect(),
        warnings: vec![],
    };
    near.repositories[0].display_name = "n".repeat(4096);
    let snapshot = ProjectSnapshot { list, tree: Some(near) };
    let value = serde_json::to_value(&snapshot).expect("near-limit snapshot must fit");
    assert!(serde_json::to_vec(&value).unwrap().len() < 32 * 1024 * 1024);

    // Migration report is capped at 200 with exact outcome/reason pairing.
    let mut list = empty_list(1);
    list.migration = MigrationReport {
        source: MigrationSource::ProjectsV1,
        entries: (0..200)
            .map(|index| MigrationEntry {
                display_path: format!("/fixture/m{index}"),
                path_encoding: PathEncoding::Utf8,
                outcome: MigrationOutcome::Imported,
                reason: None,
            })
            .collect(),
    };
    assert!(serde_json::to_value(&list).is_ok());
    list.migration.entries.push(MigrationEntry {
        display_path: "/fixture/m200".into(),
        path_encoding: PathEncoding::Utf8,
        outcome: MigrationOutcome::Imported,
        reason: None,
    });
    assert!(serde_json::to_value(&list).is_err(), "accepted 201 migration entries");
    for (outcome, reason, ok) in [
        (MigrationOutcome::Imported, None, true),
        (MigrationOutcome::Imported, Some(MigrationReason::LinkedWorktree), false),
        (MigrationOutcome::SkippedLinked, Some(MigrationReason::LinkedWorktree), true),
        (MigrationOutcome::SkippedLinked, None, false),
        (MigrationOutcome::RetainedUnavailable, Some(MigrationReason::Missing), true),
        (MigrationOutcome::RetainedUnavailable, Some(MigrationReason::PermissionDenied), true),
        (MigrationOutcome::RetainedUnavailable, Some(MigrationReason::Unverified), true),
        (MigrationOutcome::RetainedUnavailable, Some(MigrationReason::LinkedWorktree), false),
        (MigrationOutcome::RetainedUnavailable, None, false),
    ] {
        let mut list = empty_list(1);
        list.migration = MigrationReport {
            source: MigrationSource::ProjectsV1,
            entries: vec![MigrationEntry {
                display_path: "/fixture/m".into(),
                path_encoding: PathEncoding::Utf8,
                outcome,
                reason,
            }],
        };
        if ok {
            assert!(serde_json::to_value(&list).is_ok(), "valid migration pairing rejected");
        } else {
            assert!(serde_json::to_value(&list).is_err(), "accepted migration pairing");
        }
    }
    let mut list = empty_list(1);
    list.migration = MigrationReport {
        source: MigrationSource::None,
        entries: vec![MigrationEntry {
            display_path: "/fixture/m".into(),
            path_encoding: PathEncoding::Utf8,
            outcome: MigrationOutcome::Imported,
            reason: None,
        }],
    };
    assert!(serde_json::to_value(&list).is_err(), "source none with entries");

    // Summary counts, historical IDs, revision watermark.
    let mut list = empty_list(10);
    list.last_drop = Some(TreeDropSummary {
        drop_id: 1,
        revision: 10,
        added: 20,
        existing: 0,
        rejected: 5,
        expanded_project_ids: vec!["gone_1".into()],
    });
    assert!(serde_json::to_value(&list).is_ok(), "historical summary ID must stay legal");
    list.last_drop.as_mut().unwrap().added = 21;
    assert!(serde_json::to_value(&list).is_err(), "21 added");
    list.last_drop.as_mut().unwrap().added = 20;
    list.last_drop.as_mut().unwrap().existing = 1;
    assert!(serde_json::to_value(&list).is_err(), "21 successes");
    list.last_drop.as_mut().unwrap().existing = 0;
    list.last_drop.as_mut().unwrap().rejected = 9_007_199_254_740_991u64;
    assert!(serde_json::to_value(&list).is_err(), "unsafe summary total");
    list.last_drop.as_mut().unwrap().rejected = 0;
    list.last_drop.as_mut().unwrap().expanded_project_ids = vec!["gone_1".into(), "gone_1".into()];
    assert!(serde_json::to_value(&list).is_err(), "duplicate expanded ID");
    list.last_drop.as_mut().unwrap().expanded_project_ids = vec!["bad/id".into()];
    assert!(serde_json::to_value(&list).is_err(), "invalid expanded ID");
    list.last_drop.as_mut().unwrap().expanded_project_ids = vec![];
    list.last_drop.as_mut().unwrap().revision = 11;
    assert!(serde_json::to_value(&list).is_err(), "future summary revision");

    // Active association and tree generation.
    let full = fixtures()["snapshots"][0].clone();
    let mut bad = full.clone();
    bad["list"]["activeRepoId"] = Value::Null;
    rejected::<ProjectSnapshot>(&bad, "active repoKey without repoId");
    let mut bad = full.clone();
    bad["list"]["activeRepoKey"] = Value::Null;
    rejected::<ProjectSnapshot>(&bad, "active repoId without repoKey");
    let mut bad = full.clone();
    bad["list"]["activeProjectIds"] = json!(["proj_1", "proj_1"]);
    rejected::<ProjectSnapshot>(&bad, "duplicate active project");
    let mut bad = full.clone();
    bad["list"]["activeProjectIds"] = json!(["proj_x"]);
    rejected::<ProjectSnapshot>(&bad, "unknown active project");
    let mut good = full.clone();
    good["list"]["activeRepoId"] = Value::Null;
    good["list"]["activeRepoKey"] = Value::Null;
    good["list"]["activeProjectIds"] = json!([]);
    roundtrip::<ProjectSnapshot>(&good);
    let mut bad = full.clone();
    bad["tree"]["repositories"][0]["hidden"] = json!(true);
    rejected::<ProjectSnapshot>(&bad, "hidden active repository");
    let mut bad = full.clone();
    bad["tree"]["repositories"][0]["repoKey"] = json!("aa");
    rejected::<ProjectSnapshot>(&bad, "active repoKey absent from active tree");

    let mut bad = full.clone();
    bad["tree"]["projectId"] = json!("proj_x");
    rejected::<ProjectSnapshot>(&bad, "tree for unknown project");
    let mut bad = full.clone();
    bad["tree"]["revision"] = json!(8);
    rejected::<ProjectSnapshot>(&bad, "tree revision does not match parent");
    let mut bad = full.clone();
    bad["list"]["projects"][0]["treeRevision"] = json!(8);
    bad["tree"]["revision"] = json!(8);
    rejected::<ProjectSnapshot>(&bad, "tree revision over list revision");
    let mut bad = full.clone();
    bad["tree"]["generation"] = json!(5);
    rejected::<ProjectSnapshot>(&bad, "tree generation mismatch");
    let mut bad = full.clone();
    bad["list"]["projects"][0]["scan"]["cachedCount"] = json!(1);
    rejected::<ProjectSnapshot>(&bad, "cachedCount mismatch");

    let mut multi = empty_list(3);
    multi.projects = vec![project("proj_a", complete_scan(1), 1), project("proj_b", complete_scan(1), 1)];
    multi.active_repo_id = Some("repo_1".into());
    multi.active_repo_key = Some(RepoKey::new("aa").unwrap());
    multi.active_project_ids = vec!["proj_b".into(), "proj_a".into()];
    assert!(serde_json::to_value(&multi).is_err(), "active projects out of order");
    multi.active_project_ids = vec!["proj_a".into(), "proj_b".into()];
    assert!(serde_json::to_value(&multi).is_ok(), "ordered active projects");

    // Warnings stay bounded.
    let mut list = empty_list(1);
    list.warnings = (0..33).map(|_| Warning { code: "w".into(), message: "m".into() }).collect();
    assert!(serde_json::to_value(&list).is_err(), "33 warnings");
    list.warnings = vec![Warning { code: "w".into(), message: "m".repeat(4097) }];
    assert!(serde_json::to_value(&list).is_err(), "warning over 4096 bytes");

    let mut open = fixtures()["openResults"][0].clone();
    open["repo"] = serde_json::to_value(RepoInfo {
        repo_id: "session_1".into(),
        display_name: "n".repeat(4097),
        display_path: "/fixture/project".into(),
        object_format: ObjectFormat::Sha1,
    })
    .unwrap();
    rejected::<OpenProjectResult>(&open, "repo displayName over 4096 bytes");
}

mod common;

use common::{git_binary, graph_options, load_graph, TestRepo, TestService};
use treering_core::exec::UserEnv;
use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::types::*;

struct Opened { service: TestService, repo: RepoInfo, _home: TestRepo }
impl Opened {
    fn load(&self, selection: GraphSelection, options: GraphOptions, count: usize) -> GraphResult {
        load_graph(&self.service, &self.repo.repo_id, selection, options, count)
    }
    fn more(&self, query_id: &str, count: usize) -> GraphResult {
        self.service.load_graph(LoadGraphRequest::More {
            request_id: "m".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(), count,
        }).unwrap()
    }
}
fn open(t: &TestRepo) -> Opened {
    let home = TestRepo::empty();
    let global_config = home.root.join("gitconfig");
    std::fs::write(&global_config, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
    let service = TestService::new(Runner::new(), DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] });
    service.set_user_env(UserEnv::for_test(&home.root, &global_config, &git_binary()));
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    let repo = service.add_and_open(&t.root).unwrap();
    Opened { service, repo, _home: home }
}
fn head_name(t: &TestRepo) -> String { t.git(&["symbolic-ref", "--short", "HEAD"]) }
fn add_remote(t: &TestRepo) { t.git(&["remote", "add", "origin", "https://example.invalid/r.git"]); }
fn set_remote_branch(t: &TestRepo, name: &str, oid: &str) { t.git(&["update-ref", &format!("refs/remotes/origin/{name}"), oid]); }
fn find_ref<'a>(r: &'a GraphResult, name: &str, kind: RefType) -> &'a GraphRef {
    r.refs.iter().find(|v| v.name == name && v.r#type == kind).unwrap_or_else(|| panic!("missing ref {name}"))
}
fn find_commit<'a>(r: &'a GraphResult, oid: &str) -> Option<&'a GraphCommit> { r.commits.iter().find(|c| c.hash == oid) }
fn labels(node: &GraphCommit) -> Vec<&str> { node.labels.iter().map(|l| l.name.as_str()).collect() }
fn branch_ref_id(r: &GraphResult, name: &str, kind: RefType) -> String { find_ref(r, name, kind).ref_id.clone() }
fn dated_commit(t: &TestRepo, tree: &str, parents: &[&str], at: i64, message: &str) -> String {
    let mut body = format!("tree {tree}\n");
    for parent in parents { body.push_str(&format!("parent {parent}\n")); }
    body.push_str(&format!("author Fixture <fixture@example.invalid> {at} +0000\ncommitter Fixture <fixture@example.invalid> {at} +0000\n\n{message}\n"));
    t.plumbing(&["hash-object", "-w", "-t", "commit", "--stdin"], body.as_bytes())
}

#[test]
fn load_all_assembles_refs_labels_and_branch_options() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n"); let root = t.commit("root");
    t.write(b"b", b"tip\n"); let tip = t.commit("tip");
    t.git(&["tag", "-a", "v1", "-m", "annotated"]);
    add_remote(&t); set_remote_branch(&t, "dev", &tip);
    let branch = head_name(&t);
    let o = open(&t);
    let r = o.load(GraphSelection::All, graph_options(), 50);
    assert!(r.query_id.starts_with("graph_"));
    assert_eq!(find_ref(&r, &branch, RefType::Head).commit_oid.as_deref(), Some(tip.as_str()));
    let tag = find_ref(&r, "v1", RefType::Tag);
    assert!(tag.annotated);
    let tag_object = t.oid("refs/tags/v1");
    assert_eq!(tag.object_oid, tag_object, "the graph must expose the unpeeled tag object");
    assert_eq!(tag.commit_oid.as_deref(), Some(tip.as_str()), "commitOid stays the peeled commit");
    assert_ne!(tag.object_oid, tip, "an annotated tag object is not its peeled commit");
    assert_eq!(find_ref(&r, &branch, RefType::Head).object_oid, tip, "direct refs store their commit object");
    assert_eq!(find_ref(&r, "origin/dev", RefType::Remote).object_oid, tip, "remote refs store their commit object");
    assert_eq!(find_ref(&r, "origin/dev", RefType::Remote).remote.as_deref(), Some("origin"));
    assert!(r.branch_options.iter().any(|b| b.name == branch && b.r#type == BranchType::Head));
    assert!(r.branch_options.iter().any(|b| b.name == "origin/dev" && b.r#type == BranchType::Remote));
    let node = find_commit(&r, &tip).unwrap();
    for name in [branch.as_str(), "v1", "origin/dev"] { assert!(labels(node).contains(&name), "missing label {name}: {:?}", labels(node)); }
    assert!(node.labels.iter().find(|l| l.name == "v1").unwrap().annotated);
    assert!(r.commits.iter().any(|c| c.hash == root));
}

#[test]
fn remote_toggles_and_hidden_remotes() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n"); let root = t.commit("root");
    let main = head_name(&t);
    t.git(&["checkout", "-b", "dev"]); t.write(b"b", b"two\n"); let dev = t.commit("dev");
    t.git(&["checkout", &main]); t.git(&["branch", "-D", "dev"]);
    add_remote(&t); set_remote_branch(&t, "dev", &dev);
    let o = open(&t);
    let shown = o.load(GraphSelection::All, graph_options(), 50);
    assert!(find_commit(&shown, &dev).is_some());
    assert!(labels(find_commit(&shown, &dev).unwrap()).contains(&"origin/dev"));
    let mut hidden = graph_options(); hidden.show_remote_branches = false;
    let no_remote = o.load(GraphSelection::All, hidden, 50);
    assert!(find_commit(&no_remote, &dev).is_none());
    assert!(no_remote.commits.iter().flat_map(|c| &c.labels).all(|l| l.kind != RefType::Remote));
    assert_eq!(find_ref(&no_remote, "origin/dev", RefType::Remote).remote.as_deref(), Some("origin"));
    assert!(no_remote.commits.iter().any(|c| c.hash == root));
    let mut hidden = graph_options(); hidden.hidden_remotes = vec!["origin".into()];
    let by_name = o.load(GraphSelection::All, hidden, 50);
    assert!(find_commit(&by_name, &dev).is_none());
    assert!(by_name.commits.iter().flat_map(|c| &c.labels).all(|l| l.kind != RefType::Remote));
    assert_eq!(find_ref(&by_name, "origin/dev", RefType::Remote).remote.as_deref(), Some("origin"));
}

#[test]
fn remote_head_label_toggle() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let tip = t.commit("one");
    add_remote(&t); set_remote_branch(&t, "main", &tip);
    t.git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    let o = open(&t);
    let shown = o.load(GraphSelection::All, graph_options(), 50);
    let node = find_commit(&shown, &tip).unwrap();
    assert!(labels(node).contains(&"origin/HEAD"));
    let main_id = branch_ref_id(&shown, "origin/main", RefType::Remote);
    assert_eq!(find_ref(&shown, "origin/HEAD", RefType::Remote).symbolic_target.as_deref(), Some(main_id.as_str()));
    let mut off = graph_options(); off.show_remote_heads = false;
    let hidden = o.load(GraphSelection::All, off, 50);
    let node = find_commit(&hidden, &tip).unwrap();
    assert!(!labels(node).contains(&"origin/HEAD"));
    assert!(labels(node).contains(&"origin/main"));
    assert!(hidden.refs.iter().any(|r| r.name == "origin/HEAD"));
}

#[test]
fn remote_head_respects_remote_branch_visibility() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let tip = t.commit("one");
    add_remote(&t); set_remote_branch(&t, "main", &tip);
    t.git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    let o = open(&t);
    let all = o.load(GraphSelection::All, graph_options(), 50);
    let node = find_commit(&all, &tip).unwrap();
    assert!(labels(node).contains(&"origin/main"));
    assert!(labels(node).contains(&"origin/HEAD"));
    let mut off_branches = graph_options(); off_branches.show_remote_branches = false;
    let off = o.load(GraphSelection::All, off_branches, 50);
    assert!(off.commits.iter().flat_map(|c| &c.labels).all(|l| l.kind != RefType::Remote));
    assert!(off.refs.iter().any(|r| r.name == "origin/main" && r.r#type == RefType::Remote));
    assert!(find_ref(&off, "origin/HEAD", RefType::Remote).symbolic_target.is_some());
    let mut hidden = graph_options(); hidden.hidden_remotes = vec!["origin".into()];
    let hidden = o.load(GraphSelection::All, hidden, 50);
    assert!(hidden.commits.iter().flat_map(|c| &c.labels).all(|l| l.kind != RefType::Remote));
    assert!(hidden.refs.iter().any(|r| r.name == "origin/main" && r.r#type == RefType::Remote));
    assert!(find_ref(&hidden, "origin/HEAD", RefType::Remote).symbolic_target.is_some());
}

#[test]
fn tag_toggles() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n"); t.commit("root");
    let main = head_name(&t);
    t.git(&["checkout", "-b", "temp"]); t.write(b"t", b"tagged\n"); let tagged = t.commit("tagged");
    t.git(&["tag", "-a", "v1", "-m", "annotated"]);
    t.git(&["checkout", &main]); t.git(&["branch", "-D", "temp"]);
    let o = open(&t);
    let shown = o.load(GraphSelection::All, graph_options(), 50);
    let node = find_commit(&shown, &tagged).unwrap();
    let tag = node.labels.iter().find(|l| l.name == "v1").unwrap();
    assert!(tag.annotated);
    let mut no_tag_only = graph_options(); no_tag_only.show_commits_only_referenced_by_tags = false;
    assert!(find_commit(&o.load(GraphSelection::All, no_tag_only, 50), &tagged).is_none());
    let mut no_tags = graph_options(); no_tags.show_tags = false;
    let hidden = o.load(GraphSelection::All, no_tags, 50);
    assert!(find_commit(&hidden, &tagged).is_none());
    assert!(hidden.commits.iter().flat_map(|c| &c.labels).all(|l| l.kind != RefType::Tag));
    assert!(hidden.refs.iter().any(|r| r.name == "v1" && r.r#type == RefType::Tag));
}

#[test]
fn selection_head_detached_and_unborn() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let first = t.commit("one");
    t.write(b"b", b"two\n"); let second = t.commit("two");
    t.write(b"c", b"three\n"); let third = t.commit("three");
    t.git(&["checkout", "--detach", &second]);
    let o = open(&t);
    let detached = o.load(GraphSelection::Head, graph_options(), 50);
    assert!(detached.commits.iter().any(|c| c.hash == first));
    assert!(detached.commits.iter().any(|c| c.hash == second));
    assert!(!detached.commits.iter().any(|c| c.hash == third));
    t.git(&["switch", "--orphan", "orphan"]);
    let unborn = o.load(GraphSelection::Head, graph_options(), 50);
    assert!(unborn.commits.is_empty());
    assert_eq!(unborn.state, HistoryState::EmptySelection);
}

#[test]
fn selection_branches_ref_ids_names_globs() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n"); let root = t.commit("root");
    let main = head_name(&t);
    t.git(&["branch", "feature/x", &root]);
    t.git(&["checkout", "-b", "dev"]); t.write(b"d", b"dev\n"); let dev = t.commit("dev");
    t.git(&["checkout", &main]); t.git(&["branch", "-D", "dev"]);
    add_remote(&t); set_remote_branch(&t, "dev", &dev);
    let o = open(&t);
    let names = vec![main.clone(), "origin/dev".into(), "missing".into()];
    let globs = vec!["heads/feature/*".into()];
    let r = o.load(GraphSelection::Branches { ref_ids: vec![], names: names.clone(), globs: globs.clone() }, graph_options(), 50);
    match &r.selection {
        EffectiveSelection::Branches { ref_ids, globs: echoed } => {
            assert_eq!(echoed, &globs);
            assert_eq!(ref_ids.len(), 2);
            assert!(ref_ids.contains(&branch_ref_id(&r, &main, RefType::Head)));
            assert!(ref_ids.contains(&branch_ref_id(&r, "origin/dev", RefType::Remote)));
        },
        other => panic!("unexpected selection {other:?}"),
    }
    assert!(r.warnings.iter().any(|w| w.code == "unknownBranch" && w.message.contains("missing")));
    assert!(r.commits.iter().any(|c| c.hash == root));
}

#[test]
fn ref_ids_from_previous_query_resolve_by_name() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let tip = t.commit("one");
    let main = head_name(&t);
    let o = open(&t);
    let first = o.load(GraphSelection::All, graph_options(), 50);
    let old_id = branch_ref_id(&first, &main, RefType::Head);
    let second = o.load(GraphSelection::Branches { ref_ids: vec![old_id.clone()], names: vec![], globs: vec![] }, graph_options(), 50);
    let new_id = branch_ref_id(&second, &main, RefType::Head);
    assert_ne!(old_id, new_id);
    assert_eq!(find_ref(&second, &main, RefType::Head).commit_oid.as_deref(), Some(tip.as_str()));
    match &second.selection {
        EffectiveSelection::Branches { ref_ids, .. } => assert_eq!(ref_ids, &vec![new_id]),
        other => panic!("unexpected selection {other:?}"),
    }
}

#[test]
fn stash_nodes_inserted_before_base_newest_first() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let base = t.commit("base");
    t.write(b"a", b"two\n"); t.git(&["stash", "push", "-m", "first"]);
    t.write(b"a", b"three\n"); t.git(&["stash", "push", "-m", "second"]);
    let o = open(&t);
    let r = o.load(GraphSelection::All, graph_options(), 50);
    let at = r.commits.iter().position(|c| c.hash == base).unwrap();
    assert!(at >= 2, "base must follow two stash nodes: {:?}", r.commits.iter().map(|c| c.hash.as_str()).collect::<Vec<_>>());
    let first = &r.commits[at - 2]; let second = &r.commits[at - 1];
    let first_stash = first.stash.as_ref().unwrap(); let second_stash = second.stash.as_ref().unwrap();
    assert_eq!(first_stash.selector, "refs/stash@{0}");
    assert_eq!(second_stash.selector, "refs/stash@{1}");
    assert_eq!(first.parents, vec![base.clone()]);
    assert_eq!(second.parents, vec![base.clone()]);
    assert!(first_stash.stash_id.starts_with("stash_"));
    assert_eq!(first.hash, t.oid("refs/stash@{0}"));
    assert_eq!(second.hash, t.oid("refs/stash@{1}"));
}

#[test]
fn stash_nodes_sorted_by_date_descending_stable() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let base = t.commit("base");
    let tree = t.oid("HEAD^{tree}");
    let index = dated_commit(&t, &tree, &[&base], 50, "index");
    let newer = dated_commit(&t, &tree, &[&base, &index], 200, "newer");
    let older = dated_commit(&t, &tree, &[&base, &index], 100, "older");
    let tie_a = dated_commit(&t, &tree, &[&base, &index], 50, "tie-a");
    let tie_b = dated_commit(&t, &tree, &[&base, &index], 50, "tie-b");
    for (message, oid) in [("newer", newer.as_str()), ("older", older.as_str()), ("tie-a", tie_a.as_str()), ("tie-b", tie_b.as_str())] {
        t.git(&["stash", "store", "-m", message, oid]);
    }
    let o = open(&t);
    let r = o.load(GraphSelection::All, graph_options(), 50);
    let at = r.commits.iter().position(|c| c.hash == base).unwrap();
    assert!(at >= 4, "base must follow four stash nodes");
    let nodes = &r.commits[at - 4..at];
    assert_eq!(nodes.iter().map(|c| c.date).collect::<Vec<_>>(), vec![200, 100, 50, 50]);
    let selectors = nodes.iter().map(|c| c.stash.as_ref().unwrap().selector.as_str()).collect::<Vec<_>>();
    assert_eq!(selectors, vec!["refs/stash@{3}", "refs/stash@{2}", "refs/stash@{0}", "refs/stash@{1}"]);
    for node in nodes {
        let stash = node.stash.as_ref().unwrap();
        assert_eq!(node.parents, vec![base.clone()]);
        assert_eq!(node.hash, t.oid(&stash.selector));
        assert_eq!(stash.base_oid, base);
        assert!(stash.stash_id.starts_with("stash_"));
    }
}

#[test]
fn stash_hidden_when_base_not_listed() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let base = t.commit("base");
    t.git(&["branch", "dev"]);
    t.write(b"b", b"two\n"); let tip = t.commit("second");
    t.write(b"a", b"changed\n"); t.git(&["stash", "push", "-m", "later"]);
    let o = open(&t);
    let r = o.load(GraphSelection::Branches { ref_ids: vec![], names: vec!["dev".into()], globs: vec![] }, graph_options(), 50);
    assert!(r.commits.iter().any(|c| c.hash == base));
    assert!(!r.commits.iter().any(|c| c.hash == tip));
    assert!(r.commits.iter().all(|c| c.stash.is_none()));
}

#[test]
fn stash_commit_in_list_is_annotated_only() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); t.commit("base");
    t.write(b"a", b"two\n"); t.git(&["stash", "push", "-m", "only"]);
    let stash = t.oid("refs/stash");
    let o = open(&t);
    let mut options = graph_options(); options.include_reflogs = true;
    let r = o.load(GraphSelection::All, options, 50);
    let matches = r.commits.iter().filter(|c| c.hash == stash).collect::<Vec<_>>();
    assert_eq!(matches.len(), 1, "stash commit must appear once");
    assert_eq!(matches[0].stash.as_ref().unwrap().selector, "refs/stash@{0}");
}

#[test]
fn uncommitted_node_conditions() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); t.commit("base");
    let o = open(&t);
    assert!(o.load(GraphSelection::All, graph_options(), 50).uncommitted.is_none());
    t.write(b"a", b"changed\n");
    let dirty = o.load(GraphSelection::All, graph_options(), 50);
    let summary = dirty.uncommitted.unwrap();
    assert_eq!(summary.parent_oid, t.oid("HEAD"));
    assert_eq!(summary.change_count, Some(1));
    let mut off = graph_options(); off.show_uncommitted = false;
    assert!(o.load(GraphSelection::All, off, 50).uncommitted.is_none());
    t.git(&["add", "--all"]); t.git(&["commit", "-m", "second"]);
    t.git(&["branch", "dev", "HEAD~1"]);
    t.write(b"a", b"changed again\n");
    let elsewhere = o.load(GraphSelection::Branches { ref_ids: vec![], names: vec!["dev".into()], globs: vec![] }, graph_options(), 50);
    assert!(elsewhere.uncommitted.is_none());
    t.git(&["reset", "--hard", "HEAD"]);
    t.write(b"u", b"untracked\n");
    let mut no_untracked = graph_options(); no_untracked.show_untracked = false;
    assert!(o.load(GraphSelection::All, no_untracked, 50).uncommitted.is_none());
}

#[test]
fn more_reuses_frozen_snapshot() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    for i in 0..6 { t.write(format!("f{i}").as_bytes(), b"line\n"); t.commit(&format!("commit {i}")); }
    let o = open(&t);
    let first = o.load(GraphSelection::All, graph_options(), 2);
    assert_eq!(first.commits.len(), 2);
    t.git(&["branch", "newbranch"]);
    let second = o.more(&first.query_id, 2);
    assert_eq!(second.query_id, first.query_id);
    assert_eq!(second.refs, first.refs);
    assert_eq!(second.commits.len(), 4);
    assert!(second.refs.iter().all(|r| r.name != "newbranch"));
}

#[test]
fn load_graph_leaves_history_query_alive() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let tip = t.commit("one");
    let o = open(&t);
    let history = o.service.history(LoadHistoryRequest::Initial {
        request_id: "h".into(), repo_id: o.repo.repo_id.clone(), filter_ref_id: None, show_remote_branches: true,
    }).unwrap();
    let graph = o.load(GraphSelection::All, graph_options(), 50);
    assert_eq!(find_commit(&graph, &tip).unwrap().hash, tip);
    let details = o.service.details(DetailsRequest {
        request_id: "d".into(), repo_id: o.repo.repo_id.clone(), query_id: history.query_id.clone(), commit_oid: tip,
    }).unwrap();
    assert!(details.details_id.starts_with("details_"));
}

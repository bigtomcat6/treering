mod common;

use common::TestRepo;
use treering_core::project_tree::{
    prepare_migration, read_legacy_v1, test_support, MigrationDisposition, ProjectState,
    ProjectTreeStore,
};
use treering_core::projects::StoreTicket;
use treering_core::types::{ErrorCode, RepoKey};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn root(bytes: &[u8]) -> PathBuf { PathBuf::from(OsString::from_vec(bytes.to_vec())) }
fn legacy_path(t: &TestRepo) -> PathBuf { t.root.join("private/projects.json") }
fn new_path(t: &TestRepo) -> PathBuf { t.root.join("private/project-tree.json") }

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn mode(path: &Path) -> u32 { fs::metadata(path).unwrap().permissions().mode() & 0o777 }
fn names(dir: &Path) -> Vec<OsString> {
    let mut names = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name()).collect::<Vec<_>>();
    names.sort();
    names
}

fn error<T>(result: Result<T, treering_core::types::AppError>, code: ErrorCode) -> treering_core::types::AppError {
    let error = match result { Ok(_) => panic!("expected {code:?}"), Err(error) => error };
    assert_eq!(error.code, code, "{}", error.message);
    error
}

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() }

fn legacy_document(roots: &[Vec<u8>]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "projects": roots.iter().map(|root| serde_json::json!({"root": hex(root)})).collect::<Vec<_>>()
    })).unwrap()
}

fn fresh_empty(t: &TestRepo) -> (ProjectTreeStore, PathBuf) {
    let old = legacy_path(t);
    let new = new_path(t);
    let candidate = prepare_migration(read_legacy_v1(&old).unwrap(), |_| panic!("no source")).unwrap();
    let store = ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()).unwrap();
    assert!(new.exists(), "commit must persist the new store");
    assert_eq!(mode(&new), 0o600);
    assert_eq!(mode(new.parent().unwrap()), 0o700);
    (store, new)
}

fn store_with_projects(t: &TestRepo, count: usize) -> (ProjectTreeStore, PathBuf) {
    let old = legacy_path(t);
    let new = new_path(t);
    let roots = (0..count).map(|index| format!("/p{index:03}").into_bytes()).collect::<Vec<_>>();
    write(&old, &legacy_document(&roots));
    let candidate = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    let store = ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()).unwrap();
    assert!(new.exists());
    assert_eq!(store.projects().len(), count);
    (store, new)
}

fn pref(project: &ProjectState) -> (Vec<u8>, Option<String>, bool, Vec<String>, Vec<String>, bool) {
    (
        project.root.as_os_str().as_bytes().to_vec(),
        project.alias.clone(),
        project.expanded,
        project.repository_order.iter().map(|key| key.as_str().to_owned()).collect(),
        project.hidden_repositories.iter().map(|key| key.as_str().to_owned()).collect(),
        project.retained_unavailable,
    )
}

fn prefs(store: &ProjectTreeStore) -> Vec<(Vec<u8>, Option<String>, bool, Vec<String>, Vec<String>, bool)> {
    store.projects().iter().map(pref).collect()
}

fn keys(count: usize) -> Vec<RepoKey> {
    (0..count).map(|index| RepoKey::new(&format!("{index:06x}")).unwrap()).collect()
}

fn long_keys(count: usize, length: usize) -> Vec<RepoKey> {
    assert!(length >= 4 && length % 2 == 0);
    (0..count).map(|index| {
        let suffix = format!("{index:04x}");
        RepoKey::new(&format!("{}{suffix}", "a".repeat(length - suffix.len()))).unwrap()
    }).collect()
}

fn tune_first(mut keys: Vec<RepoKey>, length: usize) -> Vec<RepoKey> {
    keys[0] = RepoKey::new(&format!("{:0width$x}", 0, width = length)).unwrap();
    keys
}

#[test]
fn browse_snapshot_retries_a_writer_rename_during_read() {
    let temp = TestRepo::empty();
    let (mut writer, path) = fresh_empty(&temp);
    let project = writer.add(temp.root.clone(), &StoreTicket::new()).unwrap().0;
    let mut writer = Some(writer);
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::AfterRead && let Some(mut writer) = writer.take() {
            std::thread::scope(|scope| scope.spawn(|| {
                writer.update_expanded(&project.project_id, false, &StoreTicket::new()).unwrap();
            }).join().unwrap());
        }
    });
    let browse = ProjectTreeStore::load_new_read_only(path).unwrap().unwrap();
    assert_eq!(browse.projects()[0].root, temp.root);
    assert!(!browse.projects()[0].expanded, "read the replacement, not the stale descriptor");
}

#[test]
fn browse_snapshot_reports_retryable_churn_and_recovers_when_writes_stop() {
    let temp = TestRepo::empty();
    let (mut writer, path) = fresh_empty(&temp);
    writer.add(temp.root.clone(), &StoreTicket::new()).unwrap();
    let replacement = path.with_extension("next");
    let hook = test_support::install(move |stage, path| {
        if stage == test_support::Stage::AfterRead {
            fs::copy(path, &replacement).unwrap();
            fs::rename(&replacement, path).unwrap();
        }
    });
    let failure = error(ProjectTreeStore::load_new_read_only(path.clone()), ErrorCode::StaleRequest);
    assert!(failure.retryable);
    drop(hook);
    assert_eq!(ProjectTreeStore::load_new_read_only(path).unwrap().unwrap().projects()[0].root, temp.root);
}

#[test]
fn browse_snapshot_does_not_retry_an_unsafe_replacement() {
    let temp = TestRepo::empty();
    let (_writer, path) = fresh_empty(&temp);
    let original = path.with_extension("original");
    let target = original.clone();
    let _hook = test_support::install(move |stage, path| {
        if stage == test_support::Stage::AfterRead {
            fs::rename(path, &target).unwrap();
            symlink(&target, path).unwrap();
        }
    });
    error(ProjectTreeStore::load_new_read_only(path.clone()), ErrorCode::StorageFailed);
    assert_eq!(fs::read_link(path).unwrap(), original);
}

#[test]
fn tree_preferences_are_atomic_and_bounded() {
    // Alias, expanded, hidden and both order levels survive each other's writes.
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let first = store.add(root(b"/alpha"), &StoreTicket::new()).unwrap().0;
    assert!(first.expanded);
    assert_eq!(first.alias, None);
    let max_alias = format!("{}a", "é".repeat(127));
    assert_eq!(max_alias.len(), 255);
    store.update_alias(&first.project_id, Some(max_alias.clone()), &StoreTicket::new()).unwrap();
    store.update_expanded(&first.project_id, false, &StoreTicket::new()).unwrap();
    assert_eq!(store.project(&first.project_id).unwrap().alias.as_deref(), Some(max_alias.as_str()));
    assert!(!store.project(&first.project_id).unwrap().expanded);
    let before_alias_256 = fs::read(&new).unwrap();
    error(store.update_alias(&first.project_id, Some("a".repeat(256)), &StoreTicket::new()), ErrorCode::InvalidRequest);
    error(store.update_alias(&first.project_id, Some("\u{7}".into()), &StoreTicket::new()), ErrorCode::InvalidRequest);
    assert_eq!(fs::read(&new).unwrap(), before_alias_256);
    assert_eq!(store.project(&first.project_id).unwrap().alias.as_deref(), Some(max_alias.as_str()));
    store.update_alias(&first.project_id, None, &StoreTicket::new()).unwrap();

    let three = keys(3);
    store.update_hidden(&first.project_id, &three[0], true, &StoreTicket::new()).unwrap();
    assert_eq!(store.project(&first.project_id).unwrap().hidden_repositories, [three[0].clone()]);
    assert!(store.project(&first.project_id).unwrap().repository_order.is_empty());
    store.reorder_repositories(&first.project_id, &[three[2].clone(), three[1].clone()], &StoreTicket::new()).unwrap();
    assert_eq!(store.project(&first.project_id).unwrap().hidden_repositories, [three[0].clone()]);
    assert_eq!(store.project(&first.project_id).unwrap().repository_order, [three[2].clone(), three[1].clone()]);
    let second = store.add(root(b"/beta"), &StoreTicket::new()).unwrap().0;
    store.reorder(&[second.project_id.clone(), first.project_id.clone()], &StoreTicket::new()).unwrap();
    assert_eq!(store.projects()[0].project_id, second.project_id);
    assert_eq!(store.project(&first.project_id).unwrap().hidden_repositories, [three[0].clone()]);
    assert_eq!(store.project(&first.project_id).unwrap().repository_order, [three[2].clone(), three[1].clone()]);
    assert!(!store.project(&first.project_id).unwrap().expanded);
    let reloaded = ProjectTreeStore::load_new(new.clone()).unwrap().unwrap();
    assert_eq!(prefs(&reloaded)[0].0, b"/beta");
    assert_eq!(prefs(&reloaded)[1].0, b"/alpha");
    assert_eq!(prefs(&reloaded)[1].3, [three[2].as_str().to_owned(), three[1].as_str().to_owned()]);
    assert_eq!(prefs(&reloaded)[1].4, [three[0].as_str().to_owned()]);

    // A revoked ticket cannot commit even when the candidate itself is valid.
    let before_revoked = fs::read(&new).unwrap();
    let revoked = StoreTicket::new();
    revoked.revoke();
    error(store.update_alias(&first.project_id, Some("stale".into()), &revoked), ErrorCode::StaleRequest);
    assert_eq!(fs::read(&new).unwrap(), before_revoked);
    assert_eq!(store.project(&first.project_id).unwrap().alias, None);

    // 200 projects, 1000 references per array, and 20000 total references.
    let t = TestRepo::empty();
    let (mut store, new) = store_with_projects(&t, 200);
    let before_projects = fs::read(&new).unwrap();
    error(store.add(root(b"/overflow"), &StoreTicket::new()), ErrorCode::OutputLimit);
    assert_eq!(fs::read(&new).unwrap(), before_projects);
    assert_eq!(store.projects().len(), 200);
    let first = store.projects()[0].project_id.clone();
    let many = keys(1001);
    store.reorder_repositories(&first, &many[..1000], &StoreTicket::new()).unwrap();
    assert_eq!(store.project(&first).unwrap().repository_order.len(), 1000);
    let before_order = fs::read(&new).unwrap();
    error(store.reorder_repositories(&first, &many, &StoreTicket::new()), ErrorCode::OutputLimit);
    assert_eq!(fs::read(&new).unwrap(), before_order);
    assert_eq!(store.project(&first).unwrap().repository_order.len(), 1000);
    for key in &many[..1000] {
        store.update_hidden(&first, key, true, &StoreTicket::new()).unwrap();
    }
    assert_eq!(store.project(&first).unwrap().hidden_repositories.len(), 1000);
    let before_hidden = fs::read(&new).unwrap();
    error(store.update_hidden(&first, &many[1000], true, &StoreTicket::new()), ErrorCode::OutputLimit);
    assert_eq!(fs::read(&new).unwrap(), before_hidden);
    assert_eq!(store.project(&first).unwrap().hidden_repositories.len(), 1000);

    // 20 projects x 1000 order keys is exactly 20000 references; the 21st
    // project keeps every array within 1000 yet crosses the joint limit.
    let t = TestRepo::empty();
    let (mut store, new) = store_with_projects(&t, 21);
    let joint = keys(1000);
    for index in 0..20 {
        let id = store.projects()[index].project_id.clone();
        store.reorder_repositories(&id, &joint, &StoreTicket::new()).unwrap();
    }
    let before_joint = fs::read(&new).unwrap();
    let last = store.projects()[20].project_id.clone();
    error(store.reorder_repositories(&last, &joint, &StoreTicket::new()), ErrorCode::OutputLimit);
    assert_eq!(fs::read(&new).unwrap(), before_joint);
    assert!(store.project(&last).unwrap().repository_order.is_empty());

    // The exact 4 MiB serialization boundary is accepted; two more key bytes are not.
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let exact = store.add(root(b"/exact"), &StoreTicket::new()).unwrap().0;
    let base = 4188;
    store.reorder_repositories(&exact.project_id, &long_keys(1000, base), &StoreTicket::new()).unwrap();
    let mut file_len = fs::read(&new).unwrap().len();
    let target = 4 * 1024 * 1024;
    assert!(file_len < target);
    let mut delta = target - file_len;
    if delta % 2 == 1 {
        store.update_alias(&exact.project_id, Some("aaa".into()), &StoreTicket::new()).unwrap();
        file_len = fs::read(&new).unwrap().len();
        delta = target - file_len;
    }
    assert_eq!(delta % 2, 0);
    let tuned_len = base + delta;
    assert!((4..=8192).contains(&tuned_len) && tuned_len % 2 == 0);
    store.reorder_repositories(&exact.project_id, &tune_first(long_keys(1000, base), tuned_len), &StoreTicket::new()).unwrap();
    assert_eq!(fs::read(&new).unwrap().len(), target);
    assert!(ProjectTreeStore::load_new(new.clone()).unwrap().is_some());
    let before_exact = fs::read(&new).unwrap();
    error(store.reorder_repositories(&exact.project_id, &tune_first(long_keys(1000, base), tuned_len + 2), &StoreTicket::new()), ErrorCode::OutputLimit);
    assert_eq!(fs::read(&new).unwrap(), before_exact);

    // NOFOLLOW: a symlinked store file is rejected without touching its target.
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let project = store.add(root(b"/nofollow"), &StoreTicket::new()).unwrap().0;
    let sentinel = t.root.join("sentinel");
    write(&sentinel, b"untouched");
    fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&new, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(ProjectTreeStore::load_new(new.clone()).unwrap().is_some());
    assert_eq!(mode(&new), 0o600);
    fs::remove_file(&new).unwrap();
    symlink(&sentinel, &new).unwrap();
    error(store.update_alias(&project.project_id, Some("x".into()), &StoreTicket::new()), ErrorCode::StorageFailed);
    assert!(store.write_blocked());
    assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
    assert_eq!(mode(&sentinel), 0o644);
    error(ProjectTreeStore::load_new(new.clone()), ErrorCode::StorageFailed);
    assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");

    // Parent identity change before rename preserves the old file and locks writes.
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let project = store.add(root(b"/parent"), &StoreTicket::new()).unwrap().0;
    let before_parent = fs::read(&new).unwrap();
    let ids = store.projects().iter().map(|project| project.project_id.clone()).collect::<Vec<_>>();
    let parent = new.parent().unwrap().to_path_buf();
    let moved = t.root.join("moved-private");
    let parent_hook = parent.clone();
    let moved_hook = moved.clone();
    let changed = Arc::new(AtomicBool::new(false));
    let changed_hook = changed.clone();
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::Reserved && !changed_hook.swap(true, Ordering::SeqCst) {
            fs::rename(&parent_hook, &moved_hook).unwrap();
            fs::create_dir(&parent_hook).unwrap();
        }
    });
    error(store.update_alias(&project.project_id, Some("changed".into()), &StoreTicket::new()), ErrorCode::StorageFailed);
    assert!(store.write_blocked());
    assert!(!store.last_write_committed());
    assert_eq!(fs::read(moved.join("project-tree.json")).unwrap(), before_parent);
    assert!(!parent.join("project-tree.json").exists());
    drop(_hook);
    fs::remove_dir(&parent).unwrap();
    fs::rename(&moved, &parent).unwrap();
    store.recover().unwrap();
    assert!(!store.write_blocked());
    assert_eq!(store.projects().iter().map(|project| project.project_id.clone()).collect::<Vec<_>>(), ids);
    assert_eq!(store.project(&project.project_id).unwrap().alias, None);

    // Sixteen colliding temp names exhaust the bounded retries and never touch
    // foreign objects; resetting the counter allows a clean retry.
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let project = store.add(root(b"/collision"), &StoreTicket::new()).unwrap().0;
    store.set_test_counters(None, Some(0));
    let parent = new.parent().unwrap().to_path_buf();
    let foreign = (1..=16).map(|nonce| parent.join(format!("project-tree.json.tmp-{}-{nonce}", std::process::id()))).collect::<Vec<_>>();
    for path in &foreign {
        fs::write(path, b"foreign").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let before_collision = fs::read(&new).unwrap();
    error(store.update_alias(&project.project_id, Some("collision".into()), &StoreTicket::new()), ErrorCode::StorageFailed);
    assert_eq!(fs::read(&new).unwrap(), before_collision);
    for path in &foreign {
        assert_eq!(fs::read(path).unwrap(), b"foreign");
        assert_eq!(mode(path), 0o644);
    }
    assert_eq!(names(&parent).len(), 17);
    store.set_test_counters(None, Some(16));
    store.update_alias(&project.project_id, Some("collision".into()), &StoreTicket::new()).unwrap();
    assert_eq!(store.project(&project.project_id).unwrap().alias.as_deref(), Some("collision"));

    // A replaced temp is foreign and must survive cleanup; only the owned object
    // may be left behind.
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let project = store.add(root(b"/owned"), &StoreTicket::new()).unwrap().0;
    let before_owned = fs::read(&new).unwrap();
    let replaced = Arc::new(AtomicBool::new(false));
    let replaced_hook = replaced.clone();
    let _hook = test_support::install(move |stage, path| {
        if stage == test_support::Stage::Write && !replaced_hook.swap(true, Ordering::SeqCst) {
            fs::rename(path, path.with_extension("owned-old")).unwrap();
            fs::write(path, b"foreign temp").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        }
    });
    error(store.update_alias(&project.project_id, Some("owned".into()), &StoreTicket::new()), ErrorCode::StorageFailed);
    assert_eq!(fs::read(&new).unwrap(), before_owned);
    let temp_names = names(new.parent().unwrap()).into_iter()
        .filter(|name| name.to_string_lossy().contains(".tmp-")).collect::<Vec<_>>();
    assert_eq!(temp_names.len(), 1);
    let temp = new.parent().unwrap().join(&temp_names[0]);
    assert_eq!(fs::read(&temp).unwrap(), b"foreign temp");
    assert_eq!(mode(&temp), 0o644);
}

#[test]
fn load_revalidates_parent_identity_during_read() {
    for stage in [
        test_support::Stage::FileOpen,
        test_support::Stage::FileOpened,
        test_support::Stage::FilePermissions,
        test_support::Stage::Read,
        test_support::Stage::AfterRead,
    ] {
        let t = TestRepo::empty();
        let (_store, new) = fresh_empty(&t);
        let parent = new.parent().unwrap().to_path_buf();
        let moved = t.root.join("moved-private");
        let parent_hook = parent.clone();
        let moved_hook = moved.clone();
        let swapped = Arc::new(AtomicBool::new(false));
        let swapped_hook = swapped.clone();
        let _hook = test_support::install(move |current, _| {
            if current == stage && !swapped_hook.swap(true, Ordering::SeqCst) {
                fs::rename(&parent_hook, &moved_hook).unwrap();
                symlink(&moved_hook, &parent_hook).unwrap();
            }
        });
        error(ProjectTreeStore::load_new(new.clone()), ErrorCode::StorageFailed);
        drop(_hook);
        assert!(swapped.load(Ordering::SeqCst), "stage {stage:?} must be reached");
        fs::remove_file(&parent).unwrap();
        fs::rename(&moved, &parent).unwrap();
    }
}

#[test]
fn load_revalidates_parent_before_returning_none() {
    let t = TestRepo::empty();
    let new = new_path(&t);
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    let parent = new.parent().unwrap().to_path_buf();
    let moved = t.root.join("moved-private");
    let parent_hook = parent.clone();
    let moved_hook = moved.clone();
    let swapped = Arc::new(AtomicBool::new(false));
    let swapped_hook = swapped.clone();
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::FileOpen && !swapped_hook.swap(true, Ordering::SeqCst) {
            fs::rename(&parent_hook, &moved_hook).unwrap();
            symlink(&moved_hook, &parent_hook).unwrap();
        }
    });
    error(ProjectTreeStore::load_new(new.clone()), ErrorCode::StorageFailed);
    drop(_hook);
    assert!(swapped.load(Ordering::SeqCst));
    fs::remove_file(&parent).unwrap();
    fs::rename(&moved, &parent).unwrap();
}

#[test]
fn recover_revalidates_parent_identity() {
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let parent = new.parent().unwrap().to_path_buf();
    let moved = t.root.join("moved-private");
    let parent_hook = parent.clone();
    let moved_hook = moved.clone();
    let swapped = Arc::new(AtomicBool::new(false));
    let swapped_hook = swapped.clone();
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::FileOpen && !swapped_hook.swap(true, Ordering::SeqCst) {
            fs::rename(&parent_hook, &moved_hook).unwrap();
            symlink(&moved_hook, &parent_hook).unwrap();
        }
    });
    error(store.recover(), ErrorCode::StorageFailed);
    drop(_hook);
    assert!(swapped.load(Ordering::SeqCst));
    assert!(store.write_blocked());
    fs::remove_file(&parent).unwrap();
    fs::rename(&moved, &parent).unwrap();
    store.recover().unwrap();
    assert!(!store.write_blocked());
}

#[test]
fn reorder_repositories_admits_every_ticket_at_store_commit() {
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let project = store.add(root(b"/alpha"), &StoreTicket::new()).unwrap().0;
    let key = keys(1)[0].clone();
    let page = StoreTicket::new();
    let scan = StoreTicket::new();
    store.reorder_repositories_with_tickets(&project.project_id, &[key.clone()], &[&page, &scan]).unwrap();
    assert_eq!(store.project(&project.project_id).unwrap().repository_order, vec![key]);
    let before = fs::read(&new).unwrap();
    let page = StoreTicket::new();
    let scan = StoreTicket::new();
    scan.revoke();
    error(
        store.reorder_repositories_with_tickets(&project.project_id, &[], &[&page, &scan]),
        ErrorCode::StaleRequest,
    );
    assert_eq!(fs::read(&new).unwrap(), before, "a revoked ticket must stop the actual store commit");
    assert!(!store.last_write_committed());
}

#[test]
fn mutators_clear_previous_commit_state_before_early_returns() {
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let first = store.add(root(b"/alpha"), &StoreTicket::new()).unwrap().0;
    let second = store.add(root(b"/beta"), &StoreTicket::new()).unwrap().0;
    let key = keys(1)[0].clone();
    store.update_hidden(&first.project_id, &key, true, &StoreTicket::new()).unwrap();
    store.reorder_repositories(&first.project_id, &[key.clone()], &StoreTicket::new()).unwrap();
    store.update_alias(&first.project_id, Some("base".into()), &StoreTicket::new()).unwrap();
    assert!(store.last_write_committed());
    let before_noops = fs::read(&new).unwrap();

    let existing = store.add(root(b"/alpha"), &StoreTicket::new()).unwrap();
    assert!(!existing.1);
    assert!(!store.last_write_committed());
    store.reorder(&[first.project_id.clone(), second.project_id.clone()], &StoreTicket::new()).unwrap();
    assert!(!store.last_write_committed());
    store.update_alias(&first.project_id, Some("base".into()), &StoreTicket::new()).unwrap();
    assert!(!store.last_write_committed());
    store.update_expanded(&first.project_id, true, &StoreTicket::new()).unwrap();
    assert!(!store.last_write_committed());
    store.update_hidden(&first.project_id, &key, true, &StoreTicket::new()).unwrap();
    assert!(!store.last_write_committed());
    store.reorder_repositories(&first.project_id, &[key.clone()], &StoreTicket::new()).unwrap();
    assert!(!store.last_write_committed());
    error(store.update_alias(&first.project_id, Some("\u{7}".into()), &StoreTicket::new()), ErrorCode::InvalidRequest);
    assert!(!store.last_write_committed());
    assert!(!store.write_blocked());
    error(store.remove("project_missing", &StoreTicket::new()), ErrorCode::InvalidRequest);
    assert!(!store.last_write_committed());
    assert_eq!(fs::read(&new).unwrap(), before_noops);

    // A locked store also clears the previous commit before ready() rejects.
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let locked = store.add(root(b"/locked"), &StoreTicket::new()).unwrap().0;
    assert!(store.last_write_committed());
    let parent = new.parent().unwrap().to_path_buf();
    let moved = t.root.join("moved-private");
    let parent_hook = parent.clone();
    let moved_hook = moved.clone();
    let swapped = Arc::new(AtomicBool::new(false));
    let swapped_hook = swapped.clone();
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::Saved && !swapped_hook.swap(true, Ordering::SeqCst) {
            fs::rename(&parent_hook, &moved_hook).unwrap();
            fs::create_dir(&parent_hook).unwrap();
        }
    });
    error(store.update_alias(&locked.project_id, Some("locked".into()), &StoreTicket::new()), ErrorCode::StorageFailed);
    drop(_hook);
    assert!(store.write_blocked());
    assert!(store.last_write_committed());
    error(store.update_expanded(&locked.project_id, false, &StoreTicket::new()), ErrorCode::StorageFailed);
    assert!(!store.last_write_committed());
}

// Session 5 P6: Linux filesystems accept raw non-UTF-8 directory names, so a
// real root can exercise the store and the legacy migration. The macOS
// counterpart stays deferred because APFS rejects this fixture with errno 92.
#[cfg(target_os = "linux")]
#[test]
fn linux_p6_real_non_utf8_root_round_trips_raw_bytes() {
    let t = TestRepo::empty();
    let name = OsString::from_vec(b"p6-\xff-root".to_vec());
    let actual = t.root.join(&name);
    fs::create_dir(&actual).unwrap();
    assert!(actual.is_dir());
    let raw_root = actual.as_os_str().as_bytes().to_vec();
    assert!(std::str::from_utf8(&raw_root).is_err(), "fixture root must be non-UTF-8");

    // Direct add -> commit -> reload keeps the exact bytes. The JSON document
    // itself remains valid UTF-8 because every root is hex encoded.
    let (mut store, new) = fresh_empty(&t);
    let project = store.add(PathBuf::from(OsString::from_vec(raw_root.clone())), &StoreTicket::new()).unwrap().0;
    assert_eq!(project.root.as_os_str().as_bytes(), raw_root);
    let reloaded = ProjectTreeStore::load_new(new.clone()).unwrap().unwrap();
    assert_eq!(reloaded.projects()[0].root.as_os_str().as_bytes(), raw_root);
    assert!(std::str::from_utf8(&fs::read(&new).unwrap()).is_ok());

    // The real v1 source is read, classified and published with the same bytes.
    let old = legacy_path(&t);
    write(&old, &legacy_document(std::slice::from_ref(&raw_root)));
    let source = read_legacy_v1(&old).unwrap().unwrap();
    assert_eq!(source.roots()[0].as_os_str().as_bytes(), raw_root);
    let candidate = prepare_migration(Some(source), |_| MigrationDisposition::Imported).unwrap();
    let migrated_path = t.root.join("private/migrated-project-tree.json");
    let migrated = ProjectTreeStore::commit_migration(migrated_path.clone(), candidate, &StoreTicket::new()).unwrap();
    assert_eq!(migrated.projects()[0].root.as_os_str().as_bytes(), raw_root);
    let migrated = ProjectTreeStore::load_new(migrated_path).unwrap().unwrap();
    assert_eq!(migrated.projects()[0].root.as_os_str().as_bytes(), raw_root);
    assert!(actual.is_dir(), "storage operations must not touch the real root");
}

// Ported shared-primitive safety regressions from the retired flat ProjectStore:
// the new store reuses the same no-follow open flags and owned-temp rules, so a
// future primitive regression must still fail these tests.
#[test]
fn new_store_rejects_symlink_fifo_and_directory_sources_without_touching_them() {
    use std::os::unix::fs::FileTypeExt;
    for kind in 0..3 {
        let t = TestRepo::empty();
        let path = new_path(&t);
        fs::create_dir(path.parent().unwrap()).unwrap();
        let sentinel = t.root.join("sentinel");
        write(&sentinel, b"untouched");
        fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).unwrap();
        match kind {
            0 => symlink(&sentinel, &path).unwrap(),
            1 => assert!(std::process::Command::new("/usr/bin/mkfifo").arg(&path).status().unwrap().success()),
            _ => fs::create_dir(&path).unwrap(),
        }
        error(ProjectTreeStore::load_new(path.clone()), ErrorCode::StorageFailed);
        assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
        assert_eq!(mode(&sentinel), 0o644);
        assert_eq!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink(), kind == 0);
        assert_eq!(fs::symlink_metadata(&path).unwrap().file_type().is_fifo(), kind == 1);
        assert_eq!(fs::symlink_metadata(&path).unwrap().is_dir(), kind == 2);
    }
}

#[test]
fn terminal_flags_and_fd_permissions_are_shared() {
    use treering_core::project_tree::test_support::{DIRECTORY, NOFOLLOW, NONBLOCK};
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::{symlink, OpenOptionsExt};
    let t = TestRepo::empty();
    let sentinel = t.root.join("sentinel");
    write(&sentinel, b"untouched");
    let link = t.root.join("link");
    symlink(&sentinel, &link).unwrap();
    assert!(OpenOptions::new().read(true).custom_flags(NOFOLLOW | NONBLOCK).open(&link).is_err());
    let pipe = t.root.join("pipe");
    assert!(std::process::Command::new("/usr/bin/mkfifo").arg(&pipe).status().unwrap().success());
    let fd = OpenOptions::new().read(true).custom_flags(NOFOLLOW | NONBLOCK).open(&pipe).unwrap();
    assert!(!fd.metadata().unwrap().is_file());
    assert!(OpenOptions::new().read(true).custom_flags(DIRECTORY | NOFOLLOW).open(&sentinel).is_err());
    let dir = t.root.join("dir");
    fs::create_dir(&dir).unwrap();
    let alias = t.root.join("alias");
    symlink(&dir, &alias).unwrap();
    assert!(OpenOptions::new().read(true).custom_flags(DIRECTORY | NOFOLLOW).open(alias).is_err());
    let opened = File::open(&sentinel).unwrap();
    fs::rename(&sentinel, t.root.join("old")).unwrap();
    write(&sentinel, b"replacement");
    fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).unwrap();
    opened.set_permissions(fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(mode(&sentinel), 0o644);
    assert_eq!(mode(&t.root.join("old")), 0o600);
}

// Diagnostic only: macOS does not traverse `/dev/fd/<fd>/<child>` as an
// argument-directory path. Linux resolves that shape through /proc, so this
// tests a Darwin kernel behaviour and not the Store's no-follow contract.
#[cfg(target_os = "macos")]
#[test]
fn macos_directory_fd_child_probe_is_still_closed() {
    use treering_core::project_tree::test_support::{DIRECTORY, NOFOLLOW};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::fs::OpenOptions;
    let t = TestRepo::empty();
    let directory = OpenOptions::new().read(true).custom_flags(NOFOLLOW | DIRECTORY).open(&t.root).unwrap();
    let pinned = std::path::PathBuf::from(format!("/dev/fd/{}", directory.as_raw_fd())).join("probe");
    let result = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(NOFOLLOW).open(&pinned);
    assert_eq!(result.err().unwrap().kind(), std::io::ErrorKind::NotFound);
    assert!(!t.root.join("probe").exists());
}

// Ported from the retired flat ProjectStore save/quarantine fault matrix. The
// new store shares the same temp/rename primitives, so Create/Write/FileSync/
// Rename/ParentSync/TempPermission must still preserve the previous source and
// report the real commit fact. No writable second wire/store is reintroduced.
#[test]
fn new_store_save_fault_matrix_preserves_source_and_commit_facts() {
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let project = store.add(root(b"/fault"), &StoreTicket::new()).unwrap().0;
    store.update_alias(&project.project_id, Some("base".into()), &StoreTicket::new()).unwrap();
    let before = fs::read(&new).unwrap();
    for fault in [
        test_support::Fault::Create,
        test_support::Fault::Write,
        test_support::Fault::FileSync,
        test_support::Fault::Rename,
        test_support::Fault::TempPermission,
    ] {
        test_support::fail_next(fault);
        error(store.update_alias(&project.project_id, Some(format!("{fault:?}")).into(), &StoreTicket::new()), ErrorCode::StorageFailed);
        assert_eq!(fs::read(&new).unwrap(), before, "{fault:?} must preserve the committed source");
        assert!(!store.last_write_committed(), "{fault:?} fails before rename");
        if fault == test_support::Fault::TempPermission {
            assert!(store.write_blocked(), "an owned temp permission anomaly blocks writes");
            store.recover().unwrap();
            assert!(!store.write_blocked());
        } else {
            assert!(!store.write_blocked(), "{fault:?} is an ordinary retryable failure");
        }
        assert_eq!(store.project(&project.project_id).unwrap().alias.as_deref(), Some("base"));
        assert_eq!(
            store.projects().iter().map(|project| project.project_id.clone()).collect::<Vec<_>>(),
            [project.project_id.clone()],
        );
    }

    // Parent sync runs after rename: the mutation is adopted and warned.
    test_support::fail_next(test_support::Fault::ParentSync);
    store.update_alias(&project.project_id, Some("synced".into()), &StoreTicket::new()).unwrap();
    assert!(store.last_write_committed());
    assert_eq!(store.project(&project.project_id).unwrap().alias.as_deref(), Some("synced"));
    assert_eq!(store.warnings().len(), 1);
    assert_eq!(store.warnings()[0].code, "projectTreeDurabilityUncertain");

    // Read failure happens before any quarantine/rewrite in the new store.
    test_support::fail_next(test_support::Fault::Read);
    let before_read = fs::read(&new).unwrap();
    error(ProjectTreeStore::load_new(new.clone()), ErrorCode::StorageFailed);
    assert_eq!(fs::read(&new).unwrap(), before_read);

    // A real OS permission denial (not an injected stage) keeps the source.
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let project = store.add(root(b"/perms"), &StoreTicket::new()).unwrap().0;
    let before_perms = fs::read(&new).unwrap();
    fs::set_permissions(&new, fs::Permissions::from_mode(0)).unwrap();
    error(ProjectTreeStore::load_new(new.clone()), ErrorCode::StorageFailed);
    assert_eq!(fs::symlink_metadata(&new).unwrap().permissions().mode() & 0o777, 0);
    fs::set_permissions(&new, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(&new).unwrap(), before_perms);
    let parent = new.parent().unwrap().to_path_buf();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0)).unwrap();
    let denied = ProjectTreeStore::load_new(new.clone());
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    error(denied, ErrorCode::StorageFailed);
    assert_eq!(fs::read(&new).unwrap(), before_perms);
    assert_eq!(store.project(&project.project_id).unwrap().alias, None);
}

#[test]
fn new_store_replacement_race_never_touches_the_substituted_target() {
    for stage in [test_support::Stage::FileOpened, test_support::Stage::AfterRead] {
        let t = TestRepo::empty();
        let (mut store, new) = fresh_empty(&t);
        store.add(root(b"/race"), &StoreTicket::new()).unwrap();
        let sentinel = t.root.join("sentinel");
        write(&sentinel, b"untouched");
        fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).unwrap();
        let target = sentinel.clone();
        let path = new.clone();
        let swapped = Arc::new(AtomicBool::new(false));
        let swapped_hook = swapped.clone();
        let _hook = test_support::install(move |current, _| {
            if current == stage && !swapped_hook.swap(true, Ordering::SeqCst) {
                fs::rename(&path, path.with_extension("old")).unwrap();
                symlink(&target, &path).unwrap();
            }
        });
        error(ProjectTreeStore::load_new(new.clone()), ErrorCode::StorageFailed);
        drop(_hook);
        assert!(swapped.load(Ordering::SeqCst), "{stage:?} must be reached");
        assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
        assert_eq!(mode(&sentinel), 0o644);
    }
}

#[test]
fn ticket_admission_linearizes_before_revoke_and_blocks_later_writes() {
    use std::sync::Barrier;
    let t = TestRepo::empty();
    let (mut store, new) = fresh_empty(&t);
    let ticket = StoreTicket::new();
    let revoked = ticket.clone();
    // A concurrent writer revokes exactly after the commit admission loop has
    // run: the already-admitted transaction still commits, but every later
    // write must be rejected by the revoked ticket.
    let admitted = Arc::new(Barrier::new(2));
    let revoked_done = Arc::new(Barrier::new(2));
    let revoker = {
        let revoked = revoked.clone();
        let admitted = admitted.clone();
        let revoked_done = revoked_done.clone();
        std::thread::spawn(move || {
            admitted.wait();
            revoked.revoke();
            revoked_done.wait();
        })
    };
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::Admitted {
            admitted.wait();
            // Admission already linearized; only release after the revoke has
            // actually returned, so this is a real race, not an ordering guess.
            revoked_done.wait();
        }
    });
    let first = store.add(root(b"/a"), &ticket).unwrap();
    assert!(first.1, "an admission that already linearized may commit");
    revoker.join().unwrap();
    drop(_hook);
    assert!(store.last_write_committed());
    let before = fs::read(&new).unwrap();
    let count = store.projects().len();
    let revision = store.projects().len();
    error(store.add(root(b"/b"), &ticket), ErrorCode::StaleRequest);
    assert_eq!(fs::read(&new).unwrap(), before, "a revoked ticket must not commit a later write");
    assert!(!store.last_write_committed());
    assert_eq!(store.projects().len(), count);
    assert_eq!(revision, 1);
}

#[test]
fn failed_store_writes_do_not_leak_file_descriptors() {
    const PROBE: &str = "PROJECT_TREE_STORE_FD_PROBE";
    if std::env::var_os(PROBE).is_none() {
        let home = TestRepo::empty();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "failed_store_writes_do_not_leak_file_descriptors", "--nocapture", "--test-threads=1"])
            .env(PROBE, "1")
            .env("HOME", &home.root)
            .output()
            .unwrap();
        assert!(output.status.success(), "isolated FD probe failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    #[cfg(target_os = "linux")] const FD_DIR: &str = "/proc/self/fd";
    #[cfg(target_os = "macos")] const FD_DIR: &str = "/dev/fd";
    fn count() -> usize { fs::read_dir(FD_DIR).unwrap().count() }
    let t = TestRepo::empty();
    let (mut store, _new) = fresh_empty(&t);
    let project = store.add(root(b"/fd"), &StoreTicket::new()).unwrap().0;
    let baseline = count();
    for fault in [test_support::Fault::Create, test_support::Fault::Write, test_support::Fault::FileSync, test_support::Fault::Rename] {
        for _ in 0..8 {
            test_support::fail_next(fault);
            error(store.update_alias(&project.project_id, Some("fd".into()), &StoreTicket::new()), ErrorCode::StorageFailed);
            assert_eq!(count(), baseline, "{fault:?} leaked a file descriptor");
        }
    }
    for _ in 0..8 {
        let revoked = StoreTicket::new();
        revoked.revoke();
        error(store.update_alias(&project.project_id, Some("revoked".into()), &revoked), ErrorCode::StaleRequest);
        assert_eq!(count(), baseline, "a rejected admission leaked a file descriptor");
    }
    // Temp-name collisions open and reject one directory clone per bounded retry.
    let collision = TestRepo::empty();
    let (mut collision_store, collision_new) = fresh_empty(&collision);
    let collision_project = collision_store.add(root(b"/fd-collision"), &StoreTicket::new()).unwrap().0;
    let parent = collision_new.parent().unwrap().to_path_buf();
    for nonce in 1..=16 {
        let foreign = parent.join(format!("project-tree.json.tmp-{}-{nonce}", std::process::id()));
        fs::write(&foreign, b"foreign").unwrap();
        fs::set_permissions(&foreign, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let collision_baseline = count();
    for _ in 0..8 {
        collision_store.set_test_counters(None, Some(0));
        error(collision_store.update_alias(&collision_project.project_id, Some("collision".into()), &StoreTicket::new()), ErrorCode::StorageFailed);
        assert_eq!(count(), collision_baseline, "colliding temp retries leaked a file descriptor");
    }
    assert_eq!(names(&parent).len(), 17, "collision probe must exhaust all sixteen reserved names");
    // A temp substituted before write must be left alone, then its owned file
    // descriptor released; recover and repeat so cleanup is measured repeatedly.
    let substituted = TestRepo::empty();
    let (mut substituted_store, substituted_new) = fresh_empty(&substituted);
    let substituted_project = substituted_store.add(root(b"/fd-substituted"), &StoreTicket::new()).unwrap().0;
    let substituted_parent = substituted_new.parent().unwrap().to_path_buf();
    let replaced = Arc::new(AtomicBool::new(false));
    let replaced_hook = replaced.clone();
    let _hook = test_support::install(move |stage, path| {
        if stage == test_support::Stage::Write && !replaced_hook.swap(true, Ordering::SeqCst) {
            fs::rename(path, path.with_extension("owned-old")).unwrap();
            fs::write(path, b"foreign temp").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        }
    });
    let substituted_baseline = count();
    for iteration in 0..8 {
        replaced.store(false, Ordering::SeqCst);
        error(substituted_store.update_alias(&substituted_project.project_id, Some(format!("substituted-{iteration}").into()), &StoreTicket::new()), ErrorCode::StorageFailed);
        assert!(replaced.load(Ordering::SeqCst), "substituted temp hook did not run");
        assert_eq!(count(), substituted_baseline, "substituted temp cleanup leaked a file descriptor");
        for name in names(&substituted_parent) {
            let name = name.to_string_lossy();
            if name.contains(".tmp-") || name.ends_with(".owned-old") {
                fs::remove_file(substituted_parent.join(name.as_ref())).unwrap();
            }
        }
        substituted_store.recover().unwrap();
        assert_eq!(count(), substituted_baseline, "recovery after substituted temp leaked a file descriptor");
    }
}

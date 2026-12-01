mod common;

use common::TestRepo;
use treering_core::project_tree::{
    prepare_migration, read_legacy_v1, test_support, MigrationDisposition, ProjectTreeStore,
};
use treering_core::projects::StoreTicket;
use treering_core::types::project_tree::{MigrationOutcome, MigrationReason, MigrationSource};
use treering_core::types::ErrorCode;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn root(bytes: &[u8]) -> PathBuf { PathBuf::from(OsString::from_vec(bytes.to_vec())) }

fn legacy_path(t: &TestRepo) -> PathBuf { t.root.join("private/projects.json") }
fn new_path(t: &TestRepo) -> PathBuf { t.root.join("private/project-tree.json") }

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn names(dir: &Path) -> Vec<OsString> {
    let mut names = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name()).collect::<Vec<_>>();
    names.sort();
    names
}

fn mode(path: &Path) -> u32 { fs::metadata(path).unwrap().permissions().mode() & 0o777 }

fn error<T>(result: Result<T, treering_core::types::AppError>, code: ErrorCode) -> treering_core::types::AppError {
    let error = match result { Ok(_) => panic!("expected {code:?}"), Err(error) => error };
    assert_eq!(error.code, code, "{}", error.message);
    error
}

fn legacy_document(roots: &[Vec<u8>]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "projects": roots.iter().map(|root| serde_json::json!({"root": hex(root)})).collect::<Vec<_>>()
    })).unwrap()
}

fn empty_new_document(version: u8) -> Vec<u8> {
    format!("{{\"version\":{version},\"migration\":{{\"source\":\"none\",\"entries\":[]}},\"projects\":[]}}").into_bytes()
}

fn stored_project(root: &[u8], alias: Option<&str>, expanded: bool) -> serde_json::Value {
    serde_json::json!({
        "root": hex(root),
        "alias": alias,
        "expanded": expanded,
        "repositoryOrder": [],
        "hiddenRepositories": [],
    })
}

fn stored_entry(root: &[u8], outcome: &str, reason: Option<&str>) -> serde_json::Value {
    serde_json::json!({"root": hex(root), "outcome": outcome, "reason": reason})
}

fn stored_document(source: &str, entries: Vec<serde_json::Value>, projects: Vec<serde_json::Value>) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "migration": {"source": source, "entries": entries},
        "projects": projects,
    })).unwrap()
}

fn no_backup(dir: &Path) {
    for name in names(dir) {
        let text = name.to_string_lossy();
        assert!(!text.contains("corrupt"), "unexpected backup entry {text}");
        assert!(!text.contains(".tmp-"), "unexpected temp entry {text}");
    }
}

#[test]
fn migration_source_is_never_mutated() {
    // Plain valid source: parsed without changing bytes, mode, position or names.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let raw = legacy_document(&[b"/alpha".to_vec(), b"/beta".to_vec()]);
    write(&old, &raw);
    fs::set_permissions(&old, fs::Permissions::from_mode(0o644)).unwrap();
    let source = read_legacy_v1(&old).unwrap().expect("valid v1 source");
    assert_eq!(source.roots(), &[root(b"/alpha"), root(b"/beta")]);
    assert_eq!(source.path(), old);
    assert_eq!(fs::read(&old).unwrap(), raw);
    assert_eq!(mode(&old), 0o644);
    assert_eq!(names(old.parent().unwrap()), [OsString::from("projects.json")]);
    no_backup(old.parent().unwrap());

    // Empty v1 is a real, initialized source.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let raw = legacy_document(&[]);
    write(&old, &raw);
    assert!(read_legacy_v1(&old).unwrap().expect("empty v1 source").roots().is_empty());
    assert_eq!(fs::read(&old).unwrap(), raw);
    assert_eq!(names(old.parent().unwrap()), [OsString::from("projects.json")]);

    // Bad JSON, wrong version, and over 1 MiB are rejected without touching the source.
    for (raw, code) in [
        (b"not json".to_vec(), ErrorCode::StorageFailed),
        (b"{\"version\":2,\"projects\":[]}".to_vec(), ErrorCode::StorageFailed),
    ] {
        let t = TestRepo::empty();
        let old = legacy_path(&t);
        write(&old, &raw);
        fs::set_permissions(&old, fs::Permissions::from_mode(0o640)).unwrap();
        error(read_legacy_v1(&old), code);
        assert_eq!(fs::read(&old).unwrap(), raw);
        assert_eq!(mode(&old), 0o640);
        assert_eq!(names(old.parent().unwrap()), [OsString::from("projects.json")]);
        no_backup(old.parent().unwrap());
    }
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let mut exact = legacy_document(&[b"/alpha".to_vec()]);
    exact.resize(1024 * 1024, b' ');
    write(&old, &exact);
    assert_eq!(read_legacy_v1(&old).unwrap().expect("exactly 1 MiB").roots(), &[root(b"/alpha")]);
    assert_eq!(fs::read(&old).unwrap(), exact);
    let mut oversized = exact.clone();
    oversized.push(b' ');
    write(&old, &oversized);
    error(read_legacy_v1(&old), ErrorCode::OutputLimit);
    assert_eq!(fs::read(&old).unwrap(), oversized);
    assert_eq!(names(old.parent().unwrap()), [OsString::from("projects.json")]);

    // Symlink and FIFO sources are never opened or replaced.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let target = t.root.join("target");
    let target_bytes = legacy_document(&[b"/alpha".to_vec()]);
    write(&target, &target_bytes);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    symlink(&target, &old).unwrap();
    error(read_legacy_v1(&old), ErrorCode::StorageFailed);
    assert!(fs::symlink_metadata(&old).unwrap().file_type().is_symlink());
    assert_eq!(fs::read(&target).unwrap(), target_bytes);
    assert_eq!(mode(&target), 0o644);
    assert_eq!(names(old.parent().unwrap()), [OsString::from("projects.json")]);
    no_backup(old.parent().unwrap());

    let t = TestRepo::empty();
    let old = legacy_path(&t);
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    assert!(std::process::Command::new("/usr/bin/mkfifo").arg(&old).status().unwrap().success());
    error(read_legacy_v1(&old), ErrorCode::StorageFailed);
    assert!(fs::symlink_metadata(&old).unwrap().file_type().is_fifo());
    assert_eq!(names(old.parent().unwrap()), [OsString::from("projects.json")]);
    no_backup(old.parent().unwrap());

    // A real permission failure leaves bytes and mode untouched.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let raw = legacy_document(&[b"/alpha".to_vec()]);
    write(&old, &raw);
    fs::set_permissions(&old, fs::Permissions::from_mode(0)).unwrap();
    assert_eq!(fs::File::open(&old).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
    error(read_legacy_v1(&old), ErrorCode::StorageFailed);
    assert_eq!(mode(&old), 0);
    fs::set_permissions(&old, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(&old).unwrap(), raw);
    assert_eq!(names(old.parent().unwrap()), [OsString::from("projects.json")]);

    // A damaged, oversized, unknown-version or structurally invalid new file
    // is an error; it never falls back to a valid old source.
    for (bytes, code) in [
        (b"not json".to_vec(), ErrorCode::StorageFailed),
        (empty_new_document(2), ErrorCode::StorageFailed),
        (b"{\"version\":1,\"migration\":{\"source\":\"none\",\"entries\":[]},\"projects\":[],\"extra\":0}".to_vec(), ErrorCode::StorageFailed),
    ] {
        let t = TestRepo::empty();
        let old = legacy_path(&t);
        let old_bytes = legacy_document(&[b"/alpha".to_vec()]);
        write(&old, &old_bytes);
        let new = new_path(&t);
        write(&new, &bytes);
        error(ProjectTreeStore::load_new(new.clone()), code);
        assert_eq!(fs::read(&old).unwrap(), old_bytes);
        assert_eq!(fs::read(&new).unwrap(), bytes);
        assert_eq!(names(new.parent().unwrap()), [OsString::from("project-tree.json"), OsString::from("projects.json")]);
        no_backup(new.parent().unwrap());
    }
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let old_bytes = legacy_document(&[b"/alpha".to_vec()]);
    write(&old, &old_bytes);
    let new = new_path(&t);
    let mut oversized = empty_new_document(1);
    oversized.resize(4 * 1024 * 1024 + 1, b' ');
    write(&new, &oversized);
    error(ProjectTreeStore::load_new(new.clone()), ErrorCode::OutputLimit);
    assert_eq!(fs::read(&old).unwrap(), old_bytes);
    assert_eq!(fs::read(&new).unwrap(), oversized);
    no_backup(new.parent().unwrap());
}

#[test]
fn single_commit_not_repeated() {
    // Missing old source creates the empty new model only after a successful write.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let new = new_path(&t);
    assert!(read_legacy_v1(&old).unwrap().is_none());
    let mut classified = 0;
    let candidate = prepare_migration(None, |_| { classified += 1; panic!("no source means no classification"); }).unwrap();
    assert_eq!(classified, 0);
    assert_eq!(candidate.source(), MigrationSource::None);
    assert!(candidate.records().is_empty());
    let store = ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()).unwrap();
    assert!(new.exists(), "missing source must create the new store");
    assert!(!old.exists());
    assert!(store.projects().is_empty());
    assert_eq!(store.migration_source(), MigrationSource::None);
    assert_eq!(store.migration_entries(), &[]);

    // Old roots keep raw bytes and order; linked entries are summarised per root,
    // and unavailable roots stay registered but are marked retained.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let new = new_path(&t);
    let roots = [b"/z/one".to_vec(), b"/a//two".to_vec(), b"/m/three".to_vec()];
    let old_bytes = legacy_document(&roots);
    write(&old, &old_bytes);
    fs::set_permissions(&old, fs::Permissions::from_mode(0o644)).unwrap();
    let source = read_legacy_v1(&old).unwrap().unwrap();
    let mut seen = Vec::new();
    let candidate = prepare_migration(Some(source), |path| {
        seen.push(path.to_path_buf());
        match path.as_os_str().as_bytes() {
            b"/z/one" => MigrationDisposition::Imported,
            b"/a//two" => MigrationDisposition::Linked,
            b"/m/three" => MigrationDisposition::Unavailable(MigrationReason::Unverified),
            other => panic!("unexpected root {other:?}"),
        }
    }).unwrap();
    assert_eq!(seen, roots.iter().map(|root| self::root(root)).collect::<Vec<_>>());
    assert_eq!(candidate.source(), MigrationSource::ProjectsV1);
    assert_eq!(candidate.project_roots(), &[root(&roots[0]), root(&roots[2])]);
    assert_eq!(candidate.retained_roots(), &[root(&roots[2])]);
    assert_eq!(candidate.records().len(), 3);
    assert_eq!(candidate.records()[0].outcome, MigrationOutcome::Imported);
    assert_eq!(candidate.records()[0].reason, None);
    assert_eq!(candidate.records()[1].outcome, MigrationOutcome::SkippedLinked);
    assert_eq!(candidate.records()[1].reason, Some(MigrationReason::LinkedWorktree));
    assert_eq!(candidate.records()[2].outcome, MigrationOutcome::RetainedUnavailable);
    assert_eq!(candidate.records()[2].reason, Some(MigrationReason::Unverified));
    let store = ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()).unwrap();
    assert_eq!(store.projects().len(), 2);
    assert_eq!(store.projects()[0].root.as_os_str().as_bytes(), roots[0]);
    assert_eq!(store.projects()[1].root.as_os_str().as_bytes(), roots[2]);
    assert!(!store.projects()[0].expanded && !store.projects()[1].expanded);
    assert!(!store.projects()[0].retained_unavailable);
    assert!(store.projects()[1].retained_unavailable);
    assert!(store.projects()[0].project_id != store.projects()[1].project_id);
    assert_eq!(store.migration_entries().len(), 3);
    assert_eq!(fs::read(&old).unwrap(), old_bytes);
    assert_eq!(mode(&old), 0o644);
    no_backup(old.parent().unwrap());

    let value: serde_json::Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    let mut top = value.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    top.sort();
    assert_eq!(top, ["migration", "projects", "version"]);
    assert_eq!(value["version"], 1);
    let mut migration = value["migration"].as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    migration.sort();
    assert_eq!(migration, ["entries", "source"]);
    assert_eq!(value["migration"]["source"], "projects-v1");
    let mut entry = value["migration"]["entries"][0].as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    entry.sort();
    assert_eq!(entry, ["outcome", "reason", "root"]);
    let mut project = value["projects"][0].as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    project.sort();
    assert_eq!(project, ["alias", "expanded", "hiddenRepositories", "repositoryOrder", "root"]);

    let reloaded = ProjectTreeStore::load_new(new.clone()).unwrap().unwrap();
    assert_eq!(reloaded.migration_source(), MigrationSource::ProjectsV1);
    assert_eq!(reloaded.migration_entries().len(), 3);
    assert_eq!(reloaded.projects().len(), 2);
    assert_eq!(reloaded.projects()[0].root.as_os_str().as_bytes(), roots[0]);
    assert_eq!(reloaded.projects()[1].root.as_os_str().as_bytes(), roots[2]);
    assert!(reloaded.projects()[1].retained_unavailable);

    // An existing empty new file is already initialized and is never overwritten
    // by a second migration.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let new = new_path(&t);
    let old_bytes = legacy_document(&[b"/alpha".to_vec()]);
    write(&old, &old_bytes);
    let empty = empty_new_document(1);
    write(&new, &empty);
    let existing = ProjectTreeStore::load_new(new.clone()).unwrap().expect("existing empty new model");
    assert!(existing.projects().is_empty());
    let candidate = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    error(ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()), ErrorCode::StorageFailed);
    assert_eq!(fs::read(&new).unwrap(), empty);
    assert_eq!(fs::read(&old).unwrap(), old_bytes);

    // Rename failure happens before publication and can be retried without a
    // duplicate project or leftover owned temp.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let new = new_path(&t);
    let old_bytes = legacy_document(&[b"/alpha".to_vec()]);
    write(&old, &old_bytes);
    let candidate = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    test_support::fail_next(test_support::Fault::Rename);
    let failed = ProjectTreeStore::commit_migration(new.clone(), candidate.clone(), &StoreTicket::new());
    assert!(failed.is_err(), "rename failure must not publish a store");
    assert_eq!(failed.err().unwrap().code, ErrorCode::StorageFailed);
    assert!(!new.exists());
    assert_eq!(fs::read(&old).unwrap(), old_bytes);
    assert_eq!(names(new.parent().unwrap()), [OsString::from("projects.json")]);
    let retried = ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()).unwrap();
    assert_eq!(retried.projects().len(), 1);
    assert_eq!(retried.projects()[0].root.as_os_str().as_bytes(), b"/alpha");
    assert!(new.exists());
    let reloaded = ProjectTreeStore::load_new(new.clone()).unwrap().unwrap();
    assert_eq!(reloaded.projects().len(), 1);
    assert_eq!(reloaded.projects()[0].root, retried.projects()[0].root);

    // Parent sync failure after rename adopts the committed model and warns.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let new = new_path(&t);
    write(&old, &legacy_document(&[b"/sync".to_vec()]));
    let candidate = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    test_support::fail_next(test_support::Fault::ParentSync);
    let store = ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()).unwrap();
    assert_eq!(store.projects().len(), 1);
    assert!(store.last_write_committed());
    assert_eq!(store.warnings().len(), 1);
    assert_eq!(store.warnings()[0].code, "projectTreeDurabilityUncertain");
    assert!(new.exists());
    let reloaded = ProjectTreeStore::load_new(new.clone()).unwrap().unwrap();
    assert_eq!(reloaded.projects().len(), 1);
    assert_eq!(reloaded.projects()[0].root.as_os_str().as_bytes(), b"/sync");

    // An identity anomaly after rename returns the committed store locked for
    // writes; restoring the original identity re-verifies the new file without
    // reallocating published IDs or re-importing the old source.
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let new = new_path(&t);
    let old_bytes = legacy_document(&[b"/identity".to_vec()]);
    write(&old, &old_bytes);
    let candidate = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    let parent = new.parent().unwrap().to_path_buf();
    let moved = t.root.join("moved-private");
    let moved_hook = moved.clone();
    let parent_hook = parent.clone();
    let changed = Arc::new(AtomicBool::new(false));
    let changed_hook = changed.clone();
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::Saved && !changed_hook.swap(true, Ordering::SeqCst) {
            fs::rename(&parent_hook, &moved_hook).unwrap();
            fs::create_dir(&parent_hook).unwrap();
        }
    });
    let (failure, retained) = match ProjectTreeStore::commit_migration_retained(new.clone(), candidate, &StoreTicket::new()) {
        Ok(_) => panic!("post-rename identity anomaly must be reported"),
        Err(value) => value,
    };
    assert_eq!(failure.code, ErrorCode::StorageFailed);
    assert!(failure.message.contains("已提交"), "{}", failure.message);
    let mut store = retained.expect("committed store must be retained after rename");
    assert!(store.write_blocked());
    assert!(store.last_write_committed());
    assert_eq!(store.projects().len(), 1);
    let ids = store.projects().iter().map(|project| project.project_id.clone()).collect::<Vec<_>>();
    assert!(!fs::read(moved.join("project-tree.json")).unwrap().is_empty());
    assert_eq!(fs::read(moved.join("projects.json")).unwrap(), old_bytes);
    drop(_hook);
    fs::remove_dir(&parent).unwrap();
    fs::rename(&moved, &parent).unwrap();
    assert_eq!(fs::read(&old).unwrap(), old_bytes);
    store.recover().unwrap();
    assert!(!store.write_blocked());
    assert_eq!(store.projects().iter().map(|project| project.project_id.clone()).collect::<Vec<_>>(), ids);
    let reloaded = ProjectTreeStore::load_new(new.clone()).unwrap().unwrap();
    assert_eq!(reloaded.projects().len(), 1);
    assert_eq!(reloaded.projects()[0].root.as_os_str().as_bytes(), b"/identity");
    let again = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    error(ProjectTreeStore::commit_migration(new.clone(), again, &StoreTicket::new()), ErrorCode::StorageFailed);
    assert_eq!(fs::read(&old).unwrap(), old_bytes);
}

#[test]
fn disk_document_is_map_only_and_rejects_duplicate_keys() {
    let valid = stored_document(
        "projects-v1",
        vec![stored_entry(b"/old", "imported", None)],
        vec![stored_project(b"/disk", None, false)],
    );
    let t = TestRepo::empty();
    let new = new_path(&t);
    write(&new, &valid);
    let store = ProjectTreeStore::load_new(new.clone()).unwrap().expect("valid map document");
    assert_eq!(store.projects().len(), 1);

    let root = hex(b"/disk");
    let old_root = hex(b"/old");
    let base_migration = r#"{"source":"none","entries":[]}"#;
    let cases = [
        (format!("[1,{base_migration},[]]"), "document position array"),
        (r#"{"version":1,"migration":["none",[]],"projects":[]}"#.to_string(), "migration position array"),
        (format!(r#"{{"version":1,"migration":{base_migration},"projects":[["{root}",null,false,[],[]]]}}"#), "project position array"),
        (format!(r#"{{"version":1,"migration":{{"source":"projects-v1","entries":[["{old_root}","imported",null]]}},"projects":[]}}"#), "entry position array"),
        (format!(r#"{{"version":1,"version":1,"migration":{base_migration},"projects":[]}}"#), "document duplicate key"),
        (r#"{"version":1,"migration":{"source":"none","source":"none","entries":[]},"projects":[]}"#.to_string(), "migration duplicate key"),
        (format!(r#"{{"version":1,"migration":{base_migration},"projects":[{{"root":"{root}","root":"{root}","alias":null,"expanded":false,"repositoryOrder":[],"hiddenRepositories":[]}}]}}"#), "project duplicate key"),
        (format!(r#"{{"version":1,"migration":{{"source":"projects-v1","entries":[{{"root":"{old_root}","root":"{old_root}","outcome":"imported","reason":null}}]}},"projects":[]}}"#), "entry duplicate key"),
    ];
    for (bytes, label) in cases {
        let t = TestRepo::empty();
        let new = new_path(&t);
        write(&new, bytes.as_bytes());
        error(ProjectTreeStore::load_new(new.clone()), ErrorCode::StorageFailed);
        assert_eq!(fs::read(&new).unwrap(), bytes.as_bytes(), "{label} must leave the source untouched");
    }
}

#[test]
fn recover_adopts_repaired_new_file_without_reimporting_source() {
    let t = TestRepo::empty();
    let old = legacy_path(&t);
    let new = new_path(&t);
    let old_bytes = legacy_document(&[b"/old".to_vec()]);
    write(&old, &old_bytes);
    let candidate = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    let mut store = ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()).unwrap();
    let published_id = store.projects()[0].project_id.clone();
    assert_eq!(store.projects()[0].root.as_os_str().as_bytes(), b"/old");

    let repaired = stored_document(
        "projects-v1",
        Vec::new(),
        vec![stored_project(b"/old", Some("repaired"), true), stored_project(b"/new", None, false)],
    );
    let replacement = t.root.join("private/repaired.json");
    write(&replacement, &repaired);
    fs::rename(&replacement, &new).unwrap();
    store.recover().unwrap();
    assert!(!store.write_blocked());
    assert_eq!(store.projects().len(), 2);
    assert_eq!(store.project(&published_id).unwrap().root.as_os_str().as_bytes(), b"/old");
    assert_eq!(store.project(&published_id).unwrap().alias.as_deref(), Some("repaired"));
    assert_eq!(store.projects()[1].root.as_os_str().as_bytes(), b"/new");
    assert_eq!(fs::read(&old).unwrap(), old_bytes);
}

#[test]
fn migration_source_evidence_is_revalidated_before_rename() {
    // The old file is atomically replaced after preparation.
    let t = TestRepo::empty();
    let old = t.root.join("legacy/projects.json");
    let new = t.root.join("private/project-tree.json");
    let original = legacy_document(&[b"/alpha".to_vec()]);
    write(&old, &original);
    let candidate = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    let replacement_path = t.root.join("legacy/replacement.json");
    let replacement = legacy_document(&[b"/replacement".to_vec()]);
    write(&replacement_path, &replacement);
    let old_hook = old.clone();
    let replacement_hook = replacement_path;
    let swapped = Arc::new(AtomicBool::new(false));
    let swapped_hook = swapped.clone();
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::Rename && !swapped_hook.swap(true, Ordering::SeqCst) {
            fs::rename(&replacement_hook, &old_hook).unwrap();
        }
    });
    error(ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()), ErrorCode::StorageFailed);
    drop(_hook);
    assert!(swapped.load(Ordering::SeqCst));
    assert!(!new.exists());
    assert_eq!(fs::read(&old).unwrap(), replacement);
    assert_eq!(names(new.parent().unwrap()), Vec::<OsString>::new());

    // The source parent is moved away and replaced by a symlink back to it.
    let t = TestRepo::empty();
    let old = t.root.join("legacy/projects.json");
    let new = t.root.join("private/project-tree.json");
    let original = legacy_document(&[b"/parent".to_vec()]);
    write(&old, &original);
    let candidate = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    let parent = t.root.join("legacy");
    let moved = t.root.join("legacy-moved");
    let parent_hook = parent.clone();
    let moved_hook = moved.clone();
    let moved_once = Arc::new(AtomicBool::new(false));
    let moved_once_hook = moved_once.clone();
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::Rename && !moved_once_hook.swap(true, Ordering::SeqCst) {
            fs::rename(&parent_hook, &moved_hook).unwrap();
            symlink(&moved_hook, &parent_hook).unwrap();
        }
    });
    error(ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()), ErrorCode::StorageFailed);
    drop(_hook);
    assert!(moved_once.load(Ordering::SeqCst));
    assert!(!new.exists());
    assert_eq!(fs::read(&old).unwrap(), original);
    assert_eq!(names(new.parent().unwrap()), Vec::<OsString>::new());
    fs::remove_file(&parent).unwrap();
    fs::rename(&moved, &parent).unwrap();

    // A source that disappears after preparation cannot publish a committed model.
    let t = TestRepo::empty();
    let old = t.root.join("legacy/projects.json");
    let new = t.root.join("private/project-tree.json");
    write(&old, &legacy_document(&[b"/gone".to_vec()]));
    let candidate = prepare_migration(Some(read_legacy_v1(&old).unwrap().unwrap()), |_| MigrationDisposition::Imported).unwrap();
    let old_hook = old.clone();
    let removed = Arc::new(AtomicBool::new(false));
    let removed_hook = removed.clone();
    let _hook = test_support::install(move |stage, _| {
        if stage == test_support::Stage::Rename && !removed_hook.swap(true, Ordering::SeqCst) {
            fs::remove_file(&old_hook).unwrap();
        }
    });
    error(ProjectTreeStore::commit_migration(new.clone(), candidate, &StoreTicket::new()), ErrorCode::StorageFailed);
    drop(_hook);
    assert!(removed.load(Ordering::SeqCst));
    assert!(!new.exists());
    assert!(!old.exists());
    assert_eq!(names(new.parent().unwrap()), Vec::<OsString>::new());
}

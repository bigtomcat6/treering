mod common;
use treering_core::{git::{Runner, Budget, DiscoveryEnv, discover_git, discover_repo, revalidate_repo}, types::{ObjectFormat, ErrorCode}};

#[test]
fn empty_repo_is_not_not_repository() {
    let r = Runner::new();
    let g = discover_git(&r, &DiscoveryEnv { path: None, excluded: vec![] }, &Budget::rpc()).unwrap();
    // Portable proof that discovery selects the host's real system Git: the
    // selected path must be one of the canonical fixed candidates, not a
    // repository-local or fabricated executable. Hosted images may carry Git
    // in /usr/local/bin instead of /usr/bin, so the exact path is not pinned.
    let candidates: &[&str] = if cfg!(target_os = "linux") {
        &["/usr/local/bin/git", "/usr/bin/git"]
    } else {
        &["/opt/homebrew/bin/git", "/usr/local/bin/git", "/usr/bin/git"]
    };
    let expected = candidates
        .iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .collect::<Vec<_>>();
    assert!(!expected.is_empty(), "no fixed system Git candidate exists");
    assert!(expected.contains(&g.path), "discover_git selected a non-system path: {:?}; candidates: {expected:?}", g.path);
    let version = g.version.split('.').take(2).map(|part| part.parse::<u32>().unwrap()).collect::<Vec<_>>();
    assert!(version.as_slice() >= [2, 47].as_slice(), "discover_git returned Git older than 2.47: {}", g.version);
    let t = common::TestRepo::new(ObjectFormat::Sha1);
    let repo = t.repo(&r, &g);
    assert_eq!(repo.format, ObjectFormat::Sha1);
    revalidate_repo(&r, &g, &repo, &Budget::rpc()).unwrap();
    let outside = common::TestRepo::empty();
    assert_eq!(discover_repo(&r, &g, &outside.root, &Budget::rpc()).unwrap_err().code, ErrorCode::NotRepository);
}

fn git()->treering_core::git::GitExec {
    discover_git(&Runner::new(),&DiscoveryEnv {path:None,excluded:vec![]},&Budget::rpc()).unwrap()
}
#[test]
fn sha256_unborn_and_inside_directory_are_valid() {
    let r=Runner::new();let g=git();let t=common::TestRepo::new(ObjectFormat::Sha256);
    t.write(b"dir/file",b"hello");
    let repo=discover_repo(&r,&g,&t.root.join("dir"),&Budget::rpc()).unwrap();
    assert_eq!(repo.root,t.root);assert_eq!(repo.format,ObjectFormat::Sha256);assert!(!repo.shallow);
    assert_eq!(t.commit("fixture").len(),64);
}
#[test]
fn linked_worktree_and_raw_byte_roots_are_preserved() {
    use std::os::unix::ffi::OsStringExt;
    let r=Runner::new();let g=git();let t=common::TestRepo::new(ObjectFormat::Sha1);
    t.write(b"file",b"hello");t.commit("first");
    let owner=common::TestRepo::empty();
    for name in ["中文 空格\n\n".as_bytes(),b"literal-\\xFF\n"] {
        let path=owner.root.join(std::ffi::OsString::from_vec(name.to_vec()));
        t.git_bytes(&["worktree".into(),"add".into(),"--detach".into(),path.clone().into_os_string()]);
        let repo=discover_repo(&r,&g,&path,&Budget::rpc()).unwrap();
        assert_eq!(repo.root,std::fs::canonicalize(&path).unwrap());assert_ne!(repo.git_dir,repo.common_dir);
        assert_eq!(repo.common_dir,t.root.join(".git"));revalidate_repo(&r,&g,&repo,&Budget::rpc()).unwrap();
    }
}
#[test]
fn bare_is_unsupported_and_missing_path_is_unavailable() {
    let r=Runner::new();let g=git();let t=common::TestRepo::empty();t.git(&["init","--bare"]);
    assert_eq!(discover_repo(&r,&g,&t.root,&Budget::rpc()).unwrap_err().code,ErrorCode::UnsupportedRepo);
    assert_eq!(discover_repo(&r,&g,&t.root.join("missing"),&Budget::rpc()).unwrap_err().code,ErrorCode::RepoUnavailable);
}
#[test]
fn unavailable_metadata_does_not_become_empty_or_not_repository() {
    let r=Runner::new();let g=git();let t=common::TestRepo::new(ObjectFormat::Sha1);let repo=t.repo(&r,&g);
    std::fs::rename(t.root.join(".git"),t.root.join("saved-git")).unwrap();
    let e=revalidate_repo(&r,&g,&repo,&Budget::rpc()).unwrap_err();
    assert_eq!(e.code,ErrorCode::RepoUnavailable);
}
#[test]
fn metadata_identity_replacement_is_rejected() {
    let r=Runner::new();let g=git();let t=common::TestRepo::new(ObjectFormat::Sha1);let repo=t.repo(&r,&g);
    std::fs::rename(t.root.join(".git"),t.root.join("saved-git")).unwrap();t.git(&["init"]);
    assert_eq!(revalidate_repo(&r,&g,&repo,&Budget::rpc()).unwrap_err().code,ErrorCode::RepositoryChanged);
}
#[test]
fn missing_worktree_link_invalidates_registered_repository() {
    let r=Runner::new();let g=git();let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"file",b"hello");t.commit("first");
    let owner=common::TestRepo::empty();let path=owner.root.join("linked");
    t.git_bytes(&["worktree".into(),"add".into(),"--detach".into(),path.clone().into_os_string()]);
    let repo=discover_repo(&r,&g,&path,&Budget::rpc()).unwrap();std::fs::remove_file(path.join(".git")).unwrap();
    assert_eq!(revalidate_repo(&r,&g,&repo,&Budget::rpc()).unwrap_err().code,ErrorCode::RepoUnavailable);
}
#[test]
fn repository_io_error_is_not_not_repository() {
    let r=Runner::new();let g=git();let t=common::TestRepo::empty();t.write(b".git",b"gitdir: /nonexistent-fixture-metadata\n");
    assert_eq!(discover_repo(&r,&g,&t.root,&Budget::rpc()).unwrap_err().code,ErrorCode::GitFailed);
}

fn executable(t:&common::TestRepo,name:&str,body:&str)->std::path::PathBuf {
    // Write through the shared fixture helper: the test process must not hold
    // the executable's write descriptor, or a concurrent fork could inherit it
    // and a later execve would fail with ETXTBSY. See
    // fixture_executable_writes_exact_content_and_mode.
    t.executable_mode(name.as_bytes(),format!("#!{}\n{body}\n",common::node_binary().display()).as_bytes(),0o700)
}

#[test]
fn fixture_executable_writes_exact_content_and_mode() {
    use std::os::unix::fs::PermissionsExt;
    let t=common::TestRepo::empty();
    let body=b"#!/bin/sh\nprintf 'fixture-ok\\n'\n";
    let p=t.executable(b"probe/nested",body);
    assert_eq!(std::fs::read(&p).unwrap(),body.to_vec());
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode()&0o777,0o755);
    let out=std::process::Command::new(&p).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout),"fixture-ok\n");
}

#[test]
fn node_fixture_executable_writes_exact_content_and_mode() {
    use std::os::unix::fs::PermissionsExt;
    let t=common::TestRepo::empty();
    let body="console.log('ok');";
    let p=executable(&t,"probe/run",body);
    let expected=format!("#!{}\n{body}\n",common::node_binary().display());
    assert_eq!(std::fs::read(&p).unwrap(),expected.as_bytes());
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode()&0o777,0o700);
    let out=std::process::Command::new(&p).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(),"ok");
}

#[cfg(target_os = "linux")]
#[test]
fn fixture_executable_survives_concurrent_forks() {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
    let t=common::TestRepo::empty();
    let stop=Arc::new(AtomicBool::new(false));
    // A forker keeps short-lived children in flight; each child inherits the
    // caller's descriptor table from fork until its own exec. Concurrent forks
    // model product spawns and other tests in the same process.
    let forker=std::thread::spawn({
        let stop=stop.clone();
        move || {
            let mut children=Vec::new();
            while !stop.load(Ordering::Relaxed) {
                if let Ok(child)=std::process::Command::new("/bin/sh").args(["-c","/bin/sleep 0.2; exec /bin/true"]).spawn() {
                    children.push(child);
                }
                if children.len()>=32 {let mut oldest=children.remove(0);let _=oldest.kill();let _=oldest.wait();}
            }
            for mut child in children {let _=child.kill();let _=child.wait();}
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(30));
    let mut body=b"#!/bin/sh\n".to_vec();
    for _ in 0..2_000_000 {body.extend_from_slice(b"true\n");} // ~10MB write window
    body.extend_from_slice(b"exit 0\n");
    let mut failures=0;
    for n in 0..5 {
        let p=t.executable(format!("probe-{n}").as_bytes(),&body);
        match std::process::Command::new(&p).output() {
            Ok(output) if output.status.success()=>{}
            Ok(output)=>panic!("unexpected status {output:?}"),
            Err(e)=>{if e.kind()==std::io::ErrorKind::ExecutableFileBusy {failures+=1;} else {panic!("fixture exec failed: {e}");}}
        }
    }
    stop.store(true,Ordering::Relaxed);
    forker.join().unwrap();
    assert_eq!(failures,0,"executable fixture inherited a write descriptor");
}
#[test]
fn finder_probes_at_most_five_in_root_and_reports_old_or_unavailable() {
    let t=common::TestRepo::empty();
    let mut dirs=Vec::new();
    for i in 0..7 {
        let dir=t.root.join(format!("candidate{i}"));
        let marker=dir.join("probed");
        executable(&t,&format!("candidate{i}/git"),&format!("import fs from 'node:fs'; fs.writeFileSync({}, process.cwd()+'|'+process.argv.slice(2).join(',')); console.log('git version 2.46.9');",serde_json::to_string(&marker).unwrap()));
        dirs.push(dir);
    }
    let env=DiscoveryEnv {path:Some(std::env::join_paths(&dirs).unwrap()),excluded:vec!["/opt/homebrew".into(),"/usr".into()]};
    assert_eq!(discover_git(&Runner::new(),&env,&Budget::rpc()).unwrap_err().code,ErrorCode::GitUnsupported);
    for (i,d) in dirs.iter().enumerate() { if i<5 {assert_eq!(std::fs::read_to_string(d.join("probed")).unwrap(),"/|--version");} else {assert!(!d.join("probed").exists());} }
    // Existing but not executable is unavailable, never missing or old-version success.
    t.write(b"broken/git",b"not executable");
    let env=DiscoveryEnv {path:Some(t.root.join("broken").into_os_string()),excluded:env.excluded};
    assert_eq!(discover_git(&Runner::new(),&env,&Budget::rpc()).unwrap_err().code,ErrorCode::GitUnavailable);
}
#[test]
fn candidate_symlinks_are_deduplicated_and_chosen_repo_is_excluded() {
    use std::os::unix::fs::symlink;
    let t=common::TestRepo::empty();
    let p=executable(&t,"chosen/git","console.log('git version 2.47.1');");
    std::fs::create_dir(t.root.join("alias")).unwrap();symlink(&p,t.root.join("alias/git")).unwrap();
    let path=Some(std::env::join_paths([t.root.join("alias"),t.root.join("chosen"),std::path::PathBuf::from("relative"),std::path::PathBuf::from("")]).unwrap());
    let env=DiscoveryEnv {path:path.clone(),excluded:vec!["/opt/homebrew".into(),"/usr".into()]};
    let g=discover_git(&Runner::new(),&env,&Budget::rpc()).unwrap();assert_eq!(g.path,p);
    let env=DiscoveryEnv {path,excluded:vec!["/opt/homebrew".into(),"/usr".into(),t.root.join("chosen")]};
    assert_eq!(discover_git(&Runner::new(),&env,&Budget::rpc()).unwrap_err().code,ErrorCode::GitMissing);
}
#[test]
fn candidate_inside_repo_cannot_escape_exclusion_via_symlink() {
    use std::os::unix::fs::symlink;
    let t=common::TestRepo::empty();let p=executable(&t,"safe/git","console.log('git version 2.47.1');");
    let chosen=t.root.join("chosen");std::fs::create_dir(&chosen).unwrap();symlink(p,chosen.join("git")).unwrap();
    let env=DiscoveryEnv {path:Some(chosen.clone().into_os_string()),excluded:vec!["/opt/homebrew".into(),"/usr".into(),chosen]};
    assert_eq!(discover_git(&Runner::new(),&env,&Budget::rpc()).unwrap_err().code,ErrorCode::GitMissing);
}
#[test]
fn canonical_duplicate_candidate_is_probed_only_once() {
    use std::os::unix::fs::symlink;
    let t=common::TestRepo::empty();let marker=t.root.join("count");
    let p=executable(&t,"safe/git",&format!("import fs from 'node:fs';fs.appendFileSync({}, 'x');console.log('git version 2.46.9');",serde_json::to_string(&marker).unwrap()));
    let mut dirs=Vec::new();
    for i in 0..7 {let dir=t.root.join(format!("alias{i}"));std::fs::create_dir(&dir).unwrap();symlink(&p,dir.join("git")).unwrap();dirs.push(dir);}
    let env=DiscoveryEnv {path:Some(std::env::join_paths(dirs).unwrap()),excluded:vec!["/opt/homebrew".into(),"/usr".into()]};
    assert_eq!(discover_git(&Runner::new(),&env,&Budget::rpc()).unwrap_err().code,ErrorCode::GitUnsupported);
    assert_eq!(std::fs::read(marker).unwrap(),b"x");
}
#[test]
fn repository_checks_share_aggregate_budget() {
    let t=common::TestRepo::empty();
    let p=executable(&t,"fake-git",&format!("setTimeout(() => console.log(process.argv.includes('--is-bare-repository') ? 'false' : {}), 200);",serde_json::to_string(&t.root).unwrap()));
    let g=treering_core::git::GitExec {path:p,version:"2.47.1".into()};
    let b=Budget::with_duration(std::time::Duration::from_millis(450));
    assert_eq!(discover_repo(&Runner::new(),&g,&t.root,&b).unwrap_err().code,ErrorCode::Timeout);
}
#[test]
fn ownership_and_permission_failures_are_distinct() {
    let t=common::TestRepo::empty();
    for message in ["fatal: detected dubious ownership in repository at '/fixture'", "fatal: cannot read config: Permission denied"] {
        let p=executable(&t,"fake-git",&format!("console.error({});process.exit(128);",serde_json::to_string(message).unwrap()));
        let g=treering_core::git::GitExec {path:p,version:"2.47.1".into()};
        let e=discover_repo(&Runner::new(),&g,&t.root,&Budget::rpc()).unwrap_err();assert_eq!(e.code,ErrorCode::PermissionDenied);assert!(e.message.contains(message));
    }
}
#[test]
fn fixture_write_rejects_symlink_escape_before_creating_directories() {
    use std::os::unix::fs::symlink;
    let t=common::TestRepo::empty();let other=common::TestRepo::empty();symlink(&other.root,t.root.join("escape")).unwrap();
    assert!(std::panic::catch_unwind(||t.write(b"escape/new/file",b"no")).is_err());
    assert!(!other.root.join("new").exists());
}

#[test]
fn real_unreadable_head_is_not_not_repository() {
    use std::os::unix::fs::PermissionsExt;
    let t=common::TestRepo::new(ObjectFormat::Sha1);let head=t.root.join(".git/HEAD");
    let permissions=std::fs::metadata(&head).unwrap().permissions();
    struct Restore(std::path::PathBuf,std::fs::Permissions);
    impl Drop for Restore {fn drop(&mut self) {std::fs::set_permissions(&self.0,self.1.clone()).unwrap();}}
    let restore=Restore(head.clone(),permissions);
    std::fs::set_permissions(&head,std::fs::Permissions::from_mode(0)).unwrap();
    assert_eq!(std::fs::read(&head).unwrap_err().kind(),std::io::ErrorKind::PermissionDenied);
    let e=discover_repo(&Runner::new(),&git(),&t.root,&Budget::rpc()).unwrap_err();
    drop(restore);
    assert_eq!(e.code,ErrorCode::PermissionDenied,"{e:?}");
    t.repo(&Runner::new(),&git());let root=t.root.clone();drop(t);assert!(!root.exists());
}

#[test]
fn real_corrupt_metadata_is_not_not_repository() {
    for name in ["HEAD","objects","refs"] {
        let t=common::TestRepo::new(ObjectFormat::Sha1);
        let p=t.root.join(".git").join(name);let saved=t.root.join("saved-metadata");
        std::fs::rename(&p,&saved).unwrap();std::fs::write(&p,b"corrupt fixture\n").unwrap();
        // Also exercise ancestor discovery from an internal directory.
        t.write(b"inside/file",b"fixture");
        let e=discover_repo(&Runner::new(),&git(),&t.root.join("inside"),&Budget::rpc()).unwrap_err();
        std::fs::remove_file(&p).unwrap();std::fs::rename(saved,p).unwrap();
        assert_eq!(e.code,ErrorCode::GitFailed,"{name}: {e:?}");
        t.repo(&Runner::new(),&git());let root=t.root.clone();drop(t);assert!(!root.exists());
    }
}

#[test]
fn fixture_version_probes_clear_injected_git_environment() {
    let owner=common::TestRepo::empty();owner.write(b"sentinel",b"unchanged\n");
    let sentinel=owner.root.join("sentinel");
    let out=std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact","fixture_version_environment_child","--nocapture"])
        .env("FIXTURE_ENV_CHILD","1").env("GIT_TRACE",&sentinel)
        .env("GIT_TRACE2",&sentinel).env("GIT_TRACE2_EVENT",&sentinel).env("GIT_TRACE2_PERF",&sentinel)
        .env("GIT_DIR",owner.root.join("not-a-repo"))
        .env("GIT_CONFIG_COUNT","1").env("GIT_CONFIG_KEY_0","core.hooksPath").env("GIT_CONFIG_VALUE_0",&owner.root)
        .output().unwrap();
    assert!(out.status.success(),"{} {}",String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read(sentinel).unwrap(),b"unchanged\n");
    let root=owner.root.clone();drop(owner);assert!(!root.exists());
}

#[test]
fn fixture_version_environment_child() {
    common::git_binary();
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"file",b"fixture");t.commit("fixture");
    if std::env::var_os("FIXTURE_ENV_CHILD").is_some() {assert!(std::env::var_os("GIT_TRACE").is_some());}
}

#[test]
fn fixture_rejects_separate_git_dir_equals_before_writes() {
    let t=common::TestRepo::empty();let other=common::TestRepo::empty();other.write(b"sentinel",b"unchanged");
    let option=format!("--separate-git-dir={}",other.root.join("redirected").display());
    let rejected=std::panic::catch_unwind(||t.git(&["init",&option])).is_err();
    assert!(!other.root.join("redirected").exists(),"guard allowed redirected metadata writes");
    assert_eq!(std::fs::read(other.root.join("sentinel")).unwrap(),b"unchanged");
    assert!(rejected);
}

#[test]
fn fixture_rejects_git_redirect_option_abbreviation() {
    let t=common::TestRepo::empty();let other=common::TestRepo::empty();
    let option=format!("--separate-git-di={}",other.root.join("redirected").display());
    let rejected=std::panic::catch_unwind(||t.git(&["init",&option])).is_err();
    assert!(!other.root.join("redirected").exists(),"Git accepts abbreviated redirect options");
    assert!(rejected);
}

#[test]
fn existing_git_marker_is_not_repository_validity() {
    let t=common::TestRepo::empty();std::fs::create_dir(t.root.join(".git")).unwrap();
    assert_eq!(discover_repo(&Runner::new(),&git(),&t.root,&Budget::rpc()).unwrap_err().code,ErrorCode::GitFailed);
}

#[test]
fn real_corrupt_bare_head_is_not_not_repository() {
    let t=common::TestRepo::empty();t.git(&["init","--bare"]);
    let head=t.root.join("HEAD");let bytes=std::fs::read(&head).unwrap();
    std::fs::write(&head,b"corrupt fixture\n").unwrap();
    let e=discover_repo(&Runner::new(),&git(),&t.root,&Budget::rpc()).unwrap_err();
    std::fs::write(head,bytes).unwrap();assert_eq!(e.code,ErrorCode::GitFailed,"{e:?}");
    assert_eq!(discover_repo(&Runner::new(),&git(),&t.root,&Budget::rpc()).unwrap_err().code,ErrorCode::UnsupportedRepo);
}

#[test]
fn fixture_linked_and_bare_metadata_remain_usable_for_writes() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"file",b"fixture");t.commit("first");
    let linked=common::TestRepo::empty();
    t.git_bytes(&["worktree".into(),"add".into(),"--detach".into(),linked.root.clone().into_os_string()]);
    linked.write(b"file",b"linked");assert_eq!(linked.commit("linked fixture").len(),40);
    let bare=common::TestRepo::empty();bare.git(&["init","--bare"]);
    bare.git(&["config","fixture.local","true"]);assert_eq!(bare.git(&["config","fixture.local"]),"true");
}

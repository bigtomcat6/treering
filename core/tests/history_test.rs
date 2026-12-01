mod common;
use treering_core::{git::{Runner,Budget,GitExec,Repo,DiscoveryEnv,discover_git,read_refs,history_roots,read_history,parse_log,display_bytes},types::{ObjectFormat,PathEncoding,HeadKind,ErrorCode}};

fn setup(t:&common::TestRepo)->(Runner,GitExec,Repo) {
    let r=Runner::new();
    let g=discover_git(&r,&DiscoveryEnv{path:std::env::var_os("PATH"),excluded:vec![]},&Budget::rpc()).unwrap();
    let repo=t.repo(&r,&g); (r,g,repo)
}
#[test]
fn sentinel_and_detached_root_are_correct() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a",b"one\n"); let root=t.commit("root");
    for i in 0..350 {t.git(&["commit","--allow-empty","-m",&format!("c{i}")]);}
    let (r,g,repo)=setup(&t); let b=Budget::rpc();
    let snapshot=read_refs(&r,&g,&repo,&b).unwrap();
    let roots=history_roots(&snapshot,None,true).unwrap();
    let p=read_history(&r,&g,&repo,&roots,300,&b).unwrap();
    assert_eq!(p.requested_count,300); assert_eq!(p.commits.len(),300); assert!(p.more);
    let end=read_history(&r,&g,&repo,&roots,400,&b).unwrap();
    assert_eq!(end.commits.len(),351); assert!(!end.more);
    assert_eq!(end.commits.last().unwrap().hash,root);
    assert!(end.commits.last().unwrap().parent_hashes.is_empty());
    assert!(end.commits.iter().all(|c|c.refs.is_empty()));
    assert_eq!(p.commits,end.commits[..300]);
}
#[test]
fn display_bytes_is_reversible_and_keeps_encoding() {
    let cases:[(&[u8],&str,PathEncoding);7]=[
        ("分支🌿".as_bytes(),"分支🌿",PathEncoding::Utf8),
        (b"\xe5\x88\x86\xff","分\\xFF",PathEncoding::EscapedBytes),
        (b"\xff","\\xFF",PathEncoding::EscapedBytes),
        (b"\\xFF","\\\\xFF",PathEncoding::Utf8),
        (b"\\","\\\\",PathEncoding::Utf8),
        (b"\n\r\t\0\x1b","\\n\\r\\t\\u{0}\\u{1B}",PathEncoding::Utf8),
        ("a\u{85}b".as_bytes(),"a\\u{85}b",PathEncoding::Utf8),
    ];
    let mut seen=std::collections::HashSet::new();
    for (raw,want,encoding) in cases {let (text,mark)=display_bytes(raw);assert_eq!(text,want);assert_eq!(mark,encoding);assert!(seen.insert(text));}
}
#[test]
fn ref_names_keep_raw_bytes() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");let tip=t.commit("root");
    // APFS cannot create every loose byte-name. The owned packed metadata is read by real Git.
    let mut packed=b"# pack-refs with: sorted\n".to_vec();
    packed.extend_from_slice(format!("{tip} refs/heads/").as_bytes());packed.extend_from_slice(b"\xff\n");
    t.write(b".git/packed-refs",&packed);
    let (r,g,repo)=setup(&t);let b=Budget::rpc();let s=read_refs(&r,&g,&repo,&b).unwrap();
    assert!(s.refs.iter().any(|x|x.raw_name==b"refs/heads/\xff"),"real for-each-ref must preserve the original invalid ref-name byte");
    let native=s.refs.iter().find(|x|x.raw_name==b"refs/heads/\xff").unwrap();
    assert_eq!(native.name,"\\xFF");
    assert_eq!(history_roots(&s,Some(&native.raw_name),false).unwrap(),vec![tip.clone()]);
    let p=read_history(&r,&g,&repo,&history_roots(&s,Some(&native.raw_name),false).unwrap(),300,&b).unwrap();
    assert_eq!(p.commits[0].hash,tip);
    assert!(history_roots(&s,Some(native.name.as_bytes()),true).is_err());
}
#[test]
fn detached_orphan_and_selected_branch_roots() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one");let main=t.commit("root");
    let branch=t.git(&["symbolic-ref","HEAD"]);
    t.git(&["checkout","--orphan","orphan"]);let orphan=t.commit("orphan");
    t.git(&["checkout","--detach"]);t.git(&["commit","--allow-empty","-m","detached"]);let detached=t.oid("HEAD");
    let (r,g,repo)=setup(&t);let s=read_refs(&r,&g,&repo,&Budget::rpc()).unwrap();
    assert_eq!(s.head.kind,HeadKind::Detached);assert_eq!(s.head.oid,Some(detached.clone()));
    let roots=history_roots(&s,None,false).unwrap();assert!(roots.contains(&main)&&roots.contains(&orphan)&&roots.contains(&detached));
    assert_eq!(history_roots(&s,Some(branch.as_bytes()),false).unwrap(),vec![main]);
    let all=read_history(&r,&g,&repo,&roots,300,&Budget::rpc()).unwrap();
    assert_eq!(all.commits.len(),3);assert!(all.commits.iter().any(|c|c.hash==detached));
    let selected=history_roots(&s,Some(branch.as_bytes()),false).unwrap();
    assert_eq!(read_history(&r,&g,&repo,&selected,300,&Budget::rpc()).unwrap().commits.len(),1);
    assert_eq!(history_roots(&s,Some(b"refs/heads/absent"),true).unwrap_err().code,ErrorCode::InvalidRef);
}
#[test]
fn tags_remotes_aliases_and_noncommit_objects() {
    for format in [ObjectFormat::Sha1,ObjectFormat::Sha256] {
        let t=common::TestRepo::new(format);t.write(b"a",b"one");let tip=t.commit("正文🌿");
        t.git(&["tag","light"]);t.git(&["tag","-a","annotated","-m","tag"]);
        t.git(&["tag","-a","nested","annotated","-m","nested"]);
        let tree=t.oid("HEAD^{tree}");t.git(&["tag","-a","tree",&tree,"-m","tree"]);
        t.git(&["checkout","--orphan","remote-only"]);let remote=t.commit("remote");
        t.git(&["update-ref","refs/remotes/origin/topic",&remote]);
        t.git(&["symbolic-ref","refs/remotes/origin/HEAD","refs/remotes/origin/topic"]);
        t.git(&["checkout","--detach",&tip]);t.git(&["branch","-D","remote-only"]);
        t.git(&["update-ref","refs/stash",&remote]);t.git(&["update-ref","refs/replace/ignored",&remote]);
        let (r,g,repo)=setup(&t);let b=Budget::rpc();let s=read_refs(&r,&g,&repo,&b).unwrap();
        assert_eq!(s.refs.iter().filter(|x|x.raw_name.starts_with(b"refs/tags/")).count(),4);
        for name in [b"refs/tags/light".as_slice(),b"refs/tags/annotated",b"refs/tags/nested"] {assert_eq!(s.refs.iter().find(|x|x.raw_name==name).unwrap().commit_oid,Some(tip.clone()));}
        assert_eq!(s.refs.iter().find(|x|x.raw_name==b"refs/tags/tree").unwrap().commit_oid,None);
        assert!(s.warnings.iter().any(|w|w.code=="nonCommitTags"));
        let off=history_roots(&s,None,false).unwrap();assert_eq!(off,vec![tip.clone()]);
        let on=history_roots(&s,None,true).unwrap();assert_eq!(on.len(),2);assert!(on.contains(&remote));
        assert!(history_roots(&s,Some(b"refs/remotes/origin/HEAD"),true).is_err());
        assert!(history_roots(&s,Some(b"refs/remotes/origin/topic"),false).is_err());
        assert!(history_roots(&s,Some(b"refs/tags/light"),true).is_err());
        let p=read_history(&r,&g,&repo,&off,300,&b).unwrap();assert_eq!(p.commits.len(),1);assert_eq!(p.commits[0].message,"正文🌿");
    }
}
#[test]
fn unborn_is_normal_even_with_only_tags_or_remotes() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let (r,g,repo)=setup(&t);
    let empty=read_refs(&r,&g,&repo,&Budget::rpc()).unwrap();assert_eq!(empty.head.kind,HeadKind::Unborn);assert!(empty.head.oid.is_none());
    assert!(history_roots(&empty,None,true).unwrap().is_empty());
    assert!(read_history(&r,&g,&repo,&[],300,&Budget::rpc()).unwrap().commits.is_empty());
    t.write(b"a",b"one");let tip=t.commit("root");let branch=t.git(&["symbolic-ref","HEAD"]);
    t.git(&["tag","only"]);t.git(&["update-ref","refs/remotes/origin/only",&tip]);t.git(&["update-ref","-d",&branch]);
    let s=read_refs(&r,&g,&repo,&Budget::rpc()).unwrap();assert_eq!(s.head.kind,HeadKind::Unborn);
    assert_eq!(history_roots(&s,None,true).unwrap(),vec![tip]);
}
#[test]
fn merge_preserves_every_parent_and_sha256() {
    for format in [ObjectFormat::Sha1,ObjectFormat::Sha256] {
        let t=common::TestRepo::new(format);t.write(b"a",b"one");t.commit("root");let branch=t.git(&["symbolic-ref","--short","HEAD"]);
        t.git(&["checkout","-b","side"]);t.git(&["commit","--allow-empty","-m","side"]);let side=t.oid("HEAD");
        t.git(&["checkout",&branch]);t.git(&["commit","--allow-empty","-m","main"]);let main=t.oid("HEAD");
        t.git(&["merge","--no-ff","side","-m","merge"]);
        let (r,g,repo)=setup(&t);let b=Budget::rpc();let s=read_refs(&r,&g,&repo,&b).unwrap();
        let p=read_history(&r,&g,&repo,&history_roots(&s,None,true).unwrap(),300,&b).unwrap();
        assert_eq!(p.commits.len(),4);assert_eq!(p.commits[0].parent_hashes,vec![main,side]);assert!(p.commits.last().unwrap().parent_hashes.is_empty());
    }
}
#[test]
fn six_nul_framing_rejects_partial_success_oids_and_dates() {
    for (format,width) in [(ObjectFormat::Sha1,40),(ObjectFormat::Sha256,64)] {
        let oid="a".repeat(width);let record=format!("{oid}\0\0作者\0email\0-1\0subject\0").into_bytes();
        let nodes=parse_log(&record,format).unwrap();assert_eq!(nodes.len(),1);assert!(nodes[0].parent_hashes.is_empty());assert_eq!(nodes[0].date,-1);
        for bad in [record[..record.len()-1].to_vec(),[record.clone(),b"extra\0".to_vec()].concat(),format!("abcd\0\0a\0e\0one\0s\0").into_bytes(),format!("{oid}\0short\0a\0e\01\0s\0").into_bytes(),format!("{oid}\0\0a\0e\09007199254740992\0s\0").into_bytes(),format!("{oid}\0\0a\0e\08640000000001\0s\0").into_bytes()] {assert!(parse_log(&bad,format).is_err(),"must reject {bad:?}");}
    }
    assert!(parse_log(b"",ObjectFormat::Sha1).unwrap().is_empty());
    assert!(parse_log(b"\0",ObjectFormat::Sha1).is_err());
}
#[test]
fn broken_head_and_missing_objects_never_become_empty() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let (r,g,repo)=setup(&t);
    t.write(b".git/HEAD",b"broken\n");assert!(read_refs(&r,&g,&repo,&Budget::rpc()).is_err());
    t.write(b".git/HEAD",b"ref: refs/heads/main\n");
    t.write(b".git/refs/heads/main",format!("{}\n","a".repeat(40)).as_bytes());
    assert_eq!(read_refs(&r,&g,&repo,&Budget::rpc()).unwrap_err().code,ErrorCode::MissingObject);
    assert_eq!(read_history(&r,&g,&repo,&["a".repeat(40)],300,&Budget::rpc()).unwrap_err().code,ErrorCode::MissingObject);
    assert_eq!(read_history(&r,&g,&repo,&["HEAD^".into()],300,&Budget::rpc()).unwrap_err().code,ErrorCode::InvalidOid);
    assert_eq!(read_history(&r,&g,&repo,&[],2001,&Budget::rpc()).unwrap_err().code,ErrorCode::InvalidRequest);
}
#[test]
fn removed_tag_target_and_noncommit_root_fail() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one");let tip=t.commit("root");t.git(&["tag","-a","annotated","-m","tag"]);
    let tree=t.oid("HEAD^{tree}");let (r,g,repo)=setup(&t);
    assert_eq!(read_history(&r,&g,&repo,&[tree],300,&Budget::rpc()).unwrap_err().code,ErrorCode::InvalidOid);
    // Loose objects are read-only files; remove the owned object instead of truncating it.
    t.remove_loose_object(&tip);
    assert_eq!(read_refs(&r,&g,&repo,&Budget::rpc()).unwrap_err().code,ErrorCode::MissingObject);
}
#[test]
fn all_queries_consume_the_callers_budget() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let (r,g,repo)=setup(&t);let b=Budget::with_duration(std::time::Duration::ZERO);
    assert_eq!(read_refs(&r,&g,&repo,&b).unwrap_err().code,ErrorCode::Timeout);
    assert_eq!(read_history(&r,&g,&repo,&[],300,&b).unwrap_err().code,ErrorCode::Timeout);
}
#[test]
fn local_symbolic_branch_is_not_a_remote_head_alias() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one");let tip=t.commit("root");let branch=t.git(&["symbolic-ref","HEAD"]);
    t.git(&["symbolic-ref","refs/heads/alias",&branch]);
    let (r,g,repo)=setup(&t);let s=read_refs(&r,&g,&repo,&Budget::rpc()).unwrap();
    assert_eq!(history_roots(&s,Some(b"refs/heads/alias"),false).unwrap(),vec![tip]);
}
#[test]
fn snapshot_changes_between_real_queries_fail_atomically() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one");let old=t.commit("root");let branch=t.git(&["symbolic-ref","HEAD"]);
    t.git(&["commit","--allow-empty","-m","new"]);let new=t.oid("HEAD");t.git(&["update-ref",&branch,&old]);
    let (r,g,repo)=setup(&t);
    // A barrier wrapper delegates *every query* to real Git without synthesizing output.
    // Only this test thread performs the synchronized, guarded fixture ref write.
    let marker=t.root.join("batch-returned");let done=t.root.join("ref-moved");
    let script=format!("#!{}\nconst fs=require('node:fs'),cp=require('node:child_process');\nconst a=process.argv.slice(2);const o=cp.spawnSync({},a,{{input:fs.readFileSync(0),env:process.env,maxBuffer:10*1024*1024}});\nif(a.includes('--batch-check')){{fs.writeFileSync({},'ready');const end=Date.now()+3000;while(!fs.existsSync({})){{if(Date.now()>end)process.exit(99);Atomics.wait(new Int32Array(new SharedArrayBuffer(4)),0,0,5);}}}}\nprocess.stdout.write(o.stdout);process.stderr.write(o.stderr);process.exit(o.status??98);\n",common::node_binary().display(),serde_json::to_string(&g.path).unwrap(),serde_json::to_string(&marker).unwrap(),serde_json::to_string(&done).unwrap());
    // Written by the fixture helper so no concurrent fork can inherit a write
    // descriptor and make the exec fail with ETXTBSY.
    let wrapper=t.executable_mode(b"git-barrier",script.as_bytes(),0o700);
    let exec=GitExec{path:wrapper,version:g.version};
    let worker=std::thread::spawn(move||read_refs(&r,&exec,&repo,&Budget::rpc()));
    let deadline=std::time::Instant::now()+std::time::Duration::from_secs(3);
    while !marker.exists(){assert!(std::time::Instant::now()<deadline);std::thread::sleep(std::time::Duration::from_millis(5));}
    t.git(&["update-ref",&branch,&new]);t.write(b"ref-moved",b"done");
    assert_eq!(worker.join().unwrap().unwrap_err().code,ErrorCode::RepositoryChanged);
}
#[test]
fn history_reads_do_not_write_fixture_metadata_or_worktree() {
    fn inventory(root:&std::path::Path)->std::collections::BTreeMap<std::path::PathBuf,Vec<u8>> {
        fn walk(base:&std::path::Path,dir:&std::path::Path,files:&mut std::collections::BTreeMap<std::path::PathBuf,Vec<u8>>) {
            for item in std::fs::read_dir(dir).unwrap() {
                let p=item.unwrap().path();assert!(!p.is_symlink());
                if p.is_dir(){walk(base,&p,files);}else{files.insert(p.strip_prefix(base).unwrap().to_path_buf(),std::fs::read(&p).unwrap());}
            }
        }
        let mut files=std::collections::BTreeMap::new();walk(root,root,&mut files);files
    }
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one");t.commit("root");t.git(&["tag","-a","annotated","-m","tag"]);t.write(b"untracked",b"keep");
    let (r,g,repo)=setup(&t);let before=inventory(&t.root);let status=t.git(&["status","--porcelain"]);
    let b=Budget::rpc();let s=read_refs(&r,&g,&repo,&b).unwrap();let roots=history_roots(&s,None,true).unwrap();
    read_history(&r,&g,&repo,&roots,300,&b).unwrap();
    assert_eq!(before,inventory(&t.root));assert_eq!(status,t.git(&["status","--porcelain"]));
}
#[test]
fn broken_ref_diagnostics_and_shallow_history_are_not_silent() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one");t.commit("root");t.git(&["commit","--allow-empty","-m","tip"]);let tip=t.oid("HEAD");
    let (r,g,repo)=setup(&t);t.write(b".git/shallow",format!("{tip}\n").as_bytes());
    let s=read_refs(&r,&g,&repo,&Budget::rpc()).unwrap();assert!(s.shallow);assert!(s.warnings.iter().any(|w|w.code=="shallow"));
    let p=read_history(&r,&g,&repo,&history_roots(&s,None,true).unwrap(),300,&Budget::rpc()).unwrap();assert_eq!(p.commits.len(),1);assert_eq!(p.commits[0].hash,tip);
    // Git may omit this broken ref while exiting 0. The warning is a failure, not empty history.
    t.write(b".git/refs/heads/broken",b"not-an-oid\n");assert!(read_refs(&r,&g,&repo,&Budget::rpc()).is_err());
}

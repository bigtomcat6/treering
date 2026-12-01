mod common;
use std::ffi::OsString;
use treering_core::{git::{Runner,Budget,GitExec,Repo,RawSide,read_details,parse_raw,display_side,display_bytes,validate_tree_path},types::{ObjectFormat,ObjectKind,PathEncoding,ChangeStatus,ComparisonFrom,ErrorCode}};
fn context(t:&common::TestRepo)->(Runner,GitExec,Repo) {
    let r=Runner::new();let g=GitExec{path:common::git_binary(),version:"fixture >=2.47".into()};let repo=t.repo(&r,&g);(r,g,repo)
}
fn plumbing(t:&common::TestRepo,args:&[&str],input:&[u8])->String {
    String::from_utf8(t.git_input(&args.iter().map(OsString::from).collect::<Vec<_>>(),input)).unwrap().trim_end_matches('\n').into()
}
fn blob(t:&common::TestRepo,body:&[u8])->String {plumbing(t,&["hash-object","-w","--stdin"],body)}
fn tree(t:&common::TestRepo,entries:&[(&[u8],&str,&str)])->String {
    let mut bytes=Vec::new();for (path,mode,id) in entries {
        let kind=if *mode=="160000" {"commit"}else if *mode=="040000" {"tree"}else {"blob"};
        bytes.extend_from_slice(format!("{mode} {kind} {id}\t").as_bytes());bytes.extend_from_slice(path);bytes.push(0);
    }
    plumbing(t,&["mktree","-z","--missing"],&bytes)
}
fn commit(t:&common::TestRepo,tree:&str,parents:&[&str],body:&[u8])->String {
    let mut bytes=format!("tree {tree}\n").into_bytes();for p in parents {bytes.extend_from_slice(format!("parent {p}\n").as_bytes());}
    bytes.extend_from_slice(b"author Author <a@example.invalid> 1700000000 +0530\ncommitter Committer <c@example.invalid> 1700000001 -0700\ngpgsig ignored\n continuation\n\n");bytes.extend_from_slice(body);
    plumbing(t,&["hash-object","-w","-t","commit","--stdin"],&bytes)
}
#[test]
fn paths_are_byte_preserving() {
    let raw=RawSide{path:b"dir/\xff\\xFF\n__proto__".to_vec(),mode:"100644".into(),oid:"a".repeat(40),kind:ObjectKind::Blob};
    let side=display_side(&raw).unwrap();assert_eq!(side.path_encoding,PathEncoding::EscapedBytes);
    assert_eq!((side.display_path.clone(),side.path_encoding.clone()),display_bytes(&raw.path));
    assert_eq!(side.display_components,vec!["dir","\\xFF\\\\xFF\\n__proto__"]);assert_eq!(side.display_path,side.display_components.join("/"));
    assert_eq!(raw.path,b"dir/\xff\\xFF\n__proto__");
    for bad in [b"".as_slice(),b"../secret",b"/absolute",b"a//b",b"a/./b",b"a/../b",b"a/",b"a\0b"] {assert!(validate_tree_path(bad).is_err(),"{bad:?}");}
    assert!(validate_tree_path(b"good\\name").is_ok());
}
#[test]
fn root_merge_empty_and_true_parents() {
    for format in [ObjectFormat::Sha1,ObjectFormat::Sha256] {
        let t=common::TestRepo::new(format);let a=blob(&t,b"one\n");let b=blob(&t,b"two\n");
        let ta=tree(&t,&[(b"a","100644",&a)]);let tb=tree(&t,&[(b"a","100644",&a),(b"b","100644",&b)]);
        let root=commit(&t,&ta,&[],b"subject\n\nfull body\n");let other=commit(&t,&tb,&[&root],b"other");
        let merge=commit(&t,&tb,&[&root,&other],b"merge");let empty=commit(&t,&tb,&[&merge],b"empty");let (r,g,repo)=context(&t);
        let d=read_details(&r,&g,&repo,&root,&Budget::rpc()).unwrap();assert_eq!(d.comparison.from,ComparisonFrom::EmptyTree);assert_eq!(d.comparison.parent_index,None);
        assert!(d.commit.parents.is_empty());assert_eq!(d.commit.author,"Author");assert_eq!(d.commit.email,"a@example.invalid");assert_eq!(d.commit.committer,"Committer");assert_eq!(d.commit.date,1700000000);assert_eq!(d.commit.body,"subject\n\nfull body\n");
        assert_eq!(d.changes.len(),1);assert_eq!(d.changes[0].status,ChangeStatus::A);assert!(d.changes[0].from.is_none());assert_eq!(d.changes[0].additions,Some(1));
        let d=read_details(&r,&g,&repo,&merge,&Budget::rpc()).unwrap();assert_eq!(d.commit.parents,vec![root.clone(),other]);assert_eq!(d.comparison.from,ComparisonFrom::Commit{oid:root});assert_eq!(d.comparison.parent_index,Some(0));assert_eq!(d.changes.len(),1);assert_eq!(d.changes[0].to.as_ref().unwrap().path,b"b");
        assert!(read_details(&r,&g,&repo,&empty,&Budget::rpc()).unwrap().changes.is_empty());
        assert_eq!(read_details(&r,&g,&repo,&a,&Budget::rpc()).unwrap_err().code,ErrorCode::InvalidOid);
    }
}
#[test]
fn actual_raw_byte_rename_delete_type_binary_symlink_gitlink_and_mode() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let text=blob(&t,b"one\ntwo\n");let bin=blob(&t,b"\0binary");let link=blob(&t,b"/outside/never-read");let empty=tree(&t,&[]);let target=commit(&t,&empty,&[],b"gitlink target");
    let old=b"old\t\n\\\xff";let new=b"new\t\n\\\xff";let removed=blob(&t,b"removed\nsecond\n");let added=blob(&t,b"added distinct\n");
    // Unique rename source/destination: identical added/deleted blobs permit Git tie-breaking.
    let first=tree(&t,&[(old,"100644",&text),(b"delete","100644",&removed),(b"type","100644",&text),(b"mode","100644",&text)]);
    let second=tree(&t,&[(new,"100644",&text),(b"type","120000",&link),(b"mode","100755",&text),(b"binary","100644",&bin),(b"sub","160000",&target),(b"<img 'x'>","100644",&added),(b"__proto__","100644",&added),(b"\\xFF","100644",&added)]);
    let root=commit(&t,&first,&[],b"root");let next=commit(&t,&second,&[&root],b"next");let (r,g,repo)=context(&t);
    let d=read_details(&r,&g,&repo,&next,&Budget::rpc()).unwrap();
    let rename=d.changes.iter().find(|c|c.status==ChangeStatus::R).unwrap();assert_eq!(rename.from.as_ref().unwrap().path,old);assert_eq!(rename.to.as_ref().unwrap().path,new);assert_eq!(rename.similarity,Some(100));assert_eq!(rename.additions,Some(0));
    let delete=d.changes.iter().find(|c|c.status==ChangeStatus::D).unwrap();assert_eq!(delete.from.as_ref().unwrap().path,b"delete");assert!(delete.to.is_none());assert_eq!(delete.deletions,Some(2));
    let ty=d.changes.iter().find(|c|c.status==ChangeStatus::T).unwrap();assert_eq!(ty.to.as_ref().unwrap().mode,"120000");assert_eq!(ty.to.as_ref().unwrap().kind,ObjectKind::Blob);
    let binary=d.changes.iter().find(|c|c.to.as_ref().is_some_and(|s|s.path==b"binary")).unwrap();assert_eq!((binary.additions,binary.deletions),(None,None));
    let sub=d.changes.iter().find(|c|c.to.as_ref().is_some_and(|s|s.path==b"sub")).unwrap();assert_eq!(sub.to.as_ref().unwrap().kind,ObjectKind::Gitlink);assert_eq!(sub.to.as_ref().unwrap().mode,"160000");
    let mode=d.changes.iter().find(|c|c.to.as_ref().is_some_and(|s|s.path==b"mode")).unwrap();assert_eq!(mode.status,ChangeStatus::M);assert_eq!(mode.to.as_ref().unwrap().mode,"100755");assert_eq!((mode.additions,mode.deletions),(Some(0),Some(0)));
    for c in &d.changes {for s in [&c.from,&c.to].into_iter().flatten() {let display=display_side(s).unwrap();assert_eq!(display.display_path,display_bytes(&s.path).0);assert_eq!(display.display_components.join("/"),display.display_path);}}
    assert_eq!(display_side(rename.to.as_ref().unwrap()).unwrap().path_encoding,PathEncoding::EscapedBytes);
    assert!(!t.root.join("type").exists());
}
#[test]
fn metadata_encoding_bounds_and_shared_budget() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let tr=tree(&t,&[]);let oid=commit(&t,&tr,&[],b"bad\xff\n\nbody");let big=commit(&t,&tr,&[],&vec![b'x';1024*1024]);let (r,g,repo)=context(&t);
    let d=read_details(&r,&g,&repo,&oid,&Budget::rpc()).unwrap();assert!(d.commit.body.contains('\u{fffd}'));assert!(!d.warnings.is_empty());
    assert_eq!(read_details(&r,&g,&repo,&big,&Budget::rpc()).unwrap_err().code,ErrorCode::OutputLimit);
    let b=Budget::with_duration(std::time::Duration::ZERO);assert_eq!(read_details(&r,&g,&repo,&oid,&b).unwrap_err().code,ErrorCode::Timeout);
}
#[test]
fn shallow_parent_is_not_empty_tree() {
    let source=common::TestRepo::new(ObjectFormat::Sha1);source.write(b"a",b"one\n");source.commit("root");source.write(b"a",b"two\n");let tip=source.commit("tip");
    let shallow=common::TestRepo::empty();shallow.clone_shallow_from(&source);let (r,g,repo)=context(&shallow);assert!(repo.shallow);
    assert_eq!(read_details(&r,&g,&repo,&tip,&Budget::rpc()).unwrap_err().code,ErrorCode::MissingObject);
}
#[test]
fn raw_framing_status_modes_zeros_and_oid_width_are_strict() {
    for (format,width) in [(ObjectFormat::Sha1,40),(ObjectFormat::Sha256,64)] {
        let good=format!(":000000 100644 {} {} A\0tab\tname\n\\\0","0".repeat(width),"a".repeat(width));let parsed=parse_raw(good.as_bytes(),format).unwrap();assert_eq!(parsed.len(),1);assert_eq!(parsed[0].to.as_ref().unwrap().path,b"tab\tname\n\\");
        for bad in [good.trim_end_matches('\0').to_string(),good.replace(" A\0"," C100\0"),good.replace("100644","100648"),good.replace("000000","100644"),good.replace(&"a".repeat(width),&"a".repeat(width-1)),good.replace(" A\0"," R101\0"),good.replace(" A\0"," A50\0"),good.replace("tab\tname\n\\","../bad")] {assert_eq!(parse_raw(bad.as_bytes(),format).unwrap_err().code,ErrorCode::ParseError,"{bad:?}");}
    }
}
#[test]
fn target_attributes_not_worktree_control_numstat() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let text=blob(&t,b"line\n");let attr=blob(&t,b"a -diff\n");let tr=tree(&t,&[(b"a","100644",&text),(b".gitattributes","100644",&attr)]);let oid=commit(&t,&tr,&[],b"root");
    t.write(b".gitattributes",b"a diff\n");t.write(b"a",b"uncommitted unrelated\n");let (r,g,repo)=context(&t);
    let d=read_details(&r,&g,&repo,&oid,&Budget::rpc()).unwrap();let a=d.changes.iter().find(|c|c.to.as_ref().unwrap().path==b"a").unwrap();assert_eq!((a.additions,a.deletions),(None,None));
}
#[test]
fn actual_rename_limit_is_reported_without_dropping_changes() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=blob(&t,b"shared\nshared\nshared\nold\n");let b=blob(&t,b"shared\nshared\nshared\nnew\n");
    let old=(0..201).map(|i|format!("old-{i}").into_bytes()).collect::<Vec<_>>();let new=(0..201).map(|i|format!("new-{i}").into_bytes()).collect::<Vec<_>>();
    let first=tree(&t,&old.iter().map(|p|(p.as_slice(),"100644",a.as_str())).collect::<Vec<_>>());let second=tree(&t,&new.iter().map(|p|(p.as_slice(),"100644",b.as_str())).collect::<Vec<_>>());
    let root=commit(&t,&first,&[],b"root");let next=commit(&t,&second,&[&root],b"next");let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&next,&Budget::rpc()).unwrap();
    assert_eq!(d.changes.len(),402);assert_eq!(d.warnings.iter().filter(|w|w.code=="renameLimit").count(),1);
}
#[test]
fn metadata_invalid_utf8_identities_and_unavailable_objects() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let tr=tree(&t,&[]);
    let raw=format!("tree {tr}\nauthor ").into_bytes().into_iter().chain(b"A\xff <e\xff> 1 +0000\ncommitter C\xff <c> 2 -0000\nencoding ISO-8859-1\n\nbody\xff".iter().copied()).collect::<Vec<_>>();
    let id=plumbing(&t,&["hash-object","-w","-t","commit","--stdin"],&raw);let missing=commit(&t,&tr,&[&"a".repeat(40)],b"missing first parent");let other_missing=commit(&t,&tr,&[&id,&"b".repeat(40)],b"second parent unavailable");let (r,g,repo)=context(&t);
    let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();for s in [&d.commit.author,&d.commit.email,&d.commit.committer,&d.commit.body] {assert!(s.contains('\u{fffd}'));}assert_eq!(d.warnings.len(),1);
    assert_eq!(read_details(&r,&g,&repo,&missing,&Budget::rpc()).unwrap_err().code,ErrorCode::MissingObject);
    assert_eq!(read_details(&r,&g,&repo,&other_missing,&Budget::rpc()).unwrap().commit.parents,vec![id,"b".repeat(40)]);
    assert_eq!(read_details(&r,&g,&repo,"HEAD^",&Budget::rpc()).unwrap_err().code,ErrorCode::InvalidOid);
}
#[test]
fn real_tree_components_and_non_utf8_display_collisions_keep_distinct_identity() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=blob(&t,b"a\n");let b=blob(&t,b"b\n");
    let child=tree(&t,&[(b"\xff\\xFF\n__proto__","100644",&a),(b"\xff","100644",&a),(b"\\xFF","100644",&b)]);let tr=tree(&t,&[(b"dir","040000",&child)]);let id=commit(&t,&tr,&[],b"root");let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();
    assert_eq!(d.changes.len(),3);let mut display_names=std::collections::HashSet::new();
    for change in &d.changes {let raw=change.to.as_ref().unwrap();let side=display_side(raw).unwrap();assert_eq!(side.display_components.len(),2);assert_eq!(side.display_components[0],"dir");assert!(display_names.insert(side.display_path));}
    let mixed=d.changes.iter().find(|c|c.to.as_ref().unwrap().path==b"dir/\xff\\xFF\n__proto__").unwrap();assert_eq!(display_side(mixed.to.as_ref().unwrap()).unwrap().display_components,vec!["dir","\\xFF\\\\xFF\\n__proto__"]);
}
#[test]
fn details_reads_do_not_write_root_objects_metadata_or_worktree() {
    fn inventory(base:&std::path::Path,dir:&std::path::Path,out:&mut std::collections::BTreeMap<std::path::PathBuf,Vec<u8>>) {
        for item in std::fs::read_dir(dir).unwrap() {
            let p=item.unwrap().path();assert!(!p.is_symlink());
            if p.is_dir() {inventory(base,&p,out);}else {out.insert(p.strip_prefix(base).unwrap().to_owned(),std::fs::read(p).unwrap());}
        }
    }
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=blob(&t,b"one\n");let tr=tree(&t,&[(b"\xff","100644",&a)]);let root=commit(&t,&tr,&[],b"root");let tip=commit(&t,&tr,&[&root],b"empty");t.write(b"untracked",b"untouched");let (r,g,repo)=context(&t);
    let mut before=std::collections::BTreeMap::new();inventory(&t.root,&t.root,&mut before);
    let budget=Budget::rpc();read_details(&r,&g,&repo,&root,&budget).unwrap();read_details(&r,&g,&repo,&tip,&budget).unwrap();
    let mut after=std::collections::BTreeMap::new();inventory(&t.root,&t.root,&mut after);assert_eq!(before,after);
}
#[test]
fn ordinary_modification_has_both_actual_blob_sides_and_counts() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=blob(&t,b"old\n");let b=blob(&t,b"new\nextra\n");let first=tree(&t,&[(b"a","100644",&a)]);let second=tree(&t,&[(b"a","100644",&b)]);let root=commit(&t,&first,&[],b"root");let tip=commit(&t,&second,&[&root],b"modified");let (r,g,repo)=context(&t);
    let d=read_details(&r,&g,&repo,&tip,&Budget::rpc()).unwrap();assert_eq!(d.changes.len(),1);let change=&d.changes[0];assert_eq!(change.status,ChangeStatus::M);assert_eq!(change.from.as_ref().unwrap().oid,a);assert_eq!(change.to.as_ref().unwrap().oid,b);assert_eq!(change.from.as_ref().unwrap().path,b"a");assert_eq!(change.to.as_ref().unwrap().path,b"a");assert_eq!((change.additions,change.deletions),(Some(2),Some(1)));
}

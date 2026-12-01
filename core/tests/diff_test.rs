mod common;
use treering_core::{git::{Runner,Budget,GitExec,Repo,DetailData,NativeChange,read_details,read_file_diff,verify_selected_change},types::{ObjectFormat,ComparisonFrom,ComparisonTo,DiffStatus,ErrorCode,ChangeStatus}};
fn context(t:&common::TestRepo)->(Runner,GitExec,Repo) {
    let r=Runner::new();let g=GitExec{path:common::git_binary(),version:"fixture >=2.47".into()};let repo=t.repo(&r,&g);(r,g,repo)
}
fn selected<'a>(d:&'a DetailData,path:&[u8])->&'a NativeChange {
    d.changes.iter().find(|c|c.to.as_ref().or(c.from.as_ref()).unwrap().path==path).unwrap()
}
#[test]
fn merge_and_root_patch_baselines() {
    for format in [ObjectFormat::Sha1,ObjectFormat::Sha256] {
        let t=common::TestRepo::new(format);let a=t.blob(b"first\n");let b=t.blob(b"second\n");let ta=t.tree(&[(b"a","100644",&a)]);let tb=t.tree(&[(b"a","100644",&b)]);
        let root=t.commit_object(&ta,&[]);let other=t.commit_object(&tb,&[&root]);let merge=t.commit_object(&tb,&[&root,&other]);let (r,g,repo)=context(&t);let before=t.inventory();
        for (id,old,new) in [(&root,None,"+first"),(&merge,Some("-first"),"+second")] {
            let d=read_details(&r,&g,&repo,id,&Budget::rpc()).unwrap();let p=read_file_diff(&r,&g,&repo,&d.comparison,&d.changes[0],&Budget::rpc()).unwrap();
            assert_eq!(p.comparison,d.comparison);assert_eq!(p.status,DiffStatus::Text);let patch=p.patch.unwrap();assert!(patch.contains(new));if let Some(old)=old {assert!(patch.contains(old));}else {assert_eq!(d.comparison.from,ComparisonFrom::EmptyTree);}
        }
        assert_eq!(before,t.inventory());
    }
}
#[test]
fn only_requested_file_is_returned() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=t.blob(b"selected-line\n");let b=t.blob(b"other-line\n");let tr=t.tree(&[(b"a","100644",&a),(b"other","100644",&b)]);let id=t.commit_object(&tr,&[]);let (r,g,repo)=context(&t);
    let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();let p=read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,b"a"),&Budget::rpc()).unwrap().patch.unwrap();assert!(p.contains("+selected-line"));assert!(!p.contains("other-line"));assert!(!p.contains("b/other"));
}
#[test]
fn rename_selection_is_verified() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=t.blob(b"rename-body\n");let first=t.tree(&[(b"old\t\n\\","100644",&a)]);let second=t.tree(&[(b"new\t\n\\","100644",&a)]);let root=t.commit_object(&first,&[]);let tip=t.commit_object(&second,&[&root]);let (r,g,repo)=context(&t);
    let d=read_details(&r,&g,&repo,&tip,&Budget::rpc()).unwrap();assert_eq!(d.changes[0].status,ChangeStatus::R);let p=read_file_diff(&r,&g,&repo,&d.comparison,&d.changes[0],&Budget::rpc()).unwrap();assert_eq!(p.status,DiffStatus::Text);assert!(p.patch.unwrap().contains("rename from"));
    let mut wrong=d.changes[0].clone();wrong.from.as_mut().unwrap().path=b"other".to_vec();assert_eq!(read_file_diff(&r,&g,&repo,&d.comparison,&wrong,&Budget::rpc()).unwrap_err().code,ErrorCode::DiffMismatch);
}
#[test]
fn selected_pair_modes_oids_status_and_extra_records_must_match() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"old\n");t.write(b"b",b"other old\n");t.commit("root");t.write(b"a",b"new\n");t.write(b"b",b"other new\n");let id=t.commit("next");let (r,g,repo)=context(&t);let before=t.inventory();let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();let c=selected(&d,b"a");
    assert_eq!(read_file_diff(&r,&g,&repo,&d.comparison,c,&Budget::rpc()).unwrap().status,DiffStatus::Text);
    verify_selected_change(&[c.clone()],c).unwrap();for actual in [vec![],vec![c.clone(),c.clone()]] {assert_eq!(verify_selected_change(&actual,c).unwrap_err().code,ErrorCode::DiffMismatch);}
    for field in 0..6 {
        let mut wrong=c.clone();match field {0=>wrong.from.as_mut().unwrap().path=b"other".to_vec(),1=>wrong.to.as_mut().unwrap().mode="100755".into(),2=>wrong.to.as_mut().unwrap().oid="a".repeat(40),3=>wrong.status=ChangeStatus::T,4=>wrong.from=None,_=>wrong.to.as_mut().unwrap().path=b"b".to_vec()};
        assert_eq!(verify_selected_change(&[c.clone()],&wrong).unwrap_err().code,ErrorCode::DiffMismatch);
        assert_eq!(read_file_diff(&r,&g,&repo,&d.comparison,&wrong,&Budget::rpc()).unwrap_err().code,ErrorCode::DiffMismatch);
    }
    assert_eq!(before,t.inventory());
}
#[test]
fn binary_and_invalid_utf8_never_claim_text() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let bin=t.blob(b"binary\0body\n");let bad=t.blob(b"text\xff\n");let tr=t.tree(&[(b"binary","100644",&bin),(b"bad","100644",&bad)]);let id=t.commit_object(&tr,&[]);let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();
    for (path,status) in [(b"binary".as_slice(),DiffStatus::Binary),(b"bad",DiffStatus::UnsupportedEncoding)] {let p=read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,path),&Budget::rpc()).unwrap();assert_eq!(p.status,status);assert_eq!(p.patch,None);}
}
#[test]
fn deletion_and_mode_only_patch_are_complete_success() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=t.blob(b"mode-text\n");let b=t.blob(b"deleted-text\n");let first=t.tree(&[(b"mode","100644",&a),(b"delete","100644",&b)]);let second=t.tree(&[(b"mode","100755",&a)]);let root=t.commit_object(&first,&[]);let tip=t.commit_object(&second,&[&root]);let (r,g,repo)=context(&t);let before=t.inventory();let d=read_details(&r,&g,&repo,&tip,&Budget::rpc()).unwrap();
    let mode=read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,b"mode"),&Budget::rpc()).unwrap();assert_eq!(mode.status,DiffStatus::Text);let patch=mode.patch.unwrap();assert!(patch.contains("old mode 100644"));assert!(patch.contains("new mode 100755"));assert!(!patch.contains("@@"));
    let delete=read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,b"delete"),&Budget::rpc()).unwrap();assert!(delete.to.is_none());assert!(delete.patch.unwrap().contains("-deleted-text"));assert_eq!(before,t.inventory());
}
#[test]
fn raw_non_utf8_path_not_wrong_display_path_is_queried() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=t.blob(b"raw-selected\n");let b=t.blob(b"wrong-display\n");let tr=t.tree(&[(b"\xff","100644",&a),(b"\\xFF","100644",&b),(b"literal*:[x]","100644",&b)]);let id=t.commit_object(&tr,&[]);let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();
    let p=read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,b"\xff"),&Budget::rpc()).unwrap();assert_eq!(p.status,DiffStatus::Text);assert_eq!(p.to.unwrap().display_path,"\\xFF");let patch=p.patch.unwrap();assert!(patch.contains("+raw-selected"));assert!(!patch.contains("wrong-display"));
    let p=read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,b"literal*:[x]"),&Budget::rpc()).unwrap();assert_eq!(p.status,DiffStatus::Text);
}
#[test]
fn symlink_target_is_not_read_and_gitlink_does_not_enter_submodule() {
    let outside=common::TestRepo::empty();outside.write(b"sentinel",b"outside-private-secret\n");let t=common::TestRepo::new(ObjectFormat::Sha1);let link=t.blob(outside.root.join("sentinel").as_os_str().as_encoded_bytes());let missing="a".repeat(40);let tr=t.tree(&[(b"link","120000",&link),(b"sub","160000",&missing)]);let id=t.commit_object(&tr,&[]);
    std::os::unix::fs::symlink(outside.root.join("sentinel"),t.root.join("link")).unwrap();std::os::unix::fs::symlink(&outside.root,t.root.join("sub")).unwrap();let (r,g,repo)=context(&t);let before=t.inventory();let other=outside.inventory();let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();
    let p=read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,b"link"),&Budget::rpc()).unwrap();assert_eq!(p.status,DiffStatus::Text);assert!(!p.patch.unwrap().contains("outside-private-secret"));let p=read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,b"sub"),&Budget::rpc()).unwrap();assert_eq!(p.status,DiffStatus::Submodule);assert_eq!(p.patch,None);assert_eq!(before,t.inventory());assert_eq!(other,outside.inventory());
}
#[test]
fn target_attributes_not_worktree_control_patch() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=t.blob(b"committed-text\n");let tr=t.tree(&[(b"a","100644",&a)]);let id=t.commit_object(&tr,&[]);t.write(b".gitattributes",b"a -diff\n");t.write(b"a",b"working-tree-secret\n");let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();let p=read_file_diff(&r,&g,&repo,&d.comparison,&d.changes[0],&Budget::rpc()).unwrap();assert_eq!(p.status,DiffStatus::Text);assert!(p.patch.unwrap().contains("+committed-text"));
}
#[test]
fn metadata_revalidation_applies_to_every_status_and_budget_is_shared() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=t.blob(b"text\n");let bin=t.blob(b"\0bin");let bad=t.blob(b"bad\xff\n");let tr=t.tree(&[(b"text","100644",&a),(b"bin","100644",&bin),(b"bad","100644",&bad),(b"sub","160000",&"a".repeat(40))]);let id=t.commit_object(&tr,&[]);let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();
    assert_eq!(read_file_diff(&r,&g,&repo,&d.comparison,&d.changes[0],&Budget::with_duration(std::time::Duration::ZERO)).unwrap_err().code,ErrorCode::Timeout);
    std::fs::rename(t.root.join(".git"),t.root.join("saved-git")).unwrap();for c in &d.changes {assert!(read_file_diff(&r,&g,&repo,&d.comparison,c,&Budget::rpc()).is_err());}
}
#[test]
fn comparison_only_accepts_complete_commit_oids() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");let id=t.commit("root");let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();
    for expr in ["HEAD^","a",":a","--all"] {let mut c=d.comparison.clone();c.to=ComparisonTo::Commit{oid:expr.into()};assert_eq!(read_file_diff(&r,&g,&repo,&c,&d.changes[0],&Budget::rpc()).unwrap_err().code,ErrorCode::InvalidOid);}
    let mut c=d.comparison.clone();c.to=ComparisonTo::Commit{oid:t.oid("HEAD:a")};assert_eq!(read_file_diff(&r,&g,&repo,&c,&d.changes[0],&Budget::rpc()).unwrap_err().code,ErrorCode::InvalidOid);
}
#[test]
fn legal_full_list_deletion_rejects_filtered_rename() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=t.blob(b"shared\nshared\nshared\nold\n");let b=t.blob(b"shared\nshared\nshared\nnew\n");
    assert_ne!(a,b); // Exact-rename matching must not bypass the exhaustive limit.
    let old=(0..201).map(|i|format!("old-{i}").into_bytes()).collect::<Vec<_>>();let new=(1..201).map(|i|format!("new-{i}").into_bytes()).collect::<Vec<_>>();
    let first=t.tree(&old.iter().map(|p|(p.as_slice(),"100644",a.as_str())).collect::<Vec<_>>());let nested=t.tree(&[(b"file","100644",&b)]);
    let mut entries=new.iter().map(|p|(p.as_slice(),"100644",b.as_str())).collect::<Vec<_>>();entries.push((b"old-0","040000",&nested));
    let second=t.tree(&entries);let root=t.commit_object(&first,&[]);let tip=t.commit_object(&second,&[&root]);let (r,g,repo)=context(&t);let before=t.inventory();let d=read_details(&r,&g,&repo,&tip,&Budget::rpc()).unwrap();
    assert_eq!(d.changes.len(),402);assert!(d.warnings.iter().any(|w|w.code=="renameLimit"));
    assert_eq!(d.changes.iter().filter(|c|c.status==ChangeStatus::D).count(),201);assert_eq!(d.changes.iter().filter(|c|c.status==ChangeStatus::A).count(),201);
    let original=selected(&d,b"old-0");assert_eq!(original.status,ChangeStatus::D);assert!(original.to.is_none());assert_eq!(original.from.as_ref().unwrap().oid,a);
    // The original single literal path includes the new directory's descendant.
    // Characterize real Git's smaller candidate set before checking rejection.
    let raw=t.git_bytes(&["diff-tree","--no-commit-id","-r","--no-ext-diff","--no-textconv","--find-renames=50%","-l200","--no-color","--no-relative","--ignore-submodules=none","--submodule=short","--raw","-z","--no-abbrev",&root,&tip,"--","old-0"].iter().map(std::ffi::OsString::from).collect::<Vec<_>>());
    let filtered=treering_core::git::parse_raw(&raw,repo.format).unwrap();assert_eq!(filtered.len(),1);assert_eq!(filtered[0].status,ChangeStatus::R);assert_eq!(filtered[0].from,original.from);assert_eq!(filtered[0].to.as_ref().unwrap().path,b"old-0/file");assert_eq!(filtered[0].to.as_ref().unwrap().oid,b);assert!(filtered[0].similarity.unwrap()>=50);
    assert_eq!(read_file_diff(&r,&g,&repo,&d.comparison,original,&Budget::rpc()).unwrap_err().code,ErrorCode::DiffMismatch);assert_eq!(before,t.inventory());
}
#[test]
fn comparison_rejects_non_first_parent_or_fake_root() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=t.blob(b"one\n");let b=t.blob(b"two\n");let ta=t.tree(&[(b"a","100644",&a)]);let tb=t.tree(&[(b"a","100644",&b)]);let root=t.commit_object(&ta,&[]);let other=t.commit_object(&ta,&[&root]);let tip=t.commit_object(&tb,&[&root,&other]);let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&tip,&Budget::rpc()).unwrap();
    let mut wrong=d.comparison.clone();wrong.from=ComparisonFrom::Commit{oid:other};assert_eq!(read_file_diff(&r,&g,&repo,&wrong,&d.changes[0],&Budget::rpc()).unwrap_err().code,ErrorCode::DiffMismatch);
    wrong.from=ComparisonFrom::EmptyTree;wrong.parent_index=None;assert_eq!(read_file_diff(&r,&g,&repo,&wrong,&d.changes[0],&Budget::rpc()).unwrap_err().code,ErrorCode::DiffMismatch);
}
#[test]
fn gitlink_on_old_side_and_type_change_are_explicit() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let text=t.blob(b"blob-side\n");let missing="a".repeat(40);let first=t.tree(&[(b"type","160000",&missing),(b"delete","160000",&missing)]);let second=t.tree(&[(b"type","100644",&text)]);let root=t.commit_object(&first,&[]);let tip=t.commit_object(&second,&[&root]);let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&tip,&Budget::rpc()).unwrap();
    for c in &d.changes {assert!(matches!(c.status,ChangeStatus::T|ChangeStatus::D));let p=read_file_diff(&r,&g,&repo,&d.comparison,c,&Budget::rpc()).unwrap();assert_eq!(p.status,DiffStatus::Submodule);assert_eq!(p.patch,None);}
}
#[test]
fn committed_binary_attribute_wins_over_worktree_and_missing_blob_errors() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let a=t.blob(b"actually textual\n");let attr=t.blob(b"a -diff\n");let tr=t.tree(&[(b"a","100644",&a),(b".gitattributes","100644",&attr)]);let id=t.commit_object(&tr,&[]);t.write(b".gitattributes",b"a diff\n");let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&id,&Budget::rpc()).unwrap();let p=read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,b"a"),&Budget::rpc()).unwrap();assert_eq!(p.status,DiffStatus::Binary);assert_eq!(p.patch,None);
    t.remove_loose_object(&a);assert_eq!(read_file_diff(&r,&g,&repo,&d.comparison,selected(&d,b"a"),&Budget::rpc()).unwrap_err().code,ErrorCode::MissingObject);
}
fn missing_same_oid_blob(rename:bool,binary:bool) {
    for format in [ObjectFormat::Sha1,ObjectFormat::Sha256] {
        let t=common::TestRepo::new(format);let blob=t.blob(b"same metadata-only body\n");let attr=t.blob(b"* -diff\n");
        let mut old=vec![(b"old".as_slice(),"100644",blob.as_str())];let mut new=vec![(if rename {b"new".as_slice()}else {b"old"},if rename {"100644"}else {"100755"},blob.as_str())];
        if binary {old.push((b".gitattributes","100644",&attr));new.push((b".gitattributes","100644",&attr));}
        let first=t.tree(&old);let second=t.tree(&new);let root=t.commit_object(&first,&[]);let tip=t.commit_object(&second,&[&root]);let (r,g,repo)=context(&t);let d=read_details(&r,&g,&repo,&tip,&Budget::rpc()).unwrap();assert_eq!(d.changes.len(),1);let c=&d.changes[0];
        assert_eq!(c.status,if rename {ChangeStatus::R}else {ChangeStatus::M});assert_eq!(c.from.as_ref().unwrap().oid,blob);assert_eq!(c.to.as_ref().unwrap().oid,blob);
        assert_eq!(read_file_diff(&r,&g,&repo,&d.comparison,c,&Budget::rpc()).unwrap().status,if binary {DiffStatus::Binary}else {DiffStatus::Text});
        t.remove_loose_object(&blob);assert_eq!(t.plumbing(&["cat-file","--batch-check"],format!("{blob}\n").as_bytes()),format!("{blob} missing"));let before=t.inventory();
        assert_eq!(read_file_diff(&r,&g,&repo,&d.comparison,c,&Budget::rpc()).unwrap_err().code,ErrorCode::MissingObject);assert_eq!(before,t.inventory());
    }
}
#[test]
fn missing_blob_binary_mode_only_is_not_success() {missing_same_oid_blob(false,true);}
#[test]
fn missing_blob_binary_pure_rename_is_not_success() {missing_same_oid_blob(true,true);}
#[test]
fn missing_blob_text_mode_only_is_not_success() {missing_same_oid_blob(false,false);}
#[test]
fn missing_blob_text_pure_rename_is_not_success() {missing_same_oid_blob(true,false);}

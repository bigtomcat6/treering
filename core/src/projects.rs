// Shared storage primitives retained for the project-tree store and migration.
// The old writable flat ProjectStore is retired; only the pure read-only v1
// parser remains so a legacy source can never be quarantined or rewritten.
use std::{collections::HashSet, ffi::OsString, fs::{self,File}, path::{Path,PathBuf}, sync::{Arc, atomic::{AtomicU64,Ordering}}, os::unix::{ffi::OsStringExt,fs::MetadataExt}};
use serde::{Serialize,Deserialize};
use crate::types::{AppError, ErrorCode};

const FILE_LIMIT:usize=1024*1024;
const ROOT_LIMIT:usize=4096;
const PROJECT_LIMIT:usize=200;
// Shared open flags. The store contract is target-independent, so each allowed
// target takes its own verified libc value instead of a copied Darwin number.
#[cfg(any(target_os="macos",target_os="linux"))] pub const NOFOLLOW:i32=libc::O_NOFOLLOW;
#[cfg(any(target_os="macos",target_os="linux"))] pub const DIRECTORY:i32=libc::O_DIRECTORY;
#[cfg(any(target_os="macos",target_os="linux"))] pub const NONBLOCK:i32=libc::O_NONBLOCK;
#[cfg(not(any(target_os="macos",target_os="linux")))] compile_error!("ProjectStore flags require target SDK verification");
pub(crate) fn allocate(counter:&AtomicU64)->Result<u64,AppError> {counter.fetch_update(Ordering::SeqCst,Ordering::SeqCst,|n|n.checked_add(1)).map(|n|n+1).map_err(|_|crate::session::capacity())}

#[derive(Clone)]
pub struct StoreTicket { state: Arc<AtomicU64> }
impl StoreTicket {
    pub fn new() -> Self { Self { state: Arc::new(AtomicU64::new(0)) } }
    pub fn revoke(&self) { self.state.store(1,Ordering::SeqCst); }
    // A successful CAS is the local transaction's linearization point. Revocation
    // blocks later admissions, not the transaction already holding the Store lock.
    pub(crate) fn admit(&self)->Result<(),AppError> {self.state.compare_exchange(0,0,Ordering::SeqCst,Ordering::SeqCst).map(|_|()).map_err(|_|crate::session::error(ErrorCode::StaleRequest,"项目操作已过期。"))}
    pub(crate) fn same_lifecycle(&self,other:&Self)->bool {Arc::ptr_eq(&self.state,&other.state)}
    #[cfg(test)] pub(crate) fn test_admit(&self)->Result<(),AppError> {self.admit()}
}
impl Default for StoreTicket {fn default()->Self {Self::new()}}
#[derive(Clone)]
pub struct DropPublishTicket { state: Arc<AtomicU64>, pub(crate) drop_id: u64 }
impl DropPublishTicket {
    pub fn new(drop_id:u64) -> Self { Self { state: Arc::new(AtomicU64::new(0)), drop_id } }
    pub fn revoke(&self) { self.state.store(1,Ordering::SeqCst); }
    pub(crate) fn publish(&self,id:u64)->bool {id==self.drop_id && self.state.compare_exchange(0,0,Ordering::SeqCst,Ordering::SeqCst).is_ok()}
}
#[derive(Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {version:u8,projects:Vec<StoredRoot>}
#[derive(Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRoot {root:String}
pub(crate) fn valid_root(bytes:&[u8])->bool {
    !bytes.is_empty() && bytes[0]==b'/' && !bytes.contains(&0) && !bytes.split(|b|*b==b'/').any(|p|p==b"."||p==b"..")
}
pub(crate) fn hex(bytes:&[u8])->String {bytes.iter().flat_map(|b|[char::from(b"0123456789abcdef"[(b>>4) as usize]),char::from(b"0123456789abcdef"[(b&15) as usize])]).collect()}
pub(crate) fn unhex(s:&str)->Option<Vec<u8>> {
    fn nibble(b:u8)->Option<u8> {match b {b'0'..=b'9'=>Some(b-b'0'),b'a'..=b'f'=>Some(b-b'a'+10),_=>None}}
    if s.len()%2!=0 || s.len()>ROOT_LIMIT*2 {return None;}
    s.as_bytes().chunks_exact(2).map(|p|Some(nibble(p[0])?*16+nibble(p[1])?)).collect()
}
fn decode(bytes:&[u8])->Option<Vec<PathBuf>> {
    if bytes.len()>FILE_LIMIT {return None;}
    // serde structs also accept positional arrays; explicitly restrict every disk object.
    let value:serde_json::Value=serde_json::from_slice(bytes).ok()?;
    if !value.is_object() || !value.get("projects")?.as_array()?.iter().all(|v|v.is_object()) {return None;}
    let d:Document=serde_json::from_slice(bytes).ok()?;
    if d.version!=1 || d.projects.len()>PROJECT_LIMIT {return None;}
    let mut seen=HashSet::new();
    d.projects.into_iter().map(|r| {let b=unhex(&r.root)?;if !valid_root(&b)||!seen.insert(b.clone()) {return None;}Some(PathBuf::from(OsString::from_vec(b)))}).collect()
}
/// Pure, read-only v1 parser. It never opens, chmods, quarantines, renames or
/// writes the source; callers must keep their own bounded read/identity evidence.
pub(crate) fn decode_legacy_v1(bytes:&[u8])->Option<Vec<PathBuf>> {decode(bytes)}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {pub(crate) dev:u64,pub(crate) ino:u64}
pub(crate) fn identity(m:&fs::Metadata)->Identity {Identity {dev:m.dev(),ino:m.ino()}}
pub(crate) fn ancestors(path:&Path)->Result<(),AppError> {
    for p in path.ancestors().collect::<Vec<_>>().into_iter().rev() {if !fs::symlink_metadata(p).map_err(|_|storage())?.is_dir() {return Err(storage());}}
    Ok(())
}
pub(crate) fn parent_valid(directory:&File,parent:&Path)->Result<(),AppError> {
    // Checkpoints detect identity changes; path operations still assume trusted stable ancestors.
    ancestors(parent)?;
    let m=fs::symlink_metadata(parent).map_err(|_|storage())?;
    let fd=directory.metadata().map_err(|_|storage())?;
    if !fd.is_dir() || identity(&fd)!=identity(&m) {return Err(storage());} Ok(())
}
pub(crate) fn source_identity(path:&Path)->Result<Option<Identity>,AppError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file()=>Ok(Some(identity(&m))),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(None),
        _=>Err(storage()),
    }
}
pub(crate) fn file_valid(file:&File,path:&Path,expected:Identity)->Result<(),AppError> {
    let m=file.metadata().map_err(|_|storage())?;
    if !m.is_file() || identity(&m)!=expected || source_identity(path)?!=Some(expected) {return Err(storage());} Ok(())
}
pub(crate) struct Temp {pub(crate) path:PathBuf,pub(crate) file:File,pub(crate) directory:File,pub(crate) identity:Identity,pub(crate) keep:bool}
impl Drop for Temp {
    fn drop(&mut self) {
        if !self.keep && parent_valid(&self.directory,self.path.parent().unwrap()).is_ok() && file_valid(&self.file,&self.path,self.identity).is_ok() {let _=fs::remove_file(&self.path);}
    }
}
fn storage()->AppError { AppError::new("",ErrorCode::StorageFailed,"项目列表存储不可用。",true) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pure_v1_parser_is_strict_and_bounded() {
        let valid=br#"{"version":1,"projects":[{"root":"2f61"}]}"#;
        assert_eq!(decode_legacy_v1(valid).unwrap(),vec![PathBuf::from("/a")]);
        for raw in [
            b"".as_slice(),b"[]",b"{}",br#"{"version":2,"projects":[]}"#,
            br#"{"version":1,"projects":[],"extra":0}"#,
            br#"{"version":1,"version":1,"projects":[]}"#,
            br#"{"version":1,"projects":[{"root":"2F"}]}"#,
            br#"{"version":1,"projects":[{"root":"2"}]}"#,
            br#"{"version":1,"projects":[{"root":"zz"}]}"#,
            br#"{"version":1,"projects":[{"root":"2f"},{"root":"2f"}]}"#,
            br#"{"version":true,"projects":[]}"#,
            br#"{"version":1,"projects":null}"#,
            br#"{"version":1,"projects":[["2f"]]}"#,
            br#"{"version":1,"projects":[{"root":null}]}"#,
            br#"{"version":1,"projects":[{"root":"2f","extra":0}]}"#,
        ] {assert!(decode_legacy_v1(raw).is_none());}
        let too_many=serde_json::to_vec(&serde_json::json!({"version":1,"projects":(0..201).map(|_|serde_json::json!({"root":"2f61"})).collect::<Vec<_>>()})).unwrap();
        assert!(decode_legacy_v1(&too_many).is_none());
        assert_eq!(decode_legacy_v1(&vec![b' ';FILE_LIMIT+1]),None);
    }
    #[test]
    fn shared_roots_are_absolute_without_dot_segments() {
        assert!(valid_root(b"/"));
        assert!(valid_root(b"/a//b"));
        for bad in [b"relative".as_slice(),b"",b"/a\0b",b"/a/./b",b"/a/../b"] {assert!(!valid_root(bad),"accepted {bad:?}");}
    }
}

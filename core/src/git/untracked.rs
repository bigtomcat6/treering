use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path,PathBuf};

use crate::types::{AppError,DiffStatus,ErrorCode};

#[derive(Debug)]
pub(crate) enum WorktreeBytes {TooLarge,Bytes(Vec<u8>)}

fn invalid(message:&str)->AppError {super::process::error(ErrorCode::InvalidFile,message)}
fn malformed(message:&str)->AppError {super::process::error(ErrorCode::ParseError,message)}

pub(crate) fn quote_path(prefixed:&[u8])->String {
    let needs=prefixed.iter().any(|b|*b==b'"'||*b==b'\\'||*b<0x20||*b>=0x7f);
    if !needs {return String::from_utf8(prefixed.to_vec()).unwrap_or_default();}
    let mut out=String::with_capacity(prefixed.len()+2);
    out.push('"');
    for byte in prefixed {
        let byte=*byte;
        match byte {
            0x07=>out.push_str("\\a"),0x08=>out.push_str("\\b"),b'\t'=>out.push_str("\\t"),b'\n'=>out.push_str("\\n"),
            0x0b=>out.push_str("\\v"),0x0c=>out.push_str("\\f"),b'\r'=>out.push_str("\\r"),
            b'"'=>out.push_str("\\\""),b'\\'=>out.push_str("\\\\"),
            0x20..=0x7e=>out.push(byte as char),
            _=>{write!(out,"\\{byte:03o}").unwrap();},
        }
    }
    out.push('"');out
}
pub(crate) fn validate_worktree_path(root:&Path,path:&[u8])->Result<PathBuf,AppError> {
    if path.is_empty()||path.contains(&0) {return Err(invalid("Invalid worktree file path"));}
    let segments=path.split(|b|*b==b'/').collect::<Vec<_>>();
    if segments.iter().any(|part|part.is_empty()||*part==b"."||*part==b"..") {return Err(invalid("Invalid worktree file path"));}
    let root=std::fs::canonicalize(root).map_err(|e|invalid(&format!("Repository root is unavailable: {e}")))?;
    let (file,parents)=segments.split_last().ok_or_else(||invalid("Invalid worktree file path"))?;
    let mut parent=root.clone();
    for part in parents {parent.push(OsString::from_vec(part.to_vec()));}
    let parent=std::fs::canonicalize(&parent).map_err(|e|invalid(&format!("Worktree parent is unavailable: {e}")))?;
    if !parent.starts_with(&root) {return Err(invalid("Worktree path leaves the repository root"));}
    Ok(parent.join(OsString::from_vec(file.to_vec())))
}
pub(crate) fn read_worktree_bytes(root:&Path,path:&[u8],cap:usize)->Result<WorktreeBytes,AppError> {
    let full=validate_worktree_path(root,path)?;
    let metadata=std::fs::symlink_metadata(&full).map_err(|e|invalid(&format!("Worktree file is unavailable: {e}")))?;
    if metadata.file_type().is_symlink() {
        let target=std::fs::read_link(&full).map_err(|e|invalid(&format!("Cannot read symlink target: {e}")))?.into_os_string().into_vec();
        return if target.len()>cap {Ok(WorktreeBytes::TooLarge)}else {Ok(WorktreeBytes::Bytes(target))};
    }
    if !metadata.file_type().is_file() {return Err(invalid("Worktree path is not a regular file"));}
    if metadata.len()>cap as u64 {return Ok(WorktreeBytes::TooLarge);}
    let file=std::fs::OpenOptions::new().read(true).custom_flags(crate::sys::O_NOFOLLOW).open(&full).map_err(|e|invalid(&format!("Cannot open worktree file: {e}")))?;
    let mut bytes=Vec::new();
    file.take(cap as u64+1).read_to_end(&mut bytes).map_err(|e|invalid(&format!("Cannot read worktree file: {e}")))?;
    if bytes.len()>cap {Ok(WorktreeBytes::TooLarge)}else {Ok(WorktreeBytes::Bytes(bytes))}
}
pub(crate) fn untracked_patch(path:&[u8],mode:&str,bytes:&[u8],reverse:bool,decoder:&crate::encoding::TextDecoder)->Result<(DiffStatus,Option<String>),AppError> {
    if !matches!(mode,"100644"|"100755"|"120000") {return Err(malformed("Invalid untracked file mode"));}
    super::validate_tree_path(path)?;
    let mut old=Vec::with_capacity(path.len()+2);old.extend_from_slice(b"a/");old.extend_from_slice(path);
    let mut new=Vec::with_capacity(path.len()+2);new.extend_from_slice(b"b/");new.extend_from_slice(path);
    let (old,new)=(quote_path(&old),quote_path(&new));
    let mut patch=format!("diff --git {old} {new}\n");
    if reverse {write!(patch,"deleted file mode {mode}\n--- {old}\n+++ /dev/null\n").unwrap();}
    else {write!(patch,"new file mode {mode}\n--- /dev/null\n+++ {new}\n").unwrap();}
    if !bytes.is_empty() {
        let text=match decoder.decode(bytes.to_vec()) {Some(text)=>text,None=>return Ok((DiffStatus::UnsupportedEncoding,None))};
        let mut lines=text.split('\n').collect::<Vec<_>>();
        if text.ends_with('\n') {lines.pop();}
        if reverse {writeln!(patch,"@@ -1,{} +0,0 @@",lines.len()).unwrap();}
        else {writeln!(patch,"@@ -0,0 +1,{} @@",lines.len()).unwrap();}
        for line in &lines {patch.push(if reverse {'-'}else{'+'});patch.push_str(line);patch.push('\n');}
        if !text.ends_with('\n') {patch.push_str("\\ No newline at end of file\n");}
    }
    Ok((DiffStatus::Text,Some(patch)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_path_rules() {
        assert_eq!(quote_path(b"a/x y"),"a/x y");
        assert_eq!(quote_path(b"a/caf\xc3\xa9"),r#""a/caf\303\251""#);
        assert_eq!(quote_path(b"a/q\"\\"),r#""a/q\"\\""#);
        assert_eq!(quote_path(b"a/t\tn"),r#""a/t\tn""#);
    }
}

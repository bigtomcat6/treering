use crate::types::PathEncoding;
pub fn validate_tree_path(path:&[u8])->Result<(),crate::types::AppError> {
    if path.is_empty()||path.contains(&0)||path.split(|b|*b==b'/').any(|p|p.is_empty()||p==b"."||p==b"..") {
        return Err(super::process::error(crate::types::ErrorCode::ParseError,"Invalid tree-relative path"));
    }
    Ok(())
}
pub fn display_side(side:&super::RawSide)->Result<crate::types::FileSide,crate::types::AppError> {
    validate_tree_path(&side.path)?;
    let (display_path,path_encoding)=display_bytes(&side.path);
    let display_components=side.path.split(|b|*b==b'/').map(|p|display_bytes(p).0).collect();
    Ok(crate::types::FileSide{display_path,display_components,path_encoding,mode:side.mode.clone(),object_kind:side.kind.clone(),object_oid:side.oid.clone()})
}
pub fn display_bytes(bytes:&[u8])->(String,PathEncoding) {
    use std::fmt::Write;
    fn text(out:&mut String,s:&str) {
        for c in s.chars() {
            match c {
                '\\'=>out.push_str("\\\\"), '\n'=>out.push_str("\\n"),
                '\r'=>out.push_str("\\r"), '\t'=>out.push_str("\\t"),
                c if c.is_control()=>{write!(out,"\\u{{{:X}}}",c as u32).unwrap();},
                c=>out.push(c),
            }
        }
    }
    let encoding=if std::str::from_utf8(bytes).is_ok() {PathEncoding::Utf8} else {PathEncoding::EscapedBytes};
    let mut out=String::new();let mut rest=bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s)=>{text(&mut out,s);break;},
            Err(e)=>{
                let n=e.valid_up_to();text(&mut out,std::str::from_utf8(&rest[..n]).unwrap());
                let end=n+e.error_len().unwrap_or(rest.len()-n);
                for byte in &rest[n..end] {write!(out,"\\x{byte:02X}").unwrap();}
                rest=&rest[end..];
            },
        }
    }
    (out,encoding)
}

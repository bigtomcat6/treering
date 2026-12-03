//! About data source.
//!
//! The production loader reads the published core bootstrap state through
//! `get_about`. The panel never reconstructs a Git path or version from the
//! process environment; a missing value stays `Unknown`. The loader is an
//! injectable seam so tests can prove the missing-Git presentation without
//! mutating this process's PATH.

use std::sync::Arc;

use treering_core::types::AboutRequest;

use crate::session::CoreSession;

use super::model::AboutInfo;

pub(crate) type AboutLoader = Arc<dyn Fn() -> AboutInfo + Send + Sync>;

/// Build the production loader. It runs on a `JobSlot` worker, so this closure
/// only owns the session handle and performs one bounded service read.
pub(crate) fn session_loader(session: Option<Arc<CoreSession>>) -> AboutLoader {
    Arc::new(move || {
        let Some(session) = session.as_ref() else {
            return AboutInfo::unknown();
        };
        match session.service().get_about(AboutRequest {
            request_id: "preferences-about".into(),
        }) {
            Ok(result) => AboutInfo::from_result(result),
            Err(error) => AboutInfo::failed(error.message),
        }
    })
}

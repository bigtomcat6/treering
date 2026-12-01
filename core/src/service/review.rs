//! Code Review service: store operations are serialized by the `reviews`
//! mutex and never run while the session lock is held.
use crate::git::Repo;
use crate::review::{repo_key, review_id, ReviewStore};
use crate::session::error;
use crate::store::millis;
use crate::types::*;

use super::{attach, Service};

impl Service {
    fn review_store(&self) -> Result<std::sync::MutexGuard<'_, Option<ReviewStore>>, AppError> {
        self.data_dir()?;
        let guard = self.reviews.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() { return Err(error(ErrorCode::NotConfigured, "数据目录未初始化")); }
        Ok(guard)
    }
    fn review_repo(&self, repo_id: &str) -> Result<Repo, AppError> { self.lock()?.repo_binding(repo_id) }
    fn same_repo(&self, repo_id: &str, root: &std::path::Path) -> bool {
        self.review_repo(repo_id).is_ok_and(|repo| repo.root == root)
    }
    pub fn update_code_review(&self, request: UpdateCodeReviewRequest) -> Result<CodeReviewResult, AppError> {
        let request_id = request.request_id.clone();
        let result = (|| {
            validate_id(&request.request_id, 64).map_err(|code| error(code, "Invalid identifier"))?;
            self.data_dir()?;
            let now = millis(self.now());
            // Resolve the repository (and, for `start`, the details binding and
            // its file identities) before opening the store. The key comes from
            // this binding, so a later page switch can never redirect a write
            // into another repository's records.
            let (root, start) = match &request.op {
                CodeReviewOp::Start { details_id } => {
                    let (repo, target, paths) = { let s = self.lock()?; s.details_paths(&request.repo_id, details_id)? };
                    let id = review_id(&target).ok_or_else(|| error(ErrorCode::InvalidRequest, "这类目标不能开始 Code Review"))?;
                    (repo.root, Some((id, paths)))
                },
                _ => (self.review_repo(&request.repo_id)?.root, None),
            };
            let key = repo_key(&root);
            let review = {
                // Re-check the binding immediately before the store write, so a
                // stale repository/page never observes a successful mutation.
                match (&request.op, &start) {
                    (CodeReviewOp::Start { details_id }, Some((id, paths))) => {
                        let (repo, target, current) = { let s = self.lock()?; s.details_paths(&request.repo_id, details_id)? };
                        if repo.root != root || review_id(&target).as_deref() != Some(id.as_str()) || &current != paths {
                            return Err(error(ErrorCode::StaleRequest, "Code Review 操作已过期"));
                        }
                    },
                    _ => if !self.same_repo(&request.repo_id, &root) { return Err(error(ErrorCode::StaleRequest, "Code Review 操作已过期")); },
                }
                let guard = self.review_store()?;
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                match &request.op {
                    CodeReviewOp::Start {..} => {
                        let (id, paths) = start.clone().ok_or_else(|| error(ErrorCode::InvalidRequest, "这类目标不能开始 Code Review"))?;
                        Some(store.start(&key, &id, paths, now)?.0)
                    },
                    CodeReviewOp::Mark { review_id, paths, reviewed } => store.mark(&key, review_id, paths, *reviewed, now)?.0,
                    CodeReviewOp::SetLastViewed { review_id, path } => Some(store.set_last_viewed(&key, review_id, path.clone(), now)?.0),
                    CodeReviewOp::End { review_id } => {
                        store.expire(now)?;
                        store.end(&key, review_id)?;
                        None
                    },
                    CodeReviewOp::EndAll {} => {
                        store.expire(now)?;
                        store.end_all(&key)?;
                        None
                    },
                }
            };
            if !self.same_repo(&request.repo_id, &root) { return Err(error(ErrorCode::StaleRequest, "Code Review 操作已过期")); }
            Ok(CodeReviewResult { review })
        })();
        attach(result, &request_id)
    }
    pub fn list_code_reviews(&self, request: ListCodeReviewsRequest) -> Result<CodeReviewList, AppError> {
        let request_id = request.request_id.clone();
        let result = (|| {
            validate_id(&request.request_id, 64).map_err(|code| error(code, "Invalid identifier"))?;
            self.data_dir()?;
            let root = self.review_repo(&request.repo_id)?.root;
            let key = repo_key(&root);
            let now = millis(self.now());
            if !self.same_repo(&request.repo_id, &root) { return Err(error(ErrorCode::StaleRequest, "Code Review 操作已过期")); }
            let reviews = {
                let guard = self.review_store()?;
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                store.list(&key, now)?.0
            };
            if !self.same_repo(&request.repo_id, &root) { return Err(error(ErrorCode::StaleRequest, "Code Review 操作已过期")); }
            Ok(CodeReviewList { reviews })
        })();
        attach(result, &request_id)
    }
    /// Details enrichment for a commit or two-commit comparison. Runs after the
    /// session lock is released; a failing store only nulls `codeReview` and
    /// adds `codeReviewUnavailable`, never failing the details read. The lookup
    /// runs under the reviews lock without the session lock, keyed by the
    /// repository of the verified details binding, so a page or repository
    /// switch cannot report another repository's records. It is read-only: it
    /// never creates, refreshes, prunes, or quarantines Code Review data.
    pub(super) fn details_code_review(&self, request: &ChangeDetailsRequest, repo: &Repo, result: &mut ChangeDetailsResult) {
        let Some(id) = review_id(&result.target) else { return; };
        if self.data_dir().is_err() { return; }
        let bound = match self.lock().and_then(|s| s.details_repo_target(&request.repo_id, &result.details_id)) {
            Ok((bound, target)) => {
                if review_id(&target).as_deref() != Some(id.as_str()) || bound.root != repo.root { return; }
                bound
            },
            Err(_) => return,
        };
        let key = repo_key(&bound.root);
        let now = millis(self.now());
        match self.review_store().and_then(|guard| {
            let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
            store.lookup(&key, &id, now)
        }) {
            Ok(state) => result.code_review = state,
            Err(_) => {
                result.code_review = None;
                result.warnings.truncate(31);
                result.warnings.push(Warning { code: "codeReviewUnavailable".into(), message: "Code Review 状态不可用。".into() });
            }
        }
        // A concurrent page switch after the lookup must not report another
        // repository's review state as these details' state.
        let current = self.lock().is_ok_and(|s| s.details_repo_target(&request.repo_id, &result.details_id).is_ok_and(|(bound, target)| bound.root == repo.root && review_id(&target).as_deref() == Some(id.as_str())));
        if !current { result.code_review = None; }
        result.warnings.truncate(32);
    }
}

//! Narrow synchronous interface for the desktop-owned external-diff launcher.

use std::{
    ffi::OsString,
    path::Path,
    time::Duration,
};

use crate::{
    exec::UserEnv,
    types::AppError,
};

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchOutcome {
    Launched,
    Failed(String),
}

pub trait BackgroundLauncher: Send + Sync {
    fn launch(
        &self,
        exec: &Path,
        cwd: &Path,
        args: &[OsString],
        env: &UserEnv,
        wait: Duration,
    ) -> Result<LaunchOutcome, AppError>;
}

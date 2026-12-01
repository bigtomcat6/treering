//! External directory diff tool selection and Git argument shape.

use std::ffi::OsString;

use crate::session::error;
use crate::types::{AppError, ErrorCode, RepoConfig};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiffTool {
    Gui,
    Terminal,
}

pub(crate) fn pick_tool(config: &RepoConfig) -> Result<DiffTool, AppError> {
    if config.gui_diff_tool.as_deref().is_some_and(|tool| !tool.is_empty()) {
        Ok(DiffTool::Gui)
    } else if config.diff_tool.as_deref().is_some_and(|tool| !tool.is_empty()) {
        Ok(DiffTool::Terminal)
    } else {
        Err(error(ErrorCode::NotConfigured, "未配置 diff.tool 或 diff.guitool"))
    }
}

pub(crate) fn gui_args(from: &str, to: Option<&str>) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["--no-pager", "difftool", "--dir-diff", "-g", from].map(OsString::from).to_vec();
    if let Some(to) = to { args.push(OsString::from(to)); }
    args.push(OsString::from("--"));
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ScopedValue, UserConfig};

    fn config(diff_tool: Option<&str>, gui_diff_tool: Option<&str>) -> RepoConfig {
        RepoConfig {
            remotes: vec![],
            branches: vec![],
            push_default: None,
            user: UserConfig {
                name: ScopedValue { local: None, global: None },
                email: ScopedValue { local: None, global: None },
            },
            diff_tool: diff_tool.map(str::to_owned),
            gui_diff_tool: gui_diff_tool.map(str::to_owned),
            warnings: vec![],
        }
    }

    #[test]
    fn gui_args_shape() {
        assert_eq!(
            gui_args("a", Some("b")),
            ["--no-pager", "difftool", "--dir-diff", "-g", "a", "b", "--"].map(OsString::from).to_vec()
        );
        assert_eq!(
            gui_args("a", None),
            ["--no-pager", "difftool", "--dir-diff", "-g", "a", "--"].map(OsString::from).to_vec()
        );
    }

    #[test]
    fn pick_tool_rules() {
        assert_eq!(pick_tool(&config(Some("diff"), Some("gui"))).unwrap(), DiffTool::Gui);
        assert_eq!(pick_tool(&config(Some("diff"), None)).unwrap(), DiffTool::Terminal);
        assert_eq!(pick_tool(&config(Some("diff"), Some(""))).unwrap(), DiffTool::Terminal);
        assert_eq!(pick_tool(&config(Some(""), Some(""))).unwrap_err().code, ErrorCode::NotConfigured);
        assert_eq!(pick_tool(&config(None, None)).unwrap_err().message, "未配置 diff.tool 或 diff.guitool");
    }
}

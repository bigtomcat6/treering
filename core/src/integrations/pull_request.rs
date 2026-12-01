use crate::integrations::url::percent_encode;
use crate::session::error;
use crate::settings::Settings;
use crate::types::{AppError, CustomPullRequestTemplate, ErrorCode, PullRequestConfig, PullRequestProvider};

/// Substitute `$1`–`$8` in one pass. Inserted values are never rescanned, so a
/// `$` inside `hostRootUrl` stays literal.
fn render(template: &str, values: &[&str; 8]) -> String {
    let bytes = template.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && (b'1'..=b'8').contains(&bytes[i + 1]) {
            out.push_str(values[(bytes[i + 1] - b'1') as usize]);
            i += 2;
        } else {
            let ch = template[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

pub fn pull_request_url(
    config: &PullRequestConfig,
    custom: &[CustomPullRequestTemplate],
    source_owner: &str,
    source_repo: &str,
    source_branch: &str,
) -> Result<String, AppError> {
    let source_owner = percent_encode(source_owner);
    let source_repo = percent_encode(source_repo);
    let source_branch = percent_encode(source_branch);
    let dest_owner = percent_encode(&config.dest_owner);
    let dest_repo = percent_encode(&config.dest_repo);
    let dest_project = percent_encode(&config.dest_project_id);
    let dest_branch = percent_encode(&config.dest_branch);
    let values: [&str; 8] = [
        config.host_root_url.as_str(), &source_owner, &source_repo, &source_branch,
        &dest_owner, &dest_repo, &dest_project, &dest_branch,
    ];
    let template = match config.provider {
        PullRequestProvider::Github => "$1/$5/$6/compare/$8...$2:$4".to_owned(),
        PullRequestProvider::Gitlab => {
            let mut template = "$1/$2/$3/-/merge_requests/new?merge_request[source_branch]=$4&merge_request[target_branch]=$8".to_owned();
            if !config.dest_project_id.is_empty() {
                template.push_str("&merge_request[target_project_id]=$7");
            }
            template
        }
        PullRequestProvider::Bitbucket => "$1/$2/$3/pull-requests/new?source=$2/$3::$4&dest=$5/$6::$8".to_owned(),
        PullRequestProvider::Custom => {
            let saved = config.custom.as_ref().ok_or_else(|| error(ErrorCode::InvalidRequest, "PR 配置缺少自定义模板"))?;
            custom.iter().find(|candidate| candidate.name == saved.name).unwrap_or(saved).template_url.clone()
        }
    };
    let url = render(&template, &values);
    if !crate::integrations::url::is_http_url(&url) {
        return Err(error(ErrorCode::InvalidRequest, "生成的 PR URL 无效"));
    }
    Ok(url)
}

#[allow(dead_code)] // consumed by Task 6 (create PR action)
pub(crate) fn custom_providers(s: &Settings) -> Vec<CustomPullRequestTemplate> {
    s.value("customPullRequestProviders").as_array().map(|items| {
        items.iter().filter_map(|item| serde_json::from_value(item.clone()).ok()).collect()
    }).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(provider: PullRequestProvider) -> PullRequestConfig {
        PullRequestConfig {
            provider,
            custom: None,
            host_root_url: "https://h".into(),
            source_remote: "origin".into(),
            source_owner: "so".into(),
            source_repo: "sr".into(),
            dest_remote: None,
            dest_owner: "do".into(),
            dest_repo: "dr".into(),
            dest_project_id: String::new(),
            dest_branch: "main".into(),
        }
    }

    fn template(name: &str, url: &str) -> CustomPullRequestTemplate {
        CustomPullRequestTemplate { name: name.into(), template_url: url.into() }
    }

    fn custom_config(name: &str, url: &str) -> PullRequestConfig {
        let mut config = base(PullRequestProvider::Custom);
        config.custom = Some(template(name, url));
        config
    }

    #[test]
    fn github_url() {
        let config = base(PullRequestProvider::Github);
        assert_eq!(
            pull_request_url(&config, &[], "so", "sr", "feat/x#1").unwrap(),
            "https://h/do/dr/compare/main...so:feat/x%231"
        );
    }

    #[test]
    fn gitlab_url_with_and_without_project() {
        let mut config = base(PullRequestProvider::Gitlab);
        assert_eq!(
            pull_request_url(&config, &[], "so", "sr", "feat/x#1").unwrap(),
            "https://h/so/sr/-/merge_requests/new?merge_request[source_branch]=feat/x%231&merge_request[target_branch]=main"
        );
        config.dest_project_id = "42".into();
        assert_eq!(
            pull_request_url(&config, &[], "so", "sr", "feat/x#1").unwrap(),
            "https://h/so/sr/-/merge_requests/new?merge_request[source_branch]=feat/x%231&merge_request[target_branch]=main&merge_request[target_project_id]=42"
        );
    }

    #[test]
    fn bitbucket_url() {
        let config = base(PullRequestProvider::Bitbucket);
        assert_eq!(
            pull_request_url(&config, &[], "so", "sr", "feat/x#1").unwrap(),
            "https://h/so/sr/pull-requests/new?source=so/sr::feat/x%231&dest=do/dr::main"
        );
    }

    #[test]
    fn custom_template_all_vars() {
        let mut config = custom_config("Vars", "https://t/?v=$1|$2|$3|$4|$5|$6|$7|$8");
        config.dest_project_id = "42".into();
        assert_eq!(
            pull_request_url(&config, &[], "so", "sr", "feat/x#1").unwrap(),
            "https://t/?v=https://h|so|sr|feat/x%231|do|dr|42|main"
        );
    }

    #[test]
    fn settings_template_wins() {
        let config = custom_config("Gitea", "https://repo/$4");
        let settings = [template("Gitea", "https://settings/$4")];
        assert_eq!(
            pull_request_url(&config, &settings, "so", "sr", "feat/x#1").unwrap(),
            "https://settings/feat/x%231"
        );
    }

    #[test]
    fn invalid_result_rejected() {
        let config = custom_config("Bad", "file:///x?$4");
        let error = pull_request_url(&config, &[], "so", "sr", "feat/x#1").unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(error.message, "生成的 PR URL 无效");
    }

    #[test]
    fn empty_host_result_rejected() {
        for template_url in ["https://:443/$4", "https://user@/$4", "http://:80/$4", "https://user@:443/$4"] {
            let config = custom_config("EmptyHost", template_url);
            let error = pull_request_url(&config, &[], "so", "sr", "feat/x#1").unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidRequest, "empty-host PR URL accepted: {template_url:?}");
            assert_eq!(error.message, "生成的 PR URL 无效");
        }
    }

    #[test]
    fn non_ascii_branch_percent_encoded() {
        let config = base(PullRequestProvider::Github);
        assert_eq!(
            pull_request_url(&config, &[], "so", "sr", "功能/登录").unwrap(),
            "https://h/do/dr/compare/main...so:%E5%8A%9F%E8%83%BD/%E7%99%BB%E5%BD%95"
        );
    }

    #[test]
    fn host_dollar_not_re_substituted() {
        let mut config = custom_config("Dollar", "https://t/$1/$2");
        config.host_root_url = "https://h/$2".into();
        assert_eq!(
            pull_request_url(&config, &[], "so", "sr", "feat/x#1").unwrap(),
            "https://t/https://h/$2/so"
        );
    }

    #[test]
    fn custom_providers_reads_settings() {
        let t = crate::test_common::TestRepo::empty();
        let mut state = crate::settings::SettingsState::open(&t.root).unwrap();
        let mut changes = serde_json::Map::new();
        changes.insert(
            "customPullRequestProviders".into(),
            serde_json::json!([{"name": "Gitea", "templateUrl": "https://settings/$4"}]),
        );
        state.apply(&changes, None).unwrap();
        assert_eq!(custom_providers(&state.effective()), vec![template("Gitea", "https://settings/$4")]);
    }
}

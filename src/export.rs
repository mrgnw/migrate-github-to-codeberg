use crate::{
	app::{App, RepoRow},
	config::Config,
	git::RemoteMap,
};
use anyhow::{Context, Result};
use serde::Serialize;
use std::{fs, path::Path};

#[derive(Debug, Serialize)]
pub struct ExportInventory {
	version: u8,
	project_dir: String,
	github_user: Option<String>,
	codeberg_user: Option<String>,
	rows: Vec<ExportRow>,
	messages: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ExportRow {
	selected: bool,
	local: bool,
	github: bool,
	codeberg: bool,
	repo: String,
	detail: String,
	updated: String,
	status: String,
	copy_status: String,
	local_status: String,
	local_path: Option<String>,
	local_path_relative: Option<String>,
	remotes: RemoteMap,
	github_owner: Option<String>,
	github_name: Option<String>,
	github_clone_url: Option<String>,
	github_private: Option<bool>,
	github_pushed_at: Option<String>,
	codeberg_remote_url: Option<String>,
	codeberg_url: Option<String>,
	recommendation: &'static str,
	risk_flags: Vec<&'static str>,
}

pub fn write_inventory(config: &Config, app: &App, path: &Path) -> Result<()> {
	let inventory = build_inventory(config, app);
	let data = serde_json::to_string_pretty(&inventory).context("failed to encode inventory")?;
	fs::write(path, data).with_context(|| format!("failed to write {}", path.display()))
}

pub fn build_inventory(config: &Config, app: &App) -> ExportInventory {
	let today_key = today_key_utc();
	let rows = app
		.rows
		.iter()
		.map(|row| export_row(config, row, today_key))
		.collect();

	ExportInventory {
		version: 1,
		project_dir: config.project_dir.display().to_string(),
		github_user: config.github_username.clone(),
		codeberg_user: config.codeberg_username.clone(),
		rows,
		messages: app.messages.iter().cloned().collect(),
	}
}

fn export_row(config: &Config, row: &RepoRow, today_key: i64) -> ExportRow {
	let local = row.local.as_ref();
	let github = row.github.as_ref();
	let local_github = local.and_then(|repo| repo.github.as_ref());
	let github_owner = github
		.map(|repo| repo.owner.clone())
		.or_else(|| local_github.map(|remote| remote.owner.clone()));
	let github_name = github
		.map(|repo| repo.name.clone())
		.or_else(|| local_github.map(|remote| remote.name.clone()));
	let github_clone_url = github
		.map(|repo| repo.clone_url.clone())
		.or_else(|| local_github.map(|remote| remote.url.clone()));
	let remotes = local.map(|repo| repo.remotes.clone()).unwrap_or_default();
	let local_path_relative = local.map(|repo| {
		repo.path
			.strip_prefix(&config.project_dir)
			.unwrap_or(&repo.path)
			.display()
			.to_string()
	});

	let risk_flags = risk_flags(config, row);
	let recommendation = recommendation(row, &risk_flags);

	ExportRow {
		selected: row.selected,
		local: row.is_local(),
		github: row.is_on_github(),
		codeberg: row.is_on_codeberg(),
		repo: row.repo_label(&config.project_dir),
		detail: row.detail(&config.project_dir),
		updated: row.updated_label(today_key),
		status: row.status_label(),
		copy_status: row.copy_status.label(),
		local_status: row.local_status.label(),
		local_path: local.map(|repo| repo.path.display().to_string()),
		local_path_relative,
		remotes,
		github_owner,
		github_name,
		github_clone_url,
		github_private: github.map(|repo| repo.private),
		github_pushed_at: github.and_then(|repo| repo.pushed_at.clone()),
		codeberg_remote_url: local
			.and_then(|repo| repo.codeberg.as_ref())
			.map(|remote| remote.url.clone()),
		codeberg_url: local.and_then(|repo| repo.codeberg_url.clone()),
		recommendation,
		risk_flags,
	}
}

fn recommendation(row: &RepoRow, risk_flags: &[&str]) -> &'static str {
	if risk_flags.contains(&"external_upstream_without_github_metadata") {
		return "review_external_upstream";
	}
	if row.is_local_origin_configured() {
		return "none";
	}
	if !row.is_on_github() {
		return if row.is_on_codeberg() {
			"none"
		} else {
			"create_private_codeberg_repo_and_push"
		};
	}
	if row.is_local() && row.is_on_codeberg() {
		return "update_origin";
	}
	if row.is_local() {
		return "copy_then_update_origin";
	}
	if row.is_on_codeberg() {
		return "none";
	}
	"copy_to_codeberg"
}

fn risk_flags(config: &Config, row: &RepoRow) -> Vec<&'static str> {
	let mut flags = Vec::new();
	if let Some(local) = &row.local {
		if local.github.is_none() {
			flags.push("no_github_remote");
		}
		if local.codeberg.is_some() {
			flags.push("codeberg_remote_present");
		}
		if local.remotes.contains_key("upstream") {
			flags.push("upstream_remote_present");
		}
		if local
			.github
			.as_ref()
			.is_some_and(|remote| remote.url.starts_with("git@github.com:"))
		{
			flags.push("ssh_github_remote_normalized_for_copy");
		}
		if local
			.path
			.strip_prefix(&config.project_dir)
			.unwrap_or(&local.path)
			.components()
			.any(|component| component.as_os_str() == "Ω archive")
		{
			flags.push("archive_path");
		}
		if row.github.is_none()
			&& let Some(remote) = &local.github
			&& config.github_username.as_deref() != Some(remote.owner.as_str())
		{
			flags.push("external_upstream_without_github_metadata");
		}
	}
	if row.github.as_ref().is_some_and(|repo| repo.private) {
		flags.push("private_github_repo");
	}
	if row.is_local() && !row.is_on_codeberg() {
		flags.push("origin_update_waits_for_codeberg");
	}
	flags
}

fn today_key_utc() -> i64 {
	let Ok(duration) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
		return 0;
	};
	let days = (duration.as_secs() / 86_400) as i64;
	let (year, month, day) = civil_from_days(days);
	year * 10_000 + month * 100 + day
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
	let z = days_since_epoch + 719_468;
	let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
	let doe = z - era * 146_097;
	let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
	let y = yoe + era * 400;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let day = doy - (153 * mp + 2) / 5 + 1;
	let month = mp + if mp < 10 { 3 } else { -9 };
	let year = y + if month <= 2 { 1 } else { 0 };
	(year, month, day)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		app::{App, AppEvent},
		git::{GithubRemote, LocalRepo, RemoteMap, forge_https_url},
	};
	use std::{collections::BTreeSet, path::PathBuf};

	#[test]
	fn export_marks_external_upstream_for_review() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo("other", "tool")])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		let inventory = build_inventory(&app.config, &app);

		assert_eq!(inventory.rows[0].repo, "other/tool");
		assert_eq!(inventory.rows[0].recommendation, "review_external_upstream");
		assert!(
			inventory.rows[0]
				.risk_flags
				.contains(&"external_upstream_without_github_metadata")
		);
		assert_eq!(
			inventory.rows[0].remotes.get("origin").unwrap(),
			"https://github.com/other/tool.git"
		);
	}

	fn test_config() -> Config {
		Config {
			project_dir: PathBuf::from("/tmp/dev"),
			github_token: Some("gh".to_string()),
			github_username: Some("mrgnw".to_string()),
			codeberg_token: Some("cb".to_string()),
			codeberg_username: Some("mrgnw".to_string()),
			codeberg_base_url: "https://codeberg.org".to_string(),
			description_prefix: String::new(),
			concurrency: 2,
			check_only: false,
			export_path: None,
			exclude_patterns: Vec::new(),
		}
	}

	fn local_repo(owner: &str, name: &str) -> LocalRepo {
		let github_url = format!("https://github.com/{owner}/{name}.git");
		LocalRepo {
			path: PathBuf::from(format!("/tmp/dev/{name}")),
			name: name.to_string(),
			remotes: RemoteMap::from([("origin".to_string(), github_url.clone())]),
			github: Some(GithubRemote {
				owner: owner.to_string(),
				name: name.to_string(),
				url: github_url,
			}),
			codeberg_url: Some(forge_https_url("https://codeberg.org", owner, name)),
			codeberg: None,
			updated_at: Some(20260519000000),
		}
	}

	#[test]
	fn export_flags_upstream_remotes() {
		let mut repo = local_repo("mrgnw", "blackcandy");
		repo.remotes.insert(
			"upstream".to_string(),
			"https://github.com/blackcandy-org/blackcandy.git".to_string(),
		);
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![repo])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		let inventory = build_inventory(&app.config, &app);

		assert!(
			inventory.rows[0]
				.risk_flags
				.contains(&"upstream_remote_present")
		);
		assert_eq!(inventory.rows[0].status, "upstream remote");
	}
}

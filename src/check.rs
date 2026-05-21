use crate::{codeberg, config::Config, git, github};
use reqwest::Client;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
	Ok,
	Warning,
	Failed,
}

impl CheckStatus {
	pub fn label(&self) -> &'static str {
		match self {
			CheckStatus::Ok => "ok",
			CheckStatus::Warning => "warn",
			CheckStatus::Failed => "fail",
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
	pub name: String,
	pub status: CheckStatus,
	pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
	pub items: Vec<CheckItem>,
}

impl CheckReport {
	pub fn passed(&self) -> bool {
		self.items
			.iter()
			.all(|item| item.status != CheckStatus::Failed)
	}

	pub fn failed_count(&self) -> usize {
		self.items
			.iter()
			.filter(|item| item.status == CheckStatus::Failed)
			.count()
	}

	pub fn summary_lines(&self) -> Vec<String> {
		self.items
			.iter()
			.map(|item| format!("{} {}: {}", item.status.label(), item.name, item.detail))
			.collect()
	}
}

pub async fn run_access_check(client: &Client, config: &Config) -> CheckReport {
	let mut items = Vec::new();

	items.push(check_presence(
		"github token",
		config.github_token.is_some(),
		"GITHUB_TOKEN or GH_TOKEN is set",
		"GITHUB_TOKEN or GH_TOKEN is missing",
	));
	items.push(check_presence(
		"codeberg token",
		config.codeberg_token.is_some(),
		"CODEBERG_TOKEN is set",
		"CODEBERG_TOKEN is missing",
	));

	check_local_directory(config, &mut items);
	check_github(client, config, &mut items).await;
	check_codeberg(client, config, &mut items).await;

	items.push(CheckItem {
		name: "codeberg migration permission".to_string(),
		status: CheckStatus::Warning,
		detail: "not fully checked because POST /api/v1/repos/migrate creates remote state"
			.to_string(),
	});

	CheckReport { items }
}

fn check_presence(name: &str, present: bool, ok: &str, failed: &str) -> CheckItem {
	if present {
		CheckItem {
			name: name.to_string(),
			status: CheckStatus::Ok,
			detail: ok.to_string(),
		}
	} else {
		CheckItem {
			name: name.to_string(),
			status: CheckStatus::Failed,
			detail: failed.to_string(),
		}
	}
}

fn check_local_directory(config: &Config, items: &mut Vec<CheckItem>) {
	if !config.project_dir.exists() {
		items.push(CheckItem {
			name: "local directory".to_string(),
			status: CheckStatus::Failed,
			detail: format!("{} does not exist", config.project_dir.display()),
		});
		return;
	}

	if !config.project_dir.is_dir() {
		items.push(CheckItem {
			name: "local directory".to_string(),
			status: CheckStatus::Failed,
			detail: format!("{} is not a directory", config.project_dir.display()),
		});
		return;
	}

	match git::discover_local_repos(
		&config.project_dir,
		&config.codeberg_base_url,
		config.codeberg_username.as_deref(),
		&config.exclude_patterns,
	) {
		Ok(repos) => {
			let github_backed = repos.iter().filter(|repo| repo.github.is_some()).count();
			items.push(CheckItem {
				name: "local directory".to_string(),
				status: CheckStatus::Ok,
				detail: format!(
					"scanned {}; found {} repos, {} with GitHub remotes",
					config.project_dir.display(),
					repos.len(),
					github_backed
				),
			});
		}
		Err(error) => items.push(CheckItem {
			name: "local directory".to_string(),
			status: CheckStatus::Failed,
			detail: error.to_string(),
		}),
	}
}

async fn check_github(client: &Client, config: &Config, items: &mut Vec<CheckItem>) {
	let Some(token) = config.github_token.as_deref() else {
		return;
	};

	match github::fetch_login(client, token).await {
		Ok(login) => items.push(CheckItem {
			name: "github identity".to_string(),
			status: CheckStatus::Ok,
			detail: format!("authenticated as {login}"),
		}),
		Err(error) => {
			items.push(CheckItem {
				name: "github identity".to_string(),
				status: CheckStatus::Failed,
				detail: error.to_string(),
			});
			return;
		}
	}

	match github::fetch_repos(client, token).await {
		Ok(repos) => items.push(CheckItem {
			name: "github repo listing".to_string(),
			status: CheckStatus::Ok,
			detail: format!("can list {} repositories", repos.len()),
		}),
		Err(error) => items.push(CheckItem {
			name: "github repo listing".to_string(),
			status: CheckStatus::Failed,
			detail: error.to_string(),
		}),
	}
}

async fn check_codeberg(client: &Client, config: &Config, items: &mut Vec<CheckItem>) {
	if config.codeberg_username.is_none() {
		items.push(CheckItem {
			name: "codeberg target owner".to_string(),
			status: CheckStatus::Warning,
			detail: "CODEBERG_USERNAME is not set; token identity will be used if detectable"
				.to_string(),
		});
	}

	if let Some(configured_owner) = config.codeberg_username.as_deref() {
		items.push(CheckItem {
			name: "codeberg target owner".to_string(),
			status: CheckStatus::Ok,
			detail: format!("configured as {configured_owner}"),
		});
	}

	if config.codeberg_token.is_none() {
		return;
	}

	match codeberg::fetch_login(client, config).await {
		Ok(login) => items.push(CheckItem {
			name: "codeberg identity".to_string(),
			status: CheckStatus::Ok,
			detail: format!("authenticated as {login}"),
		}),
		Err(error) => {
			items.push(CheckItem {
				name: "codeberg identity".to_string(),
				status: CheckStatus::Failed,
				detail: error.to_string(),
			});
			return;
		}
	}

	match codeberg::fetch_repo_names(client, config).await {
		Ok(repos) => items.push(CheckItem {
			name: "codeberg repo listing".to_string(),
			status: CheckStatus::Ok,
			detail: format!("can list {} repositories", repos.len()),
		}),
		Err(error) => items.push(CheckItem {
			name: "codeberg repo listing".to_string(),
			status: CheckStatus::Failed,
			detail: error.to_string(),
		}),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn report_passes_when_no_items_failed() {
		let report = CheckReport {
			items: vec![
				CheckItem {
					name: "github token".to_string(),
					status: CheckStatus::Ok,
					detail: "present".to_string(),
				},
				CheckItem {
					name: "migration dry run".to_string(),
					status: CheckStatus::Warning,
					detail: "not possible without creating a repo".to_string(),
				},
			],
		};

		assert!(report.passed());
		assert_eq!(report.failed_count(), 0);
	}

	#[test]
	fn report_fails_when_any_item_failed() {
		let report = CheckReport {
			items: vec![
				CheckItem {
					name: "github token".to_string(),
					status: CheckStatus::Ok,
					detail: "present".to_string(),
				},
				CheckItem {
					name: "codeberg token".to_string(),
					status: CheckStatus::Failed,
					detail: "missing".to_string(),
				},
			],
		};

		assert!(!report.passed());
		assert_eq!(report.failed_count(), 1);
	}

	#[test]
	fn summary_lines_include_status_name_and_detail() {
		let report = CheckReport {
			items: vec![CheckItem {
				name: "local directory".to_string(),
				status: CheckStatus::Ok,
				detail: "/Users/m/dev".to_string(),
			}],
		};

		assert_eq!(
			report.summary_lines(),
			vec!["ok local directory: /Users/m/dev"]
		);
	}
}

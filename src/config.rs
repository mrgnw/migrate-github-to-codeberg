use anyhow::{Result, bail};
use std::{env, path::PathBuf};

#[derive(Debug, Clone)]
pub struct Config {
	pub project_dir: PathBuf,
	pub github_token: Option<String>,
	pub github_username: Option<String>,
	pub codeberg_token: Option<String>,
	pub codeberg_username: Option<String>,
	pub codeberg_base_url: String,
	pub description_prefix: String,
	pub concurrency: usize,
	pub check_only: bool,
	pub export_path: Option<PathBuf>,
	pub exclude_patterns: Vec<String>,
}

impl Config {
	pub fn from_env_args() -> Result<Self> {
		let mut project_dir = env::var_os("MIGRATE_PROJECT_DIR")
			.map(PathBuf::from)
			.unwrap_or_else(default_project_dir);
		let mut check_only = false;
		let mut export_path = None;
		let mut exclude_patterns = split_env_list("MIGRATE_EXCLUDE");

		let mut args = env::args().skip(1);
		while let Some(arg) = args.next() {
			match arg.as_str() {
				"--dir" => {
					let Some(value) = args.next() else {
						bail!("--dir requires a path");
					};
					project_dir = PathBuf::from(value);
				}
				"--check" => {
					check_only = true;
				}
				"--export" => {
					let Some(value) = args.next() else {
						bail!("--export requires a path");
					};
					export_path = Some(PathBuf::from(value));
				}
				"--exclude" => {
					let Some(value) = args.next() else {
						bail!("--exclude requires a path prefix");
					};
					exclude_patterns.push(value);
				}
				"--help" | "-h" => {
					print_help();
					std::process::exit(0);
				}
				unknown => bail!("unknown argument: {unknown}"),
			}
		}

		Ok(Self {
			project_dir,
			github_token: first_env(&["GITHUB_TOKEN", "GH_TOKEN"]),
			github_username: first_env(&["GITHUB_USERNAME", "GITHUB_USER"]),
			codeberg_token: first_env(&["CODEBERG_TOKEN"]),
			codeberg_username: first_env(&["CODEBERG_USERNAME", "CODEBERG_USER"]),
			codeberg_base_url: env::var("CODEBERG_BASE_URL")
				.unwrap_or_else(|_| "https://codeberg.org".to_string())
				.trim_end_matches('/')
				.to_string(),
			description_prefix: env::var("DESCRIPTION_PREFIX").unwrap_or_default(),
			concurrency: env::var("MIGRATE_CONCURRENCY")
				.ok()
				.and_then(|value| value.parse::<usize>().ok())
				.filter(|value| *value > 0 && *value <= 8)
				.unwrap_or(4),
			check_only,
			export_path,
			exclude_patterns,
		})
	}

	pub fn ready_for_copy(&self) -> Result<()> {
		if self.github_token.is_none() {
			bail!("GITHUB_TOKEN or GH_TOKEN is required to copy repositories");
		}
		if self.codeberg_token.is_none() {
			bail!("CODEBERG_TOKEN is required to copy repositories");
		}
		if self.github_username.is_none() {
			bail!("GITHUB_USERNAME is required; token auto-detection failed or was unavailable");
		}
		if self.codeberg_username.is_none() {
			bail!("CODEBERG_USERNAME is required; token auto-detection failed or was unavailable");
		}
		Ok(())
	}

	pub fn ready_for_local_push(&self) -> Result<()> {
		if self.codeberg_token.is_none() {
			bail!("CODEBERG_TOKEN is required to create and push local repositories");
		}
		if self.codeberg_username.is_none() {
			bail!("CODEBERG_USERNAME is required; token auto-detection failed or was unavailable");
		}
		Ok(())
	}
}

fn default_project_dir() -> PathBuf {
	env::var_os("HOME")
		.map(PathBuf::from)
		.map(|home| home.join("dev"))
		.unwrap_or_else(|| PathBuf::from("."))
}

fn first_env(names: &[&str]) -> Option<String> {
	names.iter().find_map(|name| {
		env::var(name)
			.ok()
			.map(|value| value.trim().to_string())
			.filter(|value| !value.is_empty())
	})
}

fn split_env_list(name: &str) -> Vec<String> {
	env::var(name)
		.ok()
		.map(|value| {
			value
				.split(',')
				.map(str::trim)
				.filter(|value| !value.is_empty())
				.map(ToString::to_string)
				.collect()
		})
		.unwrap_or_default()
}

fn print_help() {
	println!(
		"migrate-github-to-codeberg-tui\n\n\
		Usage:\n  cargo run -- --dir \"$HOME/dev\"\n  cargo run -- --check --dir \"$HOME/dev\"\n  cargo run -- --export inventory.json --dir \"$HOME/dev\"\n  cargo run -- --dir \"$HOME/dev\" --exclude \"Ω archive\"\n\n\
		Environment:\n  GITHUB_TOKEN or GH_TOKEN\n  CODEBERG_TOKEN\n  GITHUB_USERNAME optional\n  CODEBERG_USERNAME optional\n  MIGRATE_PROJECT_DIR optional\n  MIGRATE_EXCLUDE optional comma-separated path prefixes\n  MIGRATE_CONCURRENCY optional, 1-8, default 4\n"
	);
}

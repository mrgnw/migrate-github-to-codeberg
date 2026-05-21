use anyhow::{Context, Result, bail};
use std::{
	collections::{BTreeMap, VecDeque},
	env,
	error::Error,
	fmt, fs,
	io::Write,
	path::{Path, PathBuf},
	process::Command,
};

const MAX_SCAN_DEPTH: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRemote {
	pub owner: String,
	pub name: String,
	pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeRemote {
	pub owner: String,
	pub name: String,
	pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRepo {
	pub path: PathBuf,
	pub name: String,
	pub remotes: RemoteMap,
	pub github: Option<GithubRemote>,
	pub codeberg: Option<ForgeRemote>,
	pub codeberg_url: Option<String>,
	pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteCommand {
	Rename { from: String, to: String },
	Add { name: String, url: String },
	SetUrl { name: String, url: String },
}

impl RemoteCommand {
	pub fn apply(&self, repo_path: &Path) -> Result<()> {
		let mut command = Command::new("git");
		command.arg("-C").arg(repo_path);

		match self {
			RemoteCommand::Rename { from, to } => {
				command.args(["remote", "rename", from, to]);
			}
			RemoteCommand::Add { name, url } => {
				command.args(["remote", "add", name, url]);
			}
			RemoteCommand::SetUrl { name, url } => {
				command.args(["remote", "set-url", name, url]);
			}
		}

		let output = command.output().with_context(|| {
			format!(
				"failed to run git remote command in {}",
				repo_path.display()
			)
		})?;
		if !output.status.success() {
			let stderr = String::from_utf8_lossy(&output.stderr);
			bail!("{}", stderr.trim());
		}

		Ok(())
	}

	pub fn label(&self) -> String {
		match self {
			RemoteCommand::Rename { from, to } => format!("git remote rename {from} {to}"),
			RemoteCommand::Add { name, url } => format!("git remote add {name} {url}"),
			RemoteCommand::SetUrl { name, url } => format!("git remote set-url {name} {url}"),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemotePlanError {
	ConflictingOriginGh { current: String, expected: String },
	OriginIsNotGithub { current: String },
}

impl fmt::Display for RemotePlanError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			RemotePlanError::ConflictingOriginGh { current, expected } => write!(
				formatter,
				"origin-gh points to {current}, expected preserved GitHub remote {expected}"
			),
			RemotePlanError::OriginIsNotGithub { current } => {
				write!(
					formatter,
					"origin is not the expected GitHub remote: {current}"
				)
			}
		}
	}
}

impl Error for RemotePlanError {}

pub type RemoteMap = BTreeMap<String, String>;

pub fn parse_github_remote(url: &str) -> Option<GithubRemote> {
	let (owner, repo) = if let Some(path) = url.strip_prefix("https://github.com/") {
		split_owner_repo(path)?
	} else if let Some(path) = url.strip_prefix("http://github.com/") {
		split_owner_repo(path)?
	} else if let Some(path) = url.strip_prefix("git@github.com:") {
		split_owner_repo(path)?
	} else if let Some(path) = url.strip_prefix("ssh://git@github.com/") {
		split_owner_repo(path)?
	} else {
		return None;
	};

	Some(GithubRemote {
		owner: owner.to_string(),
		name: repo.trim_end_matches(".git").to_string(),
		url: url.to_string(),
	})
}

pub fn parse_forge_remote(base_url: &str, url: &str) -> Option<ForgeRemote> {
	let host = forge_host(base_url)?;
	let https_prefix = format!("https://{host}/");
	let http_prefix = format!("http://{host}/");
	let ssh_prefix = format!("git@{host}:");
	let ssh_url_prefix = format!("ssh://git@{host}/");

	let (owner, repo) = if let Some(path) = url.strip_prefix(&https_prefix) {
		split_owner_repo(path)?
	} else if let Some(path) = url.strip_prefix(&http_prefix) {
		split_owner_repo(path)?
	} else if let Some(path) = url.strip_prefix(&ssh_prefix) {
		split_owner_repo(path)?
	} else if let Some(path) = url.strip_prefix(&ssh_url_prefix) {
		split_owner_repo(path)?
	} else {
		return None;
	};

	Some(ForgeRemote {
		owner: owner.to_string(),
		name: repo.trim_end_matches(".git").to_string(),
		url: url.to_string(),
	})
}

pub fn github_https_url(remote: &GithubRemote) -> String {
	forge_https_url("https://github.com", &remote.owner, &remote.name)
}

pub fn codeberg_https_url(owner: &str, repo: &str) -> String {
	forge_https_url("https://codeberg.org", owner, repo)
}

pub fn forge_https_url(base_url: &str, owner: &str, repo: &str) -> String {
	format!("{}/{owner}/{repo}.git", base_url.trim_end_matches('/'))
}

pub fn plan_origin_update(
	remotes: &RemoteMap,
	github_url: &str,
	codeberg_url: &str,
) -> Result<Vec<RemoteCommand>, RemotePlanError> {
	if let Some(origin_gh) = remotes.get("origin-gh")
		&& origin_gh != github_url
	{
		return Err(RemotePlanError::ConflictingOriginGh {
			current: origin_gh.clone(),
			expected: github_url.to_string(),
		});
	}

	let Some(origin) = remotes.get("origin") else {
		if remotes.contains_key("origin-gh") {
			return Ok(vec![RemoteCommand::Add {
				name: "origin".to_string(),
				url: codeberg_url.to_string(),
			}]);
		}
		return Ok(Vec::new());
	};

	if origin == codeberg_url {
		if remotes.contains_key("origin-gh") {
			return Ok(Vec::new());
		}
		return Ok(vec![RemoteCommand::Add {
			name: "origin-gh".to_string(),
			url: github_url.to_string(),
		}]);
	}

	if origin != github_url {
		return Err(RemotePlanError::OriginIsNotGithub {
			current: origin.clone(),
		});
	}

	if remotes.contains_key("origin-gh") {
		Ok(vec![RemoteCommand::SetUrl {
			name: "origin".to_string(),
			url: codeberg_url.to_string(),
		}])
	} else {
		Ok(vec![
			RemoteCommand::Rename {
				from: "origin".to_string(),
				to: "origin-gh".to_string(),
			},
			RemoteCommand::Add {
				name: "origin".to_string(),
				url: codeberg_url.to_string(),
			},
		])
	}
}

pub fn discover_local_repos(
	root: &Path,
	codeberg_base_url: &str,
	codeberg_owner: Option<&str>,
	exclude_patterns: &[String],
) -> Result<Vec<LocalRepo>> {
	let mut repos = Vec::new();
	let mut queue = VecDeque::from([(root.to_path_buf(), 0usize)]);

	while let Some((dir, depth)) = queue.pop_front() {
		if depth > MAX_SCAN_DEPTH
			|| should_skip_dir(&dir)
			|| path_is_excluded(root, &dir, exclude_patterns)
		{
			continue;
		}

		let git_marker = dir.join(".git");
		if git_marker.exists() {
			if let Ok(repo) = inspect_local_repo(&dir, codeberg_base_url, codeberg_owner) {
				repos.push(repo);
			}
			continue;
		}

		let Ok(entries) = fs::read_dir(&dir) else {
			continue;
		};
		for entry in entries.flatten() {
			let path = entry.path();
			let Ok(file_type) = entry.file_type() else {
				continue;
			};
			if file_type.is_dir() && !file_type.is_symlink() {
				queue.push_back((path, depth + 1));
			}
		}
	}

	repos.sort_by(|a, b| a.path.cmp(&b.path));
	Ok(repos)
}

pub fn inspect_local_repo(
	path: &Path,
	codeberg_base_url: &str,
	codeberg_owner: Option<&str>,
) -> Result<LocalRepo> {
	let remotes = read_remote_map(path)?;
	let github = find_github_remote(&remotes);
	let codeberg = find_forge_remote(&remotes, codeberg_base_url);
	let name = path
		.file_name()
		.and_then(|name| name.to_str())
		.unwrap_or("repo")
		.to_string();
	let codeberg_repo_name = github
		.as_ref()
		.map(|remote| remote.name.as_str())
		.or_else(|| codeberg.as_ref().map(|remote| remote.name.as_str()))
		.unwrap_or(&name);
	let codeberg_url = codeberg
		.as_ref()
		.map(|remote| remote.url.clone())
		.or_else(|| {
			codeberg_owner
				.map(|owner| forge_https_url(codeberg_base_url, owner, codeberg_repo_name))
		});
	let updated_at = read_last_commit_sort_key(path).ok();

	Ok(LocalRepo {
		path: path.to_path_buf(),
		name,
		remotes,
		github,
		codeberg,
		codeberg_url,
		updated_at,
	})
}

pub fn read_remote_map(path: &Path) -> Result<RemoteMap> {
	let output = Command::new("git")
		.arg("-C")
		.arg(path)
		.args(["remote"])
		.output()
		.with_context(|| format!("failed to list git remotes in {}", path.display()))?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		bail!("{}", stderr.trim());
	}

	let mut remotes = RemoteMap::new();
	for remote in String::from_utf8_lossy(&output.stdout).lines() {
		let url = read_remote_url(path, remote)?;
		remotes.insert(remote.to_string(), url);
	}

	Ok(remotes)
}

pub fn execute_origin_update(
	path: &Path,
	github_url: &str,
	codeberg_url: &str,
) -> Result<Vec<String>> {
	let remotes = read_remote_map(path)?;
	let commands = plan_origin_update(&remotes, github_url, codeberg_url)?;
	let labels = commands
		.iter()
		.map(RemoteCommand::label)
		.collect::<Vec<_>>();
	for command in commands {
		command.apply(path)?;
	}
	Ok(labels)
}

pub fn execute_local_codeberg_push(
	path: &Path,
	codeberg_url: &str,
	codeberg_username: &str,
	codeberg_token: &str,
) -> Result<Vec<String>> {
	let mut labels = ensure_codeberg_origin(path, codeberg_url)?;
	if !has_local_refs(path)? {
		labels.push("no local branches to push".to_string());
		return Ok(labels);
	}

	let askpass = write_askpass_script()?;
	run_git_push(
		path,
		codeberg_username,
		codeberg_token,
		&askpass,
		["push", "-u", "origin", "--all"],
	)?;
	labels.push("git push -u origin --all".to_string());
	run_git_push(
		path,
		codeberg_username,
		codeberg_token,
		&askpass,
		["push", "origin", "--tags"],
	)?;
	labels.push("git push origin --tags".to_string());
	let _ = fs::remove_file(askpass);
	Ok(labels)
}

pub fn ensure_codeberg_origin(path: &Path, codeberg_url: &str) -> Result<Vec<String>> {
	let remotes = read_remote_map(path)?;
	let Some(origin) = remotes.get("origin") else {
		let command = RemoteCommand::Add {
			name: "origin".to_string(),
			url: codeberg_url.to_string(),
		};
		let label = command.label();
		command.apply(path)?;
		return Ok(vec![label]);
	};

	if origin == codeberg_url {
		return Ok(Vec::new());
	}

	bail!("origin exists and is not the Codeberg remote: {origin}");
}

fn read_remote_url(path: &Path, remote: &str) -> Result<String> {
	let output = Command::new("git")
		.arg("-C")
		.arg(path)
		.args(["remote", "get-url", remote])
		.output()
		.with_context(|| {
			format!(
				"failed to read git remote {remote} url in {}",
				path.display()
			)
		})?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		bail!("{}", stderr.trim());
	}

	Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn read_last_commit_sort_key(path: &Path) -> Result<i64> {
	let output = Command::new("git")
		.arg("-C")
		.arg(path)
		.args(["log", "-1", "--date=format:%Y%m%d%H%M%S", "--format=%cd"])
		.output()
		.with_context(|| format!("failed to read last commit date in {}", path.display()))?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		bail!("{}", stderr.trim());
	}

	let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
	value
		.parse::<i64>()
		.with_context(|| format!("invalid git commit date: {value}"))
}

fn find_github_remote(remotes: &RemoteMap) -> Option<GithubRemote> {
	for preferred in ["origin", "origin-gh"] {
		if let Some(url) = remotes
			.get(preferred)
			.and_then(|url| parse_github_remote(url))
		{
			return Some(url);
		}
	}

	remotes.values().find_map(|url| parse_github_remote(url))
}

fn find_forge_remote(remotes: &RemoteMap, base_url: &str) -> Option<ForgeRemote> {
	for preferred in ["origin", "origin-cb", "origin-codeberg"] {
		if let Some(url) = remotes
			.get(preferred)
			.and_then(|url| parse_forge_remote(base_url, url))
		{
			return Some(url);
		}
	}

	remotes
		.values()
		.find_map(|url| parse_forge_remote(base_url, url))
}

fn forge_host(base_url: &str) -> Option<&str> {
	let without_scheme = base_url
		.strip_prefix("https://")
		.or_else(|| base_url.strip_prefix("http://"))
		.unwrap_or(base_url);
	without_scheme
		.split('/')
		.next()
		.filter(|host| !host.is_empty())
}

pub fn path_is_excluded(root: &Path, path: &Path, patterns: &[String]) -> bool {
	let Ok(relative) = path.strip_prefix(root) else {
		return false;
	};
	let relative = relative.display().to_string();
	if relative.is_empty() {
		return false;
	}

	patterns.iter().any(|pattern| {
		relative == *pattern
			|| relative.starts_with(&format!("{pattern}/"))
			|| path.file_name().and_then(|name| name.to_str()) == Some(pattern.as_str())
	})
}

fn has_local_refs(path: &Path) -> Result<bool> {
	let output = Command::new("git")
		.arg("-C")
		.arg(path)
		.args(["for-each-ref", "--format=%(refname)", "refs/heads"])
		.output()
		.with_context(|| format!("failed to list local branches in {}", path.display()))?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		bail!("{}", stderr.trim());
	}

	Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

fn run_git_push<const N: usize>(
	path: &Path,
	codeberg_username: &str,
	codeberg_token: &str,
	askpass: &Path,
	args: [&str; N],
) -> Result<()> {
	let output = Command::new("git")
		.arg("-C")
		.arg(path)
		.args(args)
		.env("GIT_TERMINAL_PROMPT", "0")
		.env("GIT_ASKPASS", askpass)
		.env("CODEBERG_GIT_USERNAME", codeberg_username)
		.env("CODEBERG_GIT_TOKEN", codeberg_token)
		.output()
		.with_context(|| format!("failed to push {}", path.display()))?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		bail!("{}", stderr.trim());
	}

	Ok(())
}

fn write_askpass_script() -> Result<PathBuf> {
	let path = env::temp_dir().join(format!("migrate-cbg-askpass-{}.sh", std::process::id()));
	let mut file = fs::File::create(&path)
		.with_context(|| format!("failed to create askpass script {}", path.display()))?;
	file.write_all(
		br#"#!/bin/sh
case "$1" in
	*Username*) printf '%s\n' "$CODEBERG_GIT_USERNAME" ;;
	*) printf '%s\n' "$CODEBERG_GIT_TOKEN" ;;
esac
"#,
	)
	.with_context(|| format!("failed to write askpass script {}", path.display()))?;
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
			.with_context(|| format!("failed to chmod askpass script {}", path.display()))?;
	}
	Ok(path)
}

fn split_owner_repo(path: &str) -> Option<(&str, &str)> {
	let mut parts = path.trim_matches('/').split('/');
	let owner = parts.next()?;
	let repo = parts.next()?;
	if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
		return None;
	}
	Some((owner, repo))
}

fn should_skip_dir(path: &Path) -> bool {
	let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
		return false;
	};

	matches!(
		name,
		".git"
			| ".stversions"
			| ".cache"
			| ".ruff_cache"
			| "node_modules"
			| "target"
			| "dist" | "build"
			| ".venv" | "venv"
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_common_github_remote_urls() {
		let cases = [
			(
				"https://github.com/LionyxML/migrate-github-to-codeberg.git",
				"LionyxML",
				"migrate-github-to-codeberg",
			),
			("git@github.com:owner/repo.git", "owner", "repo"),
			("ssh://git@github.com/owner/repo.git", "owner", "repo"),
			("https://github.com/owner/repo", "owner", "repo"),
		];

		for (url, owner, name) in cases {
			let remote = parse_github_remote(url).expect(url);
			assert_eq!(remote.owner, owner);
			assert_eq!(remote.name, name);
			assert_eq!(remote.url, url);
		}
	}

	#[test]
	fn rejects_non_github_remotes() {
		assert_eq!(
			parse_github_remote("https://codeberg.org/owner/repo.git"),
			None
		);
		assert_eq!(parse_github_remote("git@example.com:owner/repo.git"), None);
		assert_eq!(parse_github_remote("not a remote"), None);
	}

	#[test]
	fn parses_codeberg_remotes_for_configured_forge() {
		let remote = parse_forge_remote(
			"https://codeberg.org",
			"git@codeberg.org:mrgnw/forgejo-mcp.git",
		)
		.unwrap();

		assert_eq!(
			remote,
			ForgeRemote {
				owner: "mrgnw".to_string(),
				name: "forgejo-mcp".to_string(),
				url: "git@codeberg.org:mrgnw/forgejo-mcp.git".to_string(),
			}
		);
	}

	#[test]
	fn normalizes_github_remote_to_https_for_copy() {
		let remote = parse_github_remote("git@github.com:mrgnw/scripts.git").unwrap();

		assert_eq!(
			github_https_url(&remote),
			"https://github.com/mrgnw/scripts.git"
		);
	}

	#[test]
	fn path_prefix_exclusion_matches_nested_paths() {
		assert!(path_is_excluded(
			Path::new("/tmp/dev"),
			Path::new("/tmp/dev/Ω archive/project"),
			&["Ω archive".to_string()]
		));
		assert!(!path_is_excluded(
			Path::new("/tmp/dev"),
			Path::new("/tmp/dev/archive-adjacent/project"),
			&["Ω archive".to_string()]
		));
	}

	#[test]
	fn plans_rename_origin_then_add_codeberg_origin() {
		let github_url = "https://github.com/owner/repo.git";
		let codeberg_url = "https://codeberg.org/me/repo.git";
		let remotes = RemoteMap::from([("origin".to_string(), github_url.to_string())]);

		let plan = plan_origin_update(&remotes, github_url, codeberg_url).unwrap();

		assert_eq!(
			plan,
			vec![
				RemoteCommand::Rename {
					from: "origin".to_string(),
					to: "origin-gh".to_string(),
				},
				RemoteCommand::Add {
					name: "origin".to_string(),
					url: codeberg_url.to_string(),
				},
			],
		);
	}

	#[test]
	fn plans_set_origin_when_origin_gh_already_preserves_github() {
		let github_url = "https://github.com/owner/repo.git";
		let codeberg_url = "https://codeberg.org/me/repo.git";
		let remotes = RemoteMap::from([
			("origin".to_string(), github_url.to_string()),
			("origin-gh".to_string(), github_url.to_string()),
		]);

		let plan = plan_origin_update(&remotes, github_url, codeberg_url).unwrap();

		assert_eq!(
			plan,
			vec![RemoteCommand::SetUrl {
				name: "origin".to_string(),
				url: codeberg_url.to_string(),
			}],
		);
	}

	#[test]
	fn refuses_to_overwrite_conflicting_origin_gh() {
		let github_url = "https://github.com/owner/repo.git";
		let codeberg_url = "https://codeberg.org/me/repo.git";
		let remotes = RemoteMap::from([
			("origin".to_string(), github_url.to_string()),
			(
				"origin-gh".to_string(),
				"https://github.com/other/repo.git".to_string(),
			),
		]);

		let err = plan_origin_update(&remotes, github_url, codeberg_url).unwrap_err();

		assert_eq!(
			err,
			RemotePlanError::ConflictingOriginGh {
				current: "https://github.com/other/repo.git".to_string(),
				expected: github_url.to_string(),
			},
		);
	}
}

use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

const GITHUB_API: &str = "https://api.github.com";
const MAX_PAGES: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRepo {
	pub owner: String,
	pub name: String,
	pub clone_url: String,
	pub description: Option<String>,
	pub private: bool,
	pub pushed_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GithubUserResponse {
	login: String,
}

#[derive(Debug, Deserialize)]
struct GithubOwnerResponse {
	login: String,
}

#[derive(Debug, Deserialize)]
struct GithubRepoResponse {
	name: String,
	clone_url: String,
	description: Option<String>,
	private: bool,
	pushed_at: Option<String>,
	owner: GithubOwnerResponse,
}

pub async fn fetch_login(client: &Client, token: &str) -> Result<String> {
	let response = github_get(client, token, &format!("{GITHUB_API}/user")).await?;
	let user = response
		.json::<GithubUserResponse>()
		.await
		.context("failed to decode GitHub user response")?;
	Ok(user.login)
}

pub async fn fetch_repos(client: &Client, token: &str) -> Result<Vec<GithubRepo>> {
	let mut repos = Vec::new();

	for page in 1..=MAX_PAGES {
		let url = format!(
			"{GITHUB_API}/user/repos?per_page=100&page={page}&sort=pushed&direction=desc&type=all"
		);
		let response = github_get(client, token, &url).await?;
		let page_repos = response
			.json::<Vec<GithubRepoResponse>>()
			.await
			.context("failed to decode GitHub repositories response")?;

		if page_repos.is_empty() {
			break;
		}

		repos.extend(page_repos.into_iter().map(|repo| GithubRepo {
			owner: repo.owner.login,
			name: repo.name,
			clone_url: repo.clone_url,
			description: repo.description,
			private: repo.private,
			pushed_at: repo.pushed_at,
		}));
	}

	Ok(repos)
}

async fn github_get(client: &Client, token: &str, url: &str) -> Result<reqwest::Response> {
	let response = client
		.get(url)
		.header("Accept", "application/vnd.github+json")
		.bearer_auth(token)
		.send()
		.await
		.with_context(|| format!("GitHub request failed: {url}"))?;

	if response.status() == StatusCode::UNAUTHORIZED {
		bail!("GitHub token was rejected");
	}
	if !response.status().is_success() {
		let status = response.status();
		let body = response.text().await.unwrap_or_default();
		bail!("GitHub request failed with HTTP {status}: {body}");
	}

	Ok(response)
}

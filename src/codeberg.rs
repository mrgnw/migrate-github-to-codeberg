use crate::{config::Config, github::GithubRepo};
use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const MAX_PAGES: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyOutcome {
	Copied,
	AlreadyExists,
	Failed(String),
}

#[derive(Debug, Deserialize)]
struct CodebergUserResponse {
	login: Option<String>,
	username: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodebergRepoResponse {
	name: String,
}

#[derive(Debug, Deserialize)]
struct CodebergErrorResponse {
	message: Option<String>,
}

#[derive(Debug, Serialize)]
struct MigrationPayload<'a> {
	auth_username: &'a str,
	auth_token: &'a str,
	clone_addr: &'a str,
	private: bool,
	repo_name: &'a str,
	repo_owner: &'a str,
	service: &'a str,
	description: String,
}

#[derive(Debug, Serialize)]
struct CreateRepoPayload<'a> {
	name: &'a str,
	description: String,
	private: bool,
	auto_init: bool,
}

pub async fn fetch_login(client: &Client, config: &Config) -> Result<String> {
	let token = config
		.codeberg_token
		.as_deref()
		.context("CODEBERG_TOKEN is required")?;
	let response = codeberg_get(client, config, token, "/api/v1/user").await?;
	let user = response
		.json::<CodebergUserResponse>()
		.await
		.context("failed to decode Codeberg user response")?;
	user.login
		.or(user.username)
		.context("Codeberg user response did not include a username")
}

pub async fn fetch_repo_names(client: &Client, config: &Config) -> Result<BTreeSet<String>> {
	let token = config
		.codeberg_token
		.as_deref()
		.context("CODEBERG_TOKEN is required")?;
	let mut names = BTreeSet::new();

	for page in 1..=MAX_PAGES {
		let path = format!("/api/v1/user/repos?limit=50&page={page}");
		let response = codeberg_get(client, config, token, &path).await?;
		let repos = response
			.json::<Vec<CodebergRepoResponse>>()
			.await
			.context("failed to decode Codeberg repositories response")?;

		if repos.is_empty() {
			break;
		}

		names.extend(repos.into_iter().map(|repo| repo.name));
	}

	Ok(names)
}

pub async fn migrate_repo(client: &Client, config: &Config, repo: &GithubRepo) -> CopyOutcome {
	let ready = config.ready_for_copy();
	if let Err(error) = ready {
		return CopyOutcome::Failed(error.to_string());
	}

	let github_username = config.github_username.as_deref().unwrap_or_default();
	let github_token = config.github_token.as_deref().unwrap_or_default();
	let codeberg_username = config.codeberg_username.as_deref().unwrap_or_default();
	let codeberg_token = config.codeberg_token.as_deref().unwrap_or_default();
	let description = format!(
		"{}{}",
		config.description_prefix,
		repo.description.clone().unwrap_or_default()
	);
	let payload = MigrationPayload {
		auth_username: github_username,
		auth_token: github_token,
		clone_addr: &repo.clone_url,
		private: repo.private,
		repo_name: &repo.name,
		repo_owner: codeberg_username,
		service: "github",
		description,
	};
	let url = format!("{}/api/v1/repos/migrate", config.codeberg_base_url);

	let response = client
		.post(url)
		.header("Authorization", format!("token {codeberg_token}"))
		.json(&payload)
		.send()
		.await;

	let Ok(response) = response else {
		return CopyOutcome::Failed("Codeberg migration request failed".to_string());
	};

	match response.status() {
		StatusCode::CREATED => CopyOutcome::Copied,
		StatusCode::CONFLICT => CopyOutcome::AlreadyExists,
		status if status.is_success() => CopyOutcome::Copied,
		status => {
			let body = response.text().await.unwrap_or_default();
			let message = serde_json::from_str::<CodebergErrorResponse>(&body)
				.ok()
				.and_then(|error| error.message)
				.filter(|message| !message.is_empty())
				.unwrap_or(body);
			CopyOutcome::Failed(format!("HTTP {status}: {message}"))
		}
	}
}

pub async fn create_private_repo(client: &Client, config: &Config, repo_name: &str) -> CopyOutcome {
	let ready = config.ready_for_local_push();
	if let Err(error) = ready {
		return CopyOutcome::Failed(error.to_string());
	}

	let codeberg_token = config.codeberg_token.as_deref().unwrap_or_default();
	let description = if config.description_prefix.is_empty() {
		String::new()
	} else {
		config.description_prefix.clone()
	};
	let payload = CreateRepoPayload {
		name: repo_name,
		description,
		private: true,
		auto_init: false,
	};
	let url = format!("{}/api/v1/user/repos", config.codeberg_base_url);

	let response = client
		.post(url)
		.header("Authorization", format!("token {codeberg_token}"))
		.json(&payload)
		.send()
		.await;

	let Ok(response) = response else {
		return CopyOutcome::Failed("Codeberg repository create request failed".to_string());
	};

	match response.status() {
		StatusCode::CREATED => CopyOutcome::Copied,
		StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY => CopyOutcome::AlreadyExists,
		status if status.is_success() => CopyOutcome::Copied,
		status => {
			let body = response.text().await.unwrap_or_default();
			let message = serde_json::from_str::<CodebergErrorResponse>(&body)
				.ok()
				.and_then(|error| error.message)
				.filter(|message| !message.is_empty())
				.unwrap_or(body);
			CopyOutcome::Failed(format!("HTTP {status}: {message}"))
		}
	}
}

async fn codeberg_get(
	client: &Client,
	config: &Config,
	token: &str,
	path: &str,
) -> Result<reqwest::Response> {
	let response = client
		.get(format!("{}{}", config.codeberg_base_url, path))
		.header("Authorization", format!("token {token}"))
		.send()
		.await
		.with_context(|| format!("Codeberg request failed: {path}"))?;

	if !response.status().is_success() {
		let status = response.status();
		let body = response.text().await.unwrap_or_default();
		bail!("Codeberg request failed with HTTP {status}: {body}");
	}

	Ok(response)
}

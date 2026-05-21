use crate::{
	check::CheckReport,
	codeberg::CopyOutcome,
	config::Config,
	git::{LocalRepo, ensure_codeberg_origin, execute_origin_update, github_https_url},
	github::GithubRepo,
};
use std::{
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet, VecDeque},
	path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationJob {
	Github(GithubRepo),
	Local(LocalPushJob),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPushJob {
	pub key: RepoKey,
	pub path: std::path::PathBuf,
	pub repo_name: String,
	pub codeberg_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigField {
	GithubUsername,
	GithubToken,
	CodebergUsername,
	CodebergToken,
}

impl ConfigField {
	pub fn next(self) -> Self {
		match self {
			ConfigField::GithubUsername => ConfigField::GithubToken,
			ConfigField::GithubToken => ConfigField::CodebergUsername,
			ConfigField::CodebergUsername => ConfigField::CodebergToken,
			ConfigField::CodebergToken => ConfigField::GithubUsername,
		}
	}

	pub fn previous(self) -> Self {
		match self {
			ConfigField::GithubUsername => ConfigField::CodebergToken,
			ConfigField::GithubToken => ConfigField::GithubUsername,
			ConfigField::CodebergUsername => ConfigField::GithubToken,
			ConfigField::CodebergToken => ConfigField::CodebergUsername,
		}
	}

	pub fn label(self) -> &'static str {
		match self {
			ConfigField::GithubUsername => "GitHub user",
			ConfigField::GithubToken => "GitHub token",
			ConfigField::CodebergUsername => "Codeberg user",
			ConfigField::CodebergToken => "Codeberg token",
		}
	}
}

#[derive(Debug, Clone)]
pub struct ConfigForm {
	pub field: ConfigField,
	pub github_username: String,
	pub github_token: String,
	pub codeberg_username: String,
	pub codeberg_token: String,
}

impl ConfigForm {
	pub fn from_config(config: &Config, field: ConfigField) -> Self {
		Self {
			field,
			github_username: config.github_username.clone().unwrap_or_default(),
			github_token: config.github_token.clone().unwrap_or_default(),
			codeberg_username: config.codeberg_username.clone().unwrap_or_default(),
			codeberg_token: config.codeberg_token.clone().unwrap_or_default(),
		}
	}

	pub fn current_value_mut(&mut self) -> &mut String {
		match self.field {
			ConfigField::GithubUsername => &mut self.github_username,
			ConfigField::GithubToken => &mut self.github_token,
			ConfigField::CodebergUsername => &mut self.codeberg_username,
			ConfigField::CodebergToken => &mut self.codeberg_token,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
	LocalFirst,
	GithubFirst,
	CodebergFirst,
	RecentDesc,
	NameAsc,
	NameDesc,
}

impl SortMode {
	pub fn next(self) -> Self {
		match self {
			SortMode::LocalFirst => SortMode::GithubFirst,
			SortMode::GithubFirst => SortMode::CodebergFirst,
			SortMode::CodebergFirst => SortMode::RecentDesc,
			SortMode::RecentDesc => SortMode::NameAsc,
			SortMode::NameAsc => SortMode::NameDesc,
			SortMode::NameDesc => SortMode::LocalFirst,
		}
	}

	pub fn label(self) -> &'static str {
		match self {
			SortMode::LocalFirst => "local first",
			SortMode::GithubFirst => "github first",
			SortMode::CodebergFirst => "codeberg first",
			SortMode::RecentDesc => "recent",
			SortMode::NameAsc => "name asc",
			SortMode::NameDesc => "name desc",
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RepoKey {
	pub owner: String,
	pub name: String,
}

impl RepoKey {
	pub fn from_github(repo: &GithubRepo) -> Self {
		Self {
			owner: repo.owner.clone(),
			name: repo.name.clone(),
		}
	}

	pub fn from_local(repo: &LocalRepo) -> Self {
		if let Some(github) = &repo.github {
			return Self {
				owner: github.owner.clone(),
				name: github.name.clone(),
			};
		}
		if let Some(codeberg) = &repo.codeberg {
			return Self {
				owner: codeberg.owner.clone(),
				name: codeberg.name.clone(),
			};
		}

		Self {
			owner: String::new(),
			name: repo.path.display().to_string(),
		}
	}

	pub fn display_name(&self) -> String {
		if self.owner.is_empty() {
			self.name.clone()
		} else {
			format!("{}/{}", self.owner, self.name)
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RowIdentity {
	key: RepoKey,
	local_path: Option<PathBuf>,
}

impl RowIdentity {
	fn new(key: &RepoKey, local: Option<&LocalRepo>) -> Self {
		Self {
			key: key.clone(),
			local_path: local.map(|repo| repo.path.clone()),
		}
	}

	fn from_row(row: &RepoRow) -> Self {
		Self::new(&row.key, row.local.as_ref())
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyStatus {
	Idle,
	WaitingForMetadata,
	Running,
	Copied,
	AlreadyExists,
	Failed(String),
}

impl CopyStatus {
	pub fn label(&self) -> String {
		match self {
			CopyStatus::Idle => "ready".to_string(),
			CopyStatus::WaitingForMetadata => "waiting for GitHub metadata".to_string(),
			CopyStatus::Running => "copying".to_string(),
			CopyStatus::Copied => "copied".to_string(),
			CopyStatus::AlreadyExists => "on Codeberg".to_string(),
			CopyStatus::Failed(error) => format!("copy failed: {error}"),
		}
	}

	pub fn ready_on_codeberg(&self) -> bool {
		matches!(self, CopyStatus::Copied | CopyStatus::AlreadyExists)
	}

	pub fn can_start(&self) -> bool {
		matches!(self, CopyStatus::Idle | CopyStatus::Failed(_))
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalStatus {
	Idle,
	Pushing,
	Updated,
	WaitingForCodeberg,
	Skipped(String),
	Failed(String),
}

impl LocalStatus {
	pub fn label(&self) -> String {
		match self {
			LocalStatus::Idle => "ready".to_string(),
			LocalStatus::Pushing => "pushing local repo".to_string(),
			LocalStatus::Updated => "origin updated".to_string(),
			LocalStatus::WaitingForCodeberg => "will update after copy".to_string(),
			LocalStatus::Skipped(reason) => format!("skipped: {reason}"),
			LocalStatus::Failed(error) => format!("origin failed: {error}"),
		}
	}
}

#[derive(Debug, Clone)]
pub struct RepoRow {
	pub key: RepoKey,
	pub local: Option<LocalRepo>,
	pub github: Option<GithubRepo>,
	pub selected: bool,
	pub copy_status: CopyStatus,
	pub local_status: LocalStatus,
	pub pending_origin_update: bool,
}

impl RepoRow {
	pub fn is_local(&self) -> bool {
		self.local.is_some()
	}

	pub fn is_on_github(&self) -> bool {
		self.github.is_some()
			|| self
				.local
				.as_ref()
				.and_then(|repo| repo.github.as_ref())
				.is_some()
	}

	pub fn is_on_codeberg(&self) -> bool {
		self.copy_status.ready_on_codeberg()
			|| self
				.local
				.as_ref()
				.and_then(|repo| repo.codeberg.as_ref())
				.is_some()
	}

	pub fn updated_sort_key(&self) -> i64 {
		self.github
			.as_ref()
			.and_then(|repo| parse_github_pushed_at(repo.pushed_at.as_deref()))
			.or_else(|| self.local.as_ref().and_then(|repo| repo.updated_at))
			.unwrap_or(0)
	}

	pub fn updated_label(&self, today_key: i64) -> String {
		compact_updated_label(self.updated_sort_key(), today_key)
	}

	pub fn detail(&self, project_dir: &Path) -> String {
		if let Some(local) = &self.local {
			let relative = local
				.path
				.strip_prefix(project_dir)
				.unwrap_or(&local.path)
				.display()
				.to_string();
			if relative == self.repo_label(project_dir) {
				return String::new();
			}
			return relative;
		}
		self.github
			.as_ref()
			.and_then(|repo| repo.description.clone())
			.unwrap_or_default()
	}

	pub fn repo_label(&self, project_dir: &Path) -> String {
		if !self.key.owner.is_empty() {
			return self.key.display_name();
		}
		if let Some(local) = &self.local {
			return local.name.clone();
		}
		self.key
			.name
			.strip_prefix(&format!("{}/", project_dir.display()))
			.unwrap_or(&self.key.name)
			.to_string()
	}

	pub fn status_label(&self) -> String {
		if self.local.is_some() && self.local_status != LocalStatus::Idle {
			self.local_status.label()
		} else if self.is_local_origin_configured() {
			"already configured".to_string()
		} else if self.has_upstream_remote() {
			"upstream remote".to_string()
		} else if self
			.local
			.as_ref()
			.is_some_and(|repo| repo.github.is_none())
			&& !self.is_on_codeberg()
		{
			"local push ready".to_string()
		} else {
			self.copy_status.label()
		}
	}

	pub fn codeberg_target_name(&self) -> String {
		self.local
			.as_ref()
			.and_then(|repo| repo.codeberg.as_ref())
			.map(|remote| remote.name.clone())
			.or_else(|| self.github.as_ref().map(|repo| repo.name.clone()))
			.or_else(|| {
				self.local
					.as_ref()
					.and_then(|repo| repo.github.as_ref())
					.map(|remote| remote.name.clone())
			})
			.or_else(|| self.local.as_ref().map(|repo| repo.name.clone()))
			.unwrap_or_else(|| self.key.name.clone())
	}

	pub fn has_upstream_remote(&self) -> bool {
		self.local
			.as_ref()
			.is_some_and(|repo| repo.remotes.contains_key("upstream"))
	}

	pub fn is_local_origin_configured(&self) -> bool {
		let Some(local) = &self.local else {
			return false;
		};
		let Some(codeberg) = &local.codeberg else {
			return false;
		};
		if local.remotes.get("origin") != Some(&codeberg.url) {
			return false;
		}
		let Some(github) = &local.github else {
			return true;
		};
		local.remotes.get("origin-gh") == Some(&github.url)
	}
}

#[derive(Debug)]
pub enum AppEvent {
	LocalRepos(Result<Vec<LocalRepo>, String>),
	GithubRepos(Result<Vec<GithubRepo>, String>),
	CodebergRepos(Result<BTreeSet<String>, String>),
	AccessCheck(CheckReport),
	CopyFinished { key: RepoKey, outcome: CopyOutcome },
}

pub struct App {
	pub config: Config,
	pub cursor: usize,
	pub selection_anchor: Option<usize>,
	pub sort_mode: SortMode,
	pub local_loading: bool,
	pub github_loading: bool,
	pub codeberg_loading: bool,
	pub access_check_running: bool,
	pub rows: Vec<RepoRow>,
	pub local_repos: Vec<LocalRepo>,
	pub github_repos: Vec<GithubRepo>,
	pub codeberg_repos: BTreeSet<String>,
	pub messages: VecDeque<String>,
	pub config_form: Option<ConfigForm>,
	pub should_quit: bool,
}

impl App {
	pub fn new(config: Config, messages: Vec<String>) -> Self {
		let mut app = Self {
			config,
			cursor: 0,
			selection_anchor: None,
			sort_mode: SortMode::LocalFirst,
			local_loading: true,
			github_loading: true,
			codeberg_loading: true,
			access_check_running: false,
			rows: Vec::new(),
			local_repos: Vec::new(),
			github_repos: Vec::new(),
			codeberg_repos: BTreeSet::new(),
			messages: VecDeque::new(),
			config_form: None,
			should_quit: false,
		};
		for message in messages {
			app.message(message);
		}
		if app.config_has_missing_required_values() {
			app.open_config_form(ConfigField::GithubUsername);
		}
		app
	}

	pub fn message(&mut self, message: impl Into<String>) {
		self.messages.push_back(message.into());
		while self.messages.len() > 6 {
			self.messages.pop_front();
		}
	}

	pub fn apply_event(&mut self, event: AppEvent) {
		match event {
			AppEvent::LocalRepos(Ok(repos)) => {
				self.local_loading = false;
				self.local_repos = repos;
				self.message(format!("loaded {} local repos", self.local_repos.len()));
				self.rebuild_rows();
			}
			AppEvent::LocalRepos(Err(error)) => {
				self.local_loading = false;
				self.message(format!("local scan failed: {error}"));
			}
			AppEvent::GithubRepos(Ok(repos)) => {
				self.github_loading = false;
				self.github_repos = repos;
				self.message(format!("loaded {} GitHub repos", self.github_repos.len()));
				self.rebuild_rows();
			}
			AppEvent::GithubRepos(Err(error)) => {
				self.github_loading = false;
				self.message(format!("GitHub load failed: {error}"));
				self.rebuild_rows();
			}
			AppEvent::CodebergRepos(Ok(repos)) => {
				self.codeberg_loading = false;
				self.codeberg_repos = repos;
				self.message(format!(
					"loaded {} Codeberg repos",
					self.codeberg_repos.len()
				));
				self.rebuild_rows();
			}
			AppEvent::CodebergRepos(Err(error)) => {
				self.codeberg_loading = false;
				self.message(format!("Codeberg load failed: {error}"));
			}
			AppEvent::AccessCheck(report) => {
				self.access_check_running = false;
				let status = if report.passed() { "passed" } else { "failed" };
				self.message(format!(
					"access check {status}: {} failures",
					report.failed_count()
				));
				for line in report.summary_lines() {
					self.message(line);
				}
			}
			AppEvent::CopyFinished { key, outcome } => self.apply_copy_result(key, outcome),
		}
	}

	pub fn cycle_sort(&mut self) {
		self.sort_mode = self.sort_mode.next();
		self.sort_rows_preserving_cursor();
		self.selection_anchor = None;
		self.message(format!("sort: {}", self.sort_mode.label()));
	}

	pub fn move_cursor(&mut self, delta: isize) {
		if self.rows.is_empty() {
			self.cursor = 0;
			return;
		}
		let current = self.cursor as isize;
		self.cursor =
			(current + delta).clamp(0, self.rows.len().saturating_sub(1) as isize) as usize;
	}

	pub fn toggle_current(&mut self) {
		if let Some(row) = self.rows.get_mut(self.cursor) {
			row.selected = !row.selected;
		}
	}

	pub fn toggle_row(&mut self, index: usize) {
		if index >= self.rows.len() {
			return;
		}
		self.cursor = index;
		self.toggle_current();
	}

	pub fn set_selection_anchor(&mut self) {
		if self.rows.is_empty() {
			self.selection_anchor = None;
			return;
		}
		self.selection_anchor = Some(self.cursor);
		self.message(format!("range anchor set at row {}", self.cursor + 1));
	}

	pub fn toggle_selection_range(&mut self) {
		let Some(anchor) = self.selection_anchor else {
			self.set_selection_anchor();
			return;
		};
		if self.rows.is_empty() {
			self.selection_anchor = None;
			return;
		}

		let start = anchor.min(self.cursor);
		let end = anchor.max(self.cursor);
		let select = self.rows[start..=end].iter().any(|row| !row.selected);
		for row in &mut self.rows[start..=end] {
			row.selected = select;
		}
		self.selection_anchor = None;
		self.message(format!(
			"{} rows {}",
			end - start + 1,
			if select { "selected" } else { "cleared" }
		));
	}

	pub fn toggle_all(&mut self) {
		let select = self.rows.iter().any(|row| !row.selected);
		for row in &mut self.rows {
			row.selected = select;
		}
	}

	pub fn is_processing(&self) -> bool {
		self.local_loading
			|| self.github_loading
			|| self.codeberg_loading
			|| self.access_check_running
			|| self
				.rows
				.iter()
				.any(|row| row.copy_status == CopyStatus::Running)
	}

	pub fn visible_local_count(&self) -> usize {
		self.rows.iter().filter(|row| row.is_local()).count()
	}

	pub fn visible_github_count(&self) -> usize {
		self.rows.iter().filter(|row| row.is_on_github()).count()
	}

	pub fn visible_codeberg_count(&self) -> usize {
		self.rows.iter().filter(|row| row.is_on_codeberg()).count()
	}

	pub fn config_has_missing_required_values(&self) -> bool {
		self.config.github_username.is_none()
			|| self.config.github_token.is_none()
			|| self.config.codeberg_username.is_none()
			|| self.config.codeberg_token.is_none()
	}

	pub fn open_config_form(&mut self, field: ConfigField) {
		self.config_form = Some(ConfigForm::from_config(&self.config, field));
	}

	pub fn close_config_form(&mut self) {
		if self.config_has_missing_required_values() {
			self.message("complete required GitHub and Codeberg fields first");
			return;
		}
		self.config_form = None;
	}

	pub fn input_config_char(&mut self, ch: char) {
		if let Some(form) = &mut self.config_form {
			form.current_value_mut().push(ch);
		}
	}

	pub fn backspace_config_char(&mut self) {
		if let Some(form) = &mut self.config_form {
			form.current_value_mut().pop();
		}
	}

	pub fn cycle_config_field(&mut self, reverse: bool) {
		if let Some(form) = &mut self.config_form {
			form.field = if reverse {
				form.field.previous()
			} else {
				form.field.next()
			};
		}
	}

	pub fn apply_config_form(&mut self) -> bool {
		let Some(form) = self.config_form.clone() else {
			return false;
		};
		self.config.github_username = non_empty(form.github_username);
		self.config.github_token = non_empty(form.github_token);
		self.config.codeberg_username = non_empty(form.codeberg_username);
		self.config.codeberg_token = non_empty(form.codeberg_token);

		if self.config_has_missing_required_values() {
			self.config_form = Some(ConfigForm::from_config(&self.config, form.field));
			self.message("missing required GitHub or Codeberg value");
			return false;
		}

		self.config_form = None;
		self.clear_loaded_state();
		self.message("configuration updated; reload started");
		true
	}

	fn clear_loaded_state(&mut self) {
		self.cursor = 0;
		self.selection_anchor = None;
		self.rows.clear();
		self.local_repos.clear();
		self.github_repos.clear();
		self.codeberg_repos.clear();
	}

	pub fn process_selected(&mut self) -> Vec<MigrationJob> {
		let mut jobs = Vec::new();
		let mut immediate_updates = 0usize;
		let mut deferred_updates = 0usize;
		let mut skipped = 0usize;
		let mut started_github_copies = BTreeSet::<RepoKey>::new();

		for index in 0..self.rows.len() {
			if !self.rows[index].selected {
				continue;
			}

			if self.rows[index].is_on_codeberg() {
				if self.update_origin_for_row(index) {
					immediate_updates += 1;
				} else {
					skipped += 1;
				}
				continue;
			}

			let has_github_local = self.rows[index]
				.local
				.as_ref()
				.and_then(|repo| repo.github.as_ref())
				.is_some();
			if has_github_local {
				self.rows[index].pending_origin_update = true;
				self.rows[index].local_status = LocalStatus::WaitingForCodeberg;
				deferred_updates += 1;
			}

			if !self.rows[index].copy_status.can_start() {
				continue;
			}

			if self.rows[index]
				.local
				.as_ref()
				.is_some_and(|repo| repo.github.is_none())
			{
				let Some(job) = self.local_push_candidate_for_row(index) else {
					skipped += 1;
					continue;
				};
				if let Err(error) = self.config.ready_for_local_push() {
					self.rows[index].copy_status = CopyStatus::Failed(error.to_string());
					skipped += 1;
					continue;
				}
				self.rows[index].copy_status = CopyStatus::Running;
				self.rows[index].local_status = LocalStatus::Pushing;
				self.rows[index].pending_origin_update = false;
				jobs.push(MigrationJob::Local(job));
				continue;
			}

			let Some(repo) = self.copy_candidate_for_row(index) else {
				if !matches!(self.rows[index].copy_status, CopyStatus::Failed(_)) {
					self.rows[index].copy_status =
						CopyStatus::Failed("no GitHub remote".to_string());
				}
				skipped += 1;
				continue;
			};

			if let Err(error) = self.config.ready_for_copy() {
				self.rows[index].copy_status = CopyStatus::Failed(error.to_string());
				skipped += 1;
				continue;
			}

			self.rows[index].copy_status = CopyStatus::Running;
			if started_github_copies.insert(self.rows[index].key.clone()) {
				jobs.push(MigrationJob::Github(repo));
			}
		}

		self.message(format!(
			"selected: {} jobs, {} origin updates, {} deferred, {} skipped",
			jobs.len(),
			immediate_updates,
			deferred_updates,
			skipped
		));
		jobs
	}

	fn rebuild_rows(&mut self) {
		let previous = self
			.rows
			.iter()
			.map(|row| {
				(
					RowIdentity::from_row(row),
					(
						row.selected,
						row.copy_status.clone(),
						row.local_status.clone(),
						row.pending_origin_update,
					),
				)
			})
			.collect::<BTreeMap<_, _>>();
		let github_by_key = self
			.github_repos
			.iter()
			.cloned()
			.map(|repo| (RepoKey::from_github(&repo), repo))
			.collect::<BTreeMap<_, _>>();
		let mut rows = Vec::<RepoRow>::new();
		let mut local_keys = BTreeSet::<RepoKey>::new();

		for local in self.local_repos.iter().cloned() {
			let key = RepoKey::from_local(&local);
			local_keys.insert(key.clone());
			let github = github_by_key.get(&key).cloned();
			rows.push(self.row_for(key, Some(local), github, &previous));
		}

		for github in self.github_repos.iter().cloned() {
			let key = RepoKey::from_github(&github);
			if !local_keys.contains(&key) {
				rows.push(self.row_for(key, None, Some(github), &previous));
			}
		}

		self.rows = rows;
		self.sort_rows();
		self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
		self.selection_anchor = self
			.selection_anchor
			.filter(|anchor| *anchor < self.rows.len());
	}

	fn row_for(
		&self,
		key: RepoKey,
		local: Option<LocalRepo>,
		github: Option<GithubRepo>,
		previous: &BTreeMap<RowIdentity, (bool, CopyStatus, LocalStatus, bool)>,
	) -> RepoRow {
		let codeberg_name = local
			.as_ref()
			.and_then(|repo| repo.codeberg.as_ref())
			.map(|remote| remote.name.clone())
			.or_else(|| github.as_ref().map(|repo| repo.name.clone()))
			.or_else(|| {
				local
					.as_ref()
					.and_then(|repo| repo.github.as_ref())
					.map(|remote| remote.name.clone())
			})
			.or_else(|| local.as_ref().map(|repo| repo.name.clone()))
			.unwrap_or_else(|| key.name.clone());
		let already_exists = local.as_ref().is_some_and(|repo| repo.codeberg.is_some())
			|| self.codeberg_repos.contains(&codeberg_name);
		let identity = RowIdentity::new(&key, local.as_ref());
		let (selected, copy_status, local_status, pending_origin_update) =
			previous.get(&identity).cloned().unwrap_or_else(|| {
				let selected = local.as_ref().is_some_and(|repo| {
					local_repo_has_github_remote_for_owner(
						repo,
						self.config.github_username.as_deref(),
					)
				});
				let copy_status = if already_exists {
					CopyStatus::AlreadyExists
				} else {
					CopyStatus::Idle
				};
				(selected, copy_status, LocalStatus::Idle, false)
			});
		let copy_status = if already_exists && !copy_status.ready_on_codeberg() {
			CopyStatus::AlreadyExists
		} else if copy_status == CopyStatus::WaitingForMetadata && github.is_some() {
			CopyStatus::Idle
		} else {
			copy_status
		};

		RepoRow {
			key,
			local,
			github,
			selected,
			copy_status,
			local_status,
			pending_origin_update,
		}
	}

	fn sort_rows(&mut self) {
		match self.sort_mode {
			SortMode::LocalFirst => self.rows.sort_by_key(|row| {
				(
					!row.is_local(),
					row.key.owner.to_lowercase(),
					row.key.name.to_lowercase(),
				)
			}),
			SortMode::GithubFirst => self.rows.sort_by_key(|row| {
				(
					!row.is_on_github(),
					!row.is_on_codeberg(),
					row.key.owner.to_lowercase(),
					row.key.name.to_lowercase(),
				)
			}),
			SortMode::CodebergFirst => self.rows.sort_by_key(|row| {
				(
					!row.is_on_codeberg(),
					!row.is_on_github(),
					row.key.owner.to_lowercase(),
					row.key.name.to_lowercase(),
				)
			}),
			SortMode::RecentDesc => self.rows.sort_by_key(|row| Reverse(row.updated_sort_key())),
			SortMode::NameAsc => self
				.rows
				.sort_by_key(|row| (row.key.owner.to_lowercase(), row.key.name.to_lowercase())),
			SortMode::NameDesc => self.rows.sort_by_key(|row| {
				Reverse((row.key.owner.to_lowercase(), row.key.name.to_lowercase()))
			}),
		}
	}

	pub fn sort_rows_preserving_cursor(&mut self) {
		let cursor_identity = self.rows.get(self.cursor).map(RowIdentity::from_row);
		self.sort_rows();
		if let Some(identity) = cursor_identity
			&& let Some(index) = self
				.rows
				.iter()
				.position(|row| RowIdentity::from_row(row) == identity)
		{
			self.cursor = index;
			return;
		}
		self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
	}

	fn apply_copy_result(&mut self, key: RepoKey, outcome: CopyOutcome) {
		let status = match outcome {
			CopyOutcome::Copied => CopyStatus::Copied,
			CopyOutcome::AlreadyExists => CopyStatus::AlreadyExists,
			CopyOutcome::Failed(error) => CopyStatus::Failed(error),
		};

		let mut updated = false;
		for index in 0..self.rows.len() {
			if self.rows[index].key != key {
				continue;
			}
			self.rows[index].copy_status = status.clone();
			if status.ready_on_codeberg() {
				self.codeberg_repos
					.insert(self.rows[index].codeberg_target_name());
			}
			if status.ready_on_codeberg() && self.rows[index].pending_origin_update {
				updated = self.update_origin_for_row(index);
			} else if status.ready_on_codeberg()
				&& self.rows[index]
					.local
					.as_ref()
					.is_some_and(|repo| repo.github.is_none())
			{
				self.rows[index].local_status = LocalStatus::Updated;
			}
		}

		let suffix = if updated { "; origin updated" } else { "" };
		self.message(format!(
			"{}: {}{}",
			key.display_name(),
			status.label(),
			suffix
		));
		self.sort_rows_preserving_cursor();
	}

	fn update_origin_for_row(&mut self, index: usize) -> bool {
		let Some(local) = self.rows[index].local.clone() else {
			self.rows[index].local_status = LocalStatus::Skipped("not local".to_string());
			return false;
		};
		let Some(codeberg_url) = local.codeberg_url.clone() else {
			self.rows[index].local_status =
				LocalStatus::Skipped("missing Codeberg username".to_string());
			return false;
		};
		if !self.rows[index].is_on_codeberg() {
			self.rows[index].local_status = LocalStatus::WaitingForCodeberg;
			self.rows[index].pending_origin_update = true;
			return false;
		}

		let result = if let Some(github) = local.github.clone() {
			execute_origin_update(&local.path, &github.url, &codeberg_url)
		} else {
			ensure_codeberg_origin(&local.path, &codeberg_url)
		};

		match result {
			Ok(commands) => {
				self.rows[index].pending_origin_update = false;
				self.rows[index].local_status = if commands.is_empty() {
					LocalStatus::Skipped("already configured".to_string())
				} else {
					LocalStatus::Updated
				};
				true
			}
			Err(error) => {
				self.rows[index].local_status = LocalStatus::Failed(error.to_string());
				false
			}
		}
	}

	fn copy_candidate_for_row(&mut self, index: usize) -> Option<GithubRepo> {
		if self.rows[index].github.is_none()
			&& let Some(local) = &self.rows[index].local
			&& let Some(remote) = &local.github
			&& self.config.github_username.as_deref() != Some(remote.owner.as_str())
		{
			self.rows[index].copy_status =
				CopyStatus::Failed("review external upstream before copying".to_string());
			return None;
		}

		self.rows[index].copy_candidate()
	}

	fn local_push_candidate_for_row(&mut self, index: usize) -> Option<LocalPushJob> {
		let Some(local) = self.rows[index].local.as_ref() else {
			self.rows[index].copy_status = CopyStatus::Failed("not local".to_string());
			return None;
		};
		let Some(codeberg_url) = local.codeberg_url.clone() else {
			self.rows[index].copy_status =
				CopyStatus::Failed("missing Codeberg username".to_string());
			return None;
		};

		Some(LocalPushJob {
			key: self.rows[index].key.clone(),
			path: local.path.clone(),
			repo_name: local.name.clone(),
			codeberg_url,
		})
	}
}

impl RepoRow {
	pub fn copy_candidate(&self) -> Option<GithubRepo> {
		self.github.clone().or_else(|| {
			let remote = self.local.as_ref()?.github.as_ref()?;
			Some(GithubRepo {
				owner: remote.owner.clone(),
				name: remote.name.clone(),
				clone_url: github_https_url(remote),
				description: None,
				private: false,
				pushed_at: None,
			})
		})
	}
}

fn parse_github_pushed_at(value: Option<&str>) -> Option<i64> {
	let value = value?;
	let mut digits = String::with_capacity(14);
	for byte in value.bytes() {
		if byte.is_ascii_digit() {
			digits.push(byte as char);
		}
		if digits.len() == 14 {
			break;
		}
	}
	digits.parse::<i64>().ok()
}

fn non_empty(value: String) -> Option<String> {
	let value = value.trim().to_string();
	if value.is_empty() { None } else { Some(value) }
}

fn local_repo_has_github_remote_for_owner(repo: &LocalRepo, owner: Option<&str>) -> bool {
	let Some(owner) = owner else {
		return false;
	};

	repo.remotes.values().any(|url| {
		crate::git::parse_github_remote(url).is_some_and(|remote| remote.owner.as_str() == owner)
	})
}

pub fn compact_updated_label(sort_key: i64, today_key: i64) -> String {
	if sort_key <= 0 {
		return String::new();
	}
	let date = sort_key / 1_000_000;
	let year = date / 10_000;
	let month = (date / 100) % 100;
	let day = date % 100;
	let hour = (sort_key / 10_000) % 100;
	let minute = (sort_key / 100) % 100;

	if date == today_key {
		format!("today @ {hour:02}:{minute:02}")
	} else {
		format!("{year:04}-{month:02}-{day:02}")
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::git::{GithubRemote, RemoteMap, forge_https_url};
	use std::path::PathBuf;

	#[test]
	fn unified_rows_merge_local_and_github_identity() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo(
			"mrgnw",
			"sveltauri",
		)])));
		app.apply_event(AppEvent::GithubRepos(Ok(vec![github_repo(
			"mrgnw",
			"sveltauri",
		)])));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::from([
			"sveltauri".to_string()
		]))));

		assert_eq!(app.rows.len(), 1);
		let row = &app.rows[0];
		assert!(row.is_local());
		assert!(row.is_on_github());
		assert!(row.is_on_codeberg());
		assert_eq!(row.key.display_name(), "mrgnw/sveltauri");
	}

	#[test]
	fn duplicate_local_clones_are_kept_as_separate_rows() {
		let mut clone_a = local_repo("mrgnw", "sveltauri");
		clone_a.path = PathBuf::from("/tmp/dev/_base/sveltauri");
		let mut clone_b = local_repo("mrgnw", "sveltauri");
		clone_b.path = PathBuf::from("/tmp/dev/sveltauri");
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![clone_a, clone_b])));
		app.apply_event(AppEvent::GithubRepos(Ok(vec![github_repo(
			"mrgnw",
			"sveltauri",
		)])));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::from([
			"sveltauri".to_string()
		]))));

		let rows = app
			.rows
			.iter()
			.filter(|row| row.key.display_name() == "mrgnw/sveltauri")
			.collect::<Vec<_>>();
		assert_eq!(rows.len(), 2);
		assert!(
			rows.iter()
				.any(|row| row.detail(&app.config.project_dir) == "_base/sveltauri")
		);
		assert!(
			rows.iter()
				.any(|row| row.detail(&app.config.project_dir) == "sveltauri")
		);
	}

	#[test]
	fn duplicate_local_clones_share_one_copy_job_but_each_waits_for_origin_update() {
		let mut clone_a = local_repo("mrgnw", "sveltauri");
		clone_a.path = PathBuf::from("/tmp/dev/_base/sveltauri");
		let mut clone_b = local_repo("mrgnw", "sveltauri");
		clone_b.path = PathBuf::from("/tmp/dev/sveltauri");
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![clone_a, clone_b])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		let jobs = app.process_selected();

		assert_eq!(jobs.len(), 1);
		assert!(matches!(
			&jobs[0],
			MigrationJob::Github(repo) if repo.name == "sveltauri"
		));
		assert_eq!(app.rows.len(), 2);
		assert!(app.rows.iter().all(|row| row.pending_origin_update));
		assert!(
			app.rows
				.iter()
				.all(|row| row.copy_status == CopyStatus::Running)
		);
	}

	#[test]
	fn configured_github_repo_status_is_already_configured() {
		let mut repo = local_repo("mrgnw", "sveltauri");
		let github_url = repo.github.as_ref().unwrap().url.clone();
		let codeberg_url = forge_https_url("https://codeberg.org", "mrgnw", "sveltauri");
		repo.remotes = RemoteMap::from([
			("origin".to_string(), codeberg_url.clone()),
			("origin-gh".to_string(), github_url),
		]);
		repo.codeberg = Some(crate::git::ForgeRemote {
			owner: "mrgnw".to_string(),
			name: "sveltauri".to_string(),
			url: codeberg_url,
		});
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![repo])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		assert_eq!(app.rows[0].status_label(), "already configured");
	}

	#[test]
	fn processing_local_repo_without_codeberg_starts_copy_and_defers_origin_update() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo(
			"mrgnw",
			"sveltauri",
		)])));
		app.apply_event(AppEvent::GithubRepos(Ok(vec![github_repo(
			"mrgnw",
			"sveltauri",
		)])));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		let jobs = app.process_selected();

		assert_eq!(jobs.len(), 1);
		assert!(matches!(
			&jobs[0],
			MigrationJob::Github(repo) if repo.name == "sveltauri"
		));
		assert_eq!(app.rows[0].copy_status, CopyStatus::Running);
		assert_eq!(app.rows[0].local_status, LocalStatus::WaitingForCodeberg);
		assert!(app.rows[0].pending_origin_update);
	}

	#[test]
	fn local_first_sort_puts_local_rows_before_github_only_rows() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::GithubRepos(Ok(vec![
			github_repo("mrgnw", "remote-only"),
			github_repo("mrgnw", "local"),
		])));
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo("mrgnw", "local")])));

		assert_eq!(app.rows[0].key.name, "local");
		assert!(app.rows[0].is_local());
	}

	#[test]
	fn parse_github_pushed_at_creates_sortable_key() {
		assert_eq!(
			parse_github_pushed_at(Some("2026-05-20T11:22:33Z")),
			Some(20260520112233)
		);
	}

	#[test]
	fn local_detail_is_relative_to_project_directory() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo(
			"mrgnw",
			"sveltauri",
		)])));

		assert_eq!(app.rows[0].detail(&app.config.project_dir), "sveltauri");
	}

	#[test]
	fn top_level_local_only_repo_never_displays_base_directory() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_only_repo("g2")])));

		assert_eq!(app.rows[0].repo_label(&app.config.project_dir), "g2");
		assert_eq!(app.rows[0].detail(&app.config.project_dir), "");
		assert!(
			!app.rows[0]
				.repo_label(&app.config.project_dir)
				.contains("/tmp/dev")
		);
	}

	#[test]
	fn nested_local_only_repo_keeps_relative_location_without_base_directory() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_only_nested_repo(
			"tools", "g2",
		)])));

		assert_eq!(app.rows[0].repo_label(&app.config.project_dir), "g2");
		assert_eq!(app.rows[0].detail(&app.config.project_dir), "tools/g2");
		assert!(
			!app.rows[0]
				.detail(&app.config.project_dir)
				.contains("/tmp/dev")
		);
	}

	#[test]
	fn app_reports_processing_only_while_work_is_active() {
		let mut app = App::new(test_config(), Vec::new());
		assert!(app.is_processing());

		app.local_loading = false;
		app.github_loading = false;
		app.codeberg_loading = false;
		assert!(!app.is_processing());

		app.rows.push(RepoRow {
			key: RepoKey {
				owner: "mrgnw".to_string(),
				name: "g2".to_string(),
			},
			local: None,
			github: Some(github_repo("mrgnw", "g2")),
			selected: false,
			copy_status: CopyStatus::Running,
			local_status: LocalStatus::Idle,
			pending_origin_update: false,
		});
		assert!(app.is_processing());
	}

	#[test]
	fn local_github_remote_without_api_metadata_for_other_owner_is_skipped() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo(
			"other",
			"public-repo",
		)])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		let jobs = app.process_selected();

		assert_eq!(jobs.len(), 0);
		assert!(!app.rows[0].selected);
		app.rows[0].selected = true;
		let jobs = app.process_selected();
		assert_eq!(jobs.len(), 0);
		assert_eq!(
			app.rows[0].copy_status,
			CopyStatus::Failed("review external upstream before copying".to_string())
		);
	}

	#[test]
	fn other_owner_github_remotes_are_not_selected_by_default() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![
			local_repo("mrgnw", "mine"),
			local_repo("go-vikunja", "vikunja"),
		])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		let mine = app.rows.iter().find(|row| row.key.name == "mine").unwrap();
		let external = app
			.rows
			.iter()
			.find(|row| row.key.name == "vikunja")
			.unwrap();

		assert!(mine.selected);
		assert!(!external.selected);
	}

	#[test]
	fn any_github_remote_for_current_user_is_selected_by_default() {
		let mut github_elsewhere = local_repo("mrgnw", "origin-gh-only");
		github_elsewhere.remotes = RemoteMap::from([
			(
				"origin".to_string(),
				"https://codeberg.org/mrgnw/origin-gh-only.git".to_string(),
			),
			(
				"origin-gh".to_string(),
				"https://github.com/mrgnw/origin-gh-only.git".to_string(),
			),
		]);

		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![
			local_repo("mrgnw", "origin-github"),
			github_elsewhere,
		])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		let origin_github = app
			.rows
			.iter()
			.find(|row| row.key.name == "origin-github")
			.unwrap();
		let origin_gh_only = app
			.rows
			.iter()
			.find(|row| row.key.name == "origin-gh-only")
			.unwrap();

		assert!(origin_github.selected);
		assert!(origin_gh_only.selected);
	}

	#[test]
	fn local_github_remote_without_api_metadata_for_current_user_is_copyable() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo(
			"mrgnw",
			"public-repo",
		)])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		let jobs = app.process_selected();

		assert_eq!(jobs.len(), 1);
		assert!(matches!(
			&jobs[0],
			MigrationJob::Github(repo)
				if repo.owner == "mrgnw"
					&& repo.name == "public-repo"
					&& repo.clone_url == "https://github.com/mrgnw/public-repo.git"
					&& !repo.private
		));
	}

	#[test]
	fn local_github_ssh_fallback_copy_uses_https_clone_url() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo_with_github_url(
			"mrgnw",
			"scripts",
			"git@github.com:mrgnw/scripts.git",
		)])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		let jobs = app.process_selected();

		assert!(matches!(
			&jobs[0],
			MigrationJob::Github(repo)
				if repo.clone_url == "https://github.com/mrgnw/scripts.git"
		));
	}

	#[test]
	fn local_codeberg_remote_marks_row_as_on_codeberg() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_codeberg_repo(
			"forgejo-mcp",
		)])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		assert!(app.rows[0].is_on_codeberg());
		assert_eq!(app.rows[0].status_label(), "already configured");
	}

	#[test]
	fn visible_counts_match_row_indicators_without_api_metadata() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![
			local_repo("mrgnw", "scripts"),
			local_codeberg_repo("forgejo-mcp"),
		])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		assert_eq!(app.visible_local_count(), 2);
		assert_eq!(app.visible_github_count(), 1);
		assert_eq!(app.visible_codeberg_count(), 1);
	}

	#[test]
	fn local_repo_without_github_remote_starts_private_codeberg_push() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_only_repo("g2")])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));
		app.rows[0].selected = true;

		let jobs = app.process_selected();

		assert_eq!(jobs.len(), 1);
		assert!(matches!(
			&jobs[0],
			MigrationJob::Local(job)
				if job.repo_name == "g2"
					&& job.codeberg_url == "https://codeberg.org/mrgnw/g2.git"
		));
		assert_eq!(app.rows[0].copy_status, CopyStatus::Running);
		assert_eq!(app.rows[0].local_status, LocalStatus::Pushing);
	}

	#[test]
	fn compact_updated_label_uses_date_or_today_time() {
		assert_eq!(
			compact_updated_label(20260519010203, 20260520),
			"2026-05-19"
		);
		assert_eq!(
			compact_updated_label(20260520112233, 20260520),
			"today @ 11:22"
		);
		assert_eq!(compact_updated_label(0, 20260520), "");
	}

	#[test]
	fn range_toggle_uses_anchor_to_cursor() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::GithubRepos(Ok(vec![
			github_repo("mrgnw", "a"),
			github_repo("mrgnw", "b"),
			github_repo("mrgnw", "c"),
		])));
		for row in &mut app.rows {
			row.selected = false;
		}

		app.set_selection_anchor();
		app.move_cursor(2);
		app.toggle_selection_range();

		assert!(app.rows.iter().all(|row| row.selected));
		assert_eq!(app.selection_anchor, None);
	}

	#[test]
	fn toggle_row_selects_clicked_index() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![
			local_only_repo("one"),
			local_only_repo("two"),
		])));

		app.toggle_row(1);

		assert_eq!(app.cursor, 1);
		assert!(app.rows[1].selected);
		assert!(!app.rows[0].selected);
	}

	#[test]
	fn github_first_sort_prioritizes_github_presence_then_codeberg() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![
			local_only_repo("local"),
			local_repo("mrgnw", "github-only"),
			local_codeberg_repo("codeberg-only"),
		])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		app.sort_mode = SortMode::GithubFirst;
		app.sort_rows_preserving_cursor();

		assert_eq!(app.rows[0].key.name, "github-only");
		assert_eq!(app.rows[1].key.name, "codeberg-only");
		assert_eq!(app.rows[2].key.name, "/tmp/dev/local");
	}

	#[test]
	fn codeberg_first_sort_prioritizes_codeberg_presence_then_github() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![
			local_only_repo("local"),
			local_repo("mrgnw", "github-only"),
			local_codeberg_repo("codeberg-only"),
		])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		app.sort_mode = SortMode::CodebergFirst;
		app.sort_rows_preserving_cursor();

		assert_eq!(app.rows[0].key.name, "codeberg-only");
		assert_eq!(app.rows[1].key.name, "github-only");
		assert_eq!(app.rows[2].key.name, "/tmp/dev/local");
	}

	#[test]
	fn sorting_after_copy_result_preserves_cursor_repo() {
		let mut app = App::new(test_config(), Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![
			local_repo("mrgnw", "a"),
			local_repo("mrgnw", "b"),
		])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));
		app.sort_mode = SortMode::CodebergFirst;
		app.cursor = app.rows.iter().position(|row| row.key.name == "b").unwrap();
		let key = app.rows[app.cursor].key.clone();

		app.apply_event(AppEvent::CopyFinished {
			key: RepoKey {
				owner: "mrgnw".to_string(),
				name: "a".to_string(),
			},
			outcome: CopyOutcome::Copied,
		});

		assert_eq!(app.rows[app.cursor].key, key);
	}

	#[test]
	fn config_form_applies_required_values() {
		let mut config = test_config();
		config.github_username = None;
		config.github_token = None;
		let mut app = App::new(config, Vec::new());

		assert!(app.config_form.is_some());
		let form = app.config_form.as_mut().unwrap();
		form.github_username = "mrgnw".to_string();
		form.github_token = "gh-token".to_string();
		assert!(app.apply_config_form());

		assert_eq!(app.config.github_username.as_deref(), Some("mrgnw"));
		assert_eq!(app.config.github_token.as_deref(), Some("gh-token"));
		assert!(app.config_form.is_none());
	}

	#[test]
	fn config_form_reload_recomputes_default_selection() {
		let mut config = test_config();
		config.github_username = None;
		let mut app = App::new(config, Vec::new());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo(
			"mrgnw", "scripts",
		)])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		assert!(!app.rows[0].selected);
		let form = app.config_form.as_mut().unwrap();
		form.github_username = "mrgnw".to_string();
		assert!(app.apply_config_form());
		app.apply_event(AppEvent::LocalRepos(Ok(vec![local_repo(
			"mrgnw", "scripts",
		)])));
		app.apply_event(AppEvent::GithubRepos(Ok(Vec::new())));
		app.apply_event(AppEvent::CodebergRepos(Ok(BTreeSet::new())));

		assert!(app.rows[0].selected);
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
		local_repo_with_github_url(owner, name, &github_url)
	}

	fn local_repo_with_github_url(owner: &str, name: &str, github_url: &str) -> LocalRepo {
		LocalRepo {
			path: PathBuf::from(format!("/tmp/dev/{name}")),
			name: name.to_string(),
			remotes: RemoteMap::from([("origin".to_string(), github_url.to_string())]),
			github: Some(GithubRemote {
				owner: owner.to_string(),
				name: name.to_string(),
				url: github_url.to_string(),
			}),
			codeberg_url: Some(forge_https_url("https://codeberg.org", owner, name)),
			codeberg: None,
			updated_at: Some(20260519000000),
		}
	}

	fn local_only_repo(name: &str) -> LocalRepo {
		LocalRepo {
			path: PathBuf::from(format!("/tmp/dev/{name}")),
			name: name.to_string(),
			remotes: RemoteMap::new(),
			github: None,
			codeberg_url: Some(forge_https_url("https://codeberg.org", "mrgnw", name)),
			codeberg: None,
			updated_at: Some(20260519000000),
		}
	}

	fn local_only_nested_repo(parent: &str, name: &str) -> LocalRepo {
		LocalRepo {
			path: PathBuf::from(format!("/tmp/dev/{parent}/{name}")),
			name: name.to_string(),
			remotes: RemoteMap::new(),
			github: None,
			codeberg_url: Some(forge_https_url("https://codeberg.org", "mrgnw", name)),
			codeberg: None,
			updated_at: Some(20260519000000),
		}
	}

	fn local_codeberg_repo(name: &str) -> LocalRepo {
		let codeberg_url = forge_https_url("https://codeberg.org", "mrgnw", name);
		LocalRepo {
			path: PathBuf::from(format!("/tmp/dev/{name}")),
			name: name.to_string(),
			remotes: RemoteMap::from([("origin".to_string(), codeberg_url.clone())]),
			github: None,
			codeberg: Some(crate::git::ForgeRemote {
				owner: "mrgnw".to_string(),
				name: name.to_string(),
				url: codeberg_url.clone(),
			}),
			codeberg_url: Some(codeberg_url),
			updated_at: Some(20260519000000),
		}
	}

	fn github_repo(owner: &str, name: &str) -> GithubRepo {
		GithubRepo {
			owner: owner.to_string(),
			name: name.to_string(),
			clone_url: format!("https://github.com/{owner}/{name}.git"),
			description: None,
			private: false,
			pushed_at: Some("2026-05-20T11:22:33Z".to_string()),
		}
	}
}

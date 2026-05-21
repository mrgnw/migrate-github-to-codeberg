use anyhow::Result;
use crossterm::{
	event::{
		self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
		MouseButton, MouseEvent, MouseEventKind,
	},
	execute,
	terminal::{
		EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
		size as terminal_size,
	},
};
use migrate_github_to_codeberg::{
	app::{App, AppEvent, ConfigField, ConfigForm, CopyStatus, LocalStatus, MigrationJob, RepoKey},
	check, codeberg,
	config::Config,
	export, git, github,
};
use ratatui::{
	Frame, Terminal,
	backend::CrosstermBackend,
	layout::{Constraint, Layout},
	style::{Color, Modifier, Style},
	text::{Line, Span},
	widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap},
};
use std::{
	io::{self, Stdout},
	sync::Arc,
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
	sync::{Semaphore, mpsc},
	task,
};

type Term = Terminal<CrosstermBackend<Stdout>>;
const SPINNER_FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
const HEADER_HEIGHT: u16 = 2;
const CONFIG_FORM_HEIGHT: u16 = 8;

#[tokio::main]
async fn main() -> Result<()> {
	let mut config = Config::from_env_args()?;
	let client = reqwest::Client::builder()
		.user_agent("migrate-github-to-codeberg-tui/0.1")
		.build()?;
	let startup_messages = resolve_usernames(&client, &mut config).await;
	if config.check_only {
		return run_check_only(&client, &config, startup_messages).await;
	}
	if config.export_path.is_some() {
		return run_export_only(&client, config, startup_messages).await;
	}
	let mut terminal = setup_terminal()?;

	let result = run(&mut terminal, config, client, startup_messages).await;
	restore_terminal(&mut terminal)?;
	result
}

async fn run_check_only(
	client: &reqwest::Client,
	config: &Config,
	startup_messages: Vec<String>,
) -> Result<()> {
	for message in startup_messages {
		println!("info {message}");
	}

	let report = check::run_access_check(client, config).await;
	for line in report.summary_lines() {
		println!("{line}");
	}

	if report.passed() {
		println!("ok access check passed");
		Ok(())
	} else {
		anyhow::bail!(
			"access check failed with {} failures",
			report.failed_count()
		)
	}
}

async fn run_export_only(
	client: &reqwest::Client,
	config: Config,
	startup_messages: Vec<String>,
) -> Result<()> {
	let export_path = config
		.export_path
		.clone()
		.expect("export path checked by caller");
	let mut app = App::new(config.clone(), startup_messages);

	let local_result = git::discover_local_repos(
		&config.project_dir,
		&config.codeberg_base_url,
		config.codeberg_username.as_deref(),
		&config.exclude_patterns,
	)
	.map_err(|error| error.to_string());
	app.apply_event(AppEvent::LocalRepos(local_result));

	let github_result = match config.github_token.as_deref() {
		Some(token) => github::fetch_repos(client, token)
			.await
			.map_err(|error| error.to_string()),
		None => Err("GITHUB_TOKEN or GH_TOKEN is required to load GitHub repos".to_string()),
	};
	app.apply_event(AppEvent::GithubRepos(github_result));

	let codeberg_result = if config.codeberg_token.is_some() {
		codeberg::fetch_repo_names(client, &config)
			.await
			.map_err(|error| error.to_string())
	} else {
		Err("CODEBERG_TOKEN is required to load Codeberg repos".to_string())
	};
	app.apply_event(AppEvent::CodebergRepos(codeberg_result));

	export::write_inventory(&config, &app, &export_path)?;
	println!(
		"exported {} rows to {}",
		app.rows.len(),
		export_path.display()
	);
	Ok(())
}

async fn resolve_usernames(client: &reqwest::Client, config: &mut Config) -> Vec<String> {
	let mut messages = Vec::new();

	if config.github_username.is_none()
		&& let Some(token) = config.github_token.as_deref()
	{
		match github::fetch_login(client, token).await {
			Ok(login) => {
				config.github_username = Some(login.clone());
				messages.push(format!("GitHub user: {login}"));
			}
			Err(error) => messages.push(format!("could not detect GitHub user: {error}")),
		}
	}

	if config.codeberg_username.is_none() && config.codeberg_token.is_some() {
		match codeberg::fetch_login(client, config).await {
			Ok(login) => {
				config.codeberg_username = Some(login.clone());
				messages.push(format!("Codeberg user: {login}"));
			}
			Err(error) => messages.push(format!("could not detect Codeberg user: {error}")),
		}
	}

	messages
}

async fn run(
	terminal: &mut Term,
	config: Config,
	client: reqwest::Client,
	startup_messages: Vec<String>,
) -> Result<()> {
	let (tx, mut rx) = mpsc::unbounded_channel();
	let mut app = App::new(config, startup_messages);
	let semaphore = Arc::new(Semaphore::new(app.config.concurrency));
	spawn_loads(&app.config, &client, tx.clone());

	loop {
		while let Ok(event) = rx.try_recv() {
			app.apply_event(event);
		}

		terminal.draw(|frame| draw(frame, &app))?;

		if event::poll(Duration::from_millis(100))? {
			match event::read()? {
				Event::Key(key) if app.config_form.is_some() => {
					if handle_config_key(&mut app, key) {
						reload(&mut app, &client, tx.clone());
					}
				}
				Event::Key(key) => {
					handle_main_key(&mut app, key, &client, tx.clone(), semaphore.clone())
				}
				Event::Mouse(mouse) => handle_mouse(&mut app, mouse),
				_ => {}
			}
		}

		if app.should_quit {
			break;
		}
	}

	Ok(())
}

fn handle_main_key(
	app: &mut App,
	key: KeyEvent,
	client: &reqwest::Client,
	tx: mpsc::UnboundedSender<AppEvent>,
	semaphore: Arc<Semaphore>,
) {
	match key.code {
		KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
		KeyCode::Up => app.move_cursor(-1),
		KeyCode::Down => app.move_cursor(1),
		KeyCode::Char(' ') => app.toggle_current(),
		KeyCode::Char('a') => app.toggle_all(),
		KeyCode::Char('s') => app.cycle_sort(),
		KeyCode::Char('v') => app.set_selection_anchor(),
		KeyCode::Char('V') => app.toggle_selection_range(),
		KeyCode::Char('e') => app.open_config_form(ConfigField::GithubUsername),
		KeyCode::Enter | KeyCode::Char('m') | KeyCode::Char('c') | KeyCode::Char('u') => {
			let jobs = app.process_selected();
			spawn_migration_jobs(jobs, app.config.clone(), client.clone(), tx, semaphore);
		}
		KeyCode::Char('k') => {
			if app.access_check_running {
				app.message("access check is already running");
			} else {
				app.access_check_running = true;
				spawn_access_check(&app.config, client, tx);
				app.message("access check started");
			}
		}
		KeyCode::Char('r') => {
			reload(app, client, tx);
			app.message("reload started");
		}
		_ => {}
	}
}

fn handle_config_key(app: &mut App, key: KeyEvent) -> bool {
	match key.code {
		KeyCode::Esc => app.close_config_form(),
		KeyCode::Enter => return app.apply_config_form(),
		KeyCode::Tab => app.cycle_config_field(false),
		KeyCode::BackTab => app.cycle_config_field(true),
		KeyCode::Backspace => app.backspace_config_char(),
		KeyCode::Char(ch) if key.modifiers.contains(KeyModifiers::CONTROL) => {
			if ch == 'c' {
				app.close_config_form();
			}
		}
		KeyCode::Char(ch) => app.input_config_char(ch),
		_ => {}
	}
	false
}

fn handle_mouse(app: &mut App, mouse: MouseEvent) {
	match mouse.kind {
		MouseEventKind::ScrollDown => {
			app.move_cursor(5);
			return;
		}
		MouseEventKind::ScrollUp => {
			app.move_cursor(-5);
			return;
		}
		_ => {}
	}

	if !matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
		return;
	}

	if mouse.row >= table_start_row(app) {
		let row_index = app.cursor.saturating_sub(visible_row_offset(app));
		let index = row_index + (mouse.row - table_start_row(app)) as usize;
		app.toggle_row(index);
		return;
	}

	if mouse.row != 0 {
		return;
	}

	let github_label = format!(
		"GitHub [{}]",
		app.config.github_username.as_deref().unwrap_or("?")
	);
	let codeberg_label = format!(
		"Codeberg [{}]",
		app.config.codeberg_username.as_deref().unwrap_or("?")
	);
	let github_end = github_label.chars().count() as u16 + 1;
	let codeberg_start = github_end + 3;
	let codeberg_end = codeberg_start + codeberg_label.chars().count() as u16 + 1;

	if mouse.column <= github_end {
		app.open_config_form(ConfigField::GithubUsername);
	} else if mouse.column >= codeberg_start && mouse.column <= codeberg_end {
		app.open_config_form(ConfigField::CodebergUsername);
	}
}

fn table_start_row(app: &App) -> u16 {
	HEADER_HEIGHT
		+ if app.config_form.is_some() {
			CONFIG_FORM_HEIGHT
		} else {
			0
		} + 1
}

fn visible_row_offset(app: &App) -> usize {
	let table_height = terminal_size()
		.map(|(_, height)| height.saturating_sub(table_start_row(app)))
		.unwrap_or(1);
	let visible_rows = table_height.saturating_sub(1).max(1) as usize;
	if app.cursor >= visible_rows {
		app.cursor + 1 - visible_rows
	} else {
		0
	}
}

fn reload(app: &mut App, client: &reqwest::Client, tx: mpsc::UnboundedSender<AppEvent>) {
	app.local_loading = true;
	app.github_loading = true;
	app.codeberg_loading = true;
	spawn_loads(&app.config, client, tx);
}

fn spawn_access_check(
	config: &Config,
	client: &reqwest::Client,
	tx: mpsc::UnboundedSender<AppEvent>,
) {
	let config = config.clone();
	let client = client.clone();
	tokio::spawn(async move {
		let report = check::run_access_check(&client, &config).await;
		let _ = tx.send(AppEvent::AccessCheck(report));
	});
}

fn spawn_loads(config: &Config, client: &reqwest::Client, tx: mpsc::UnboundedSender<AppEvent>) {
	let local_tx = tx.clone();
	let root = config.project_dir.clone();
	let codeberg_base_url = config.codeberg_base_url.clone();
	let codeberg_owner = config.codeberg_username.clone();
	let exclude_patterns = config.exclude_patterns.clone();
	task::spawn_blocking(move || {
		let result = git::discover_local_repos(
			&root,
			&codeberg_base_url,
			codeberg_owner.as_deref(),
			&exclude_patterns,
		)
		.map_err(|error| error.to_string());
		let _ = local_tx.send(AppEvent::LocalRepos(result));
	});

	let github_tx = tx.clone();
	let github_client = client.clone();
	let github_token = config.github_token.clone();
	tokio::spawn(async move {
		let result = match github_token {
			Some(token) => github::fetch_repos(&github_client, &token)
				.await
				.map_err(|error| error.to_string()),
			None => Err("GITHUB_TOKEN or GH_TOKEN is required to load GitHub repos".to_string()),
		};
		let _ = github_tx.send(AppEvent::GithubRepos(result));
	});

	let codeberg_tx = tx;
	let codeberg_client = client.clone();
	let codeberg_config = config.clone();
	tokio::spawn(async move {
		let result = if codeberg_config.codeberg_token.is_some() {
			codeberg::fetch_repo_names(&codeberg_client, &codeberg_config)
				.await
				.map_err(|error| error.to_string())
		} else {
			Err("CODEBERG_TOKEN is required to load Codeberg repos".to_string())
		};
		let _ = codeberg_tx.send(AppEvent::CodebergRepos(result));
	});
}

fn spawn_migration_jobs(
	jobs: Vec<MigrationJob>,
	config: Config,
	client: reqwest::Client,
	tx: mpsc::UnboundedSender<AppEvent>,
	semaphore: Arc<Semaphore>,
) {
	for job in jobs {
		let tx = tx.clone();
		let client = client.clone();
		let config = config.clone();
		let semaphore = semaphore.clone();
		tokio::spawn(async move {
			let permit = semaphore.acquire_owned().await;
			let outcome = match permit {
				Ok(_permit) => run_migration_job(&client, &config, &job).await,
				Err(error) => codeberg::CopyOutcome::Failed(error.to_string()),
			};
			let key = match job {
				MigrationJob::Github(repo) => RepoKey::from_github(&repo),
				MigrationJob::Local(local) => local.key,
			};
			let _ = tx.send(AppEvent::CopyFinished { key, outcome });
		});
	}
}

async fn run_migration_job(
	client: &reqwest::Client,
	config: &Config,
	job: &MigrationJob,
) -> codeberg::CopyOutcome {
	match job {
		MigrationJob::Github(repo) => codeberg::migrate_repo(client, config, repo).await,
		MigrationJob::Local(local) => {
			let created = codeberg::create_private_repo(client, config, &local.repo_name).await;
			if created == codeberg::CopyOutcome::AlreadyExists {
				return codeberg::CopyOutcome::Failed(
					"Codeberg repo already exists; review before pushing local-only repo"
						.to_string(),
				);
			}
			if let codeberg::CopyOutcome::Failed(_) = created {
				return created;
			}
			let path = local.path.clone();
			let codeberg_url = local.codeberg_url.clone();
			let username = config.codeberg_username.clone().unwrap_or_default();
			let token = config.codeberg_token.clone().unwrap_or_default();
			match task::spawn_blocking(move || {
				git::execute_local_codeberg_push(&path, &codeberg_url, &username, &token)
			})
			.await
			{
				Ok(Ok(_labels)) => codeberg::CopyOutcome::Copied,
				Ok(Err(error)) => codeberg::CopyOutcome::Failed(error.to_string()),
				Err(error) => codeberg::CopyOutcome::Failed(error.to_string()),
			}
		}
	}
}

fn setup_terminal() -> Result<Term> {
	enable_raw_mode()?;
	let mut stdout = io::stdout();
	execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
	let backend = CrosstermBackend::new(stdout);
	let mut terminal = Terminal::new(backend)?;
	terminal.clear()?;
	Ok(terminal)
}

fn restore_terminal(terminal: &mut Term) -> Result<()> {
	disable_raw_mode()?;
	execute!(
		terminal.backend_mut(),
		DisableMouseCapture,
		LeaveAlternateScreen
	)?;
	terminal.show_cursor()?;
	Ok(())
}

fn draw(frame: &mut Frame<'_>, app: &App) {
	let mut constraints = vec![Constraint::Length(2)];
	if app.config_form.is_some() {
		constraints.push(Constraint::Length(8));
	}
	constraints.push(Constraint::Min(10));
	if app.is_processing() {
		constraints.push(Constraint::Length(2));
	}
	let layout = Layout::default()
		.constraints(constraints)
		.split(frame.area());

	draw_header(frame, app, layout[0]);
	let mut index = 1;
	if let Some(form) = &app.config_form {
		draw_config_form(frame, form, layout[index]);
		index += 1;
	}
	draw_repo_table(frame, app, layout[index]);
	index += 1;
	if app.is_processing() && layout.len() > index {
		draw_processing_row(frame, app, layout[index]);
	}
}

fn draw_header(frame: &mut Frame<'_>, app: &App, area: ratatui::layout::Rect) {
	let spinner = spinner_frame();
	let mut title = vec![
		Span::styled(
			"GitHub",
			Style::default()
				.fg(Color::Magenta)
				.add_modifier(Modifier::BOLD),
		),
		Span::raw(format!(
			" [{}] ",
			app.config.github_username.as_deref().unwrap_or("?")
		)),
		Span::styled(
			"⟶",
			Style::default()
				.fg(Color::Cyan)
				.add_modifier(Modifier::BOLD),
		),
		Span::styled(
			format!(
				" Codeberg [{}]   ",
				app.config.codeberg_username.as_deref().unwrap_or("?")
			),
			Style::default()
				.fg(Color::Green)
				.add_modifier(Modifier::BOLD),
		),
	];
	title.extend(count_segment(
		"⌂",
		app.visible_local_count(),
		app.local_loading,
		spinner,
		Color::Blue,
		"local",
	));
	title.push(Span::raw("  "));
	title.extend(count_segment(
		"◆",
		app.visible_github_count(),
		app.github_loading,
		spinner,
		Color::Magenta,
		"github",
	));
	title.push(Span::raw("  "));
	title.extend(count_segment(
		"●",
		app.visible_codeberg_count(),
		app.codeberg_loading,
		spinner,
		Color::Green,
		"codeberg",
	));
	title.push(Span::raw(format!(
		"  ✓ {} selected  {} rows  sort {}",
		app.rows.iter().filter(|row| row.selected).count(),
		app.rows.len(),
		app.sort_mode.label()
	)));
	if let Some(anchor) = app.selection_anchor {
		title.push(Span::raw(format!("  range {}", anchor + 1)));
	}

	let text = vec![
		Line::from(title),
		Line::from(
			"Up/Down move | Space toggle | v anchor | V range | a all | s sort | Enter/m migrate | e edit config | k check | r reload | q quit",
		)
		.style(Style::default().fg(Color::DarkGray)),
	];
	frame.render_widget(Paragraph::new(text), area);
}

fn draw_config_form(frame: &mut Frame<'_>, form: &ConfigForm, area: ratatui::layout::Rect) {
	let rows = vec![
		Line::from(vec![
			Span::styled(
				"required config",
				Style::default()
					.fg(Color::Yellow)
					.add_modifier(Modifier::BOLD),
			),
			Span::raw("  Tab field  Enter save  Esc close"),
		]),
		config_field_line(form, ConfigField::GithubUsername, &form.github_username),
		config_field_line(form, ConfigField::GithubToken, &form.github_token),
		config_field_line(form, ConfigField::CodebergUsername, &form.codeberg_username),
		config_field_line(form, ConfigField::CodebergToken, &form.codeberg_token),
	];
	frame.render_widget(
		Paragraph::new(rows)
			.block(Block::default().borders(Borders::ALL))
			.wrap(Wrap { trim: true }),
		area,
	);
}

fn config_field_line<'a>(form: &ConfigForm, field: ConfigField, value: &'a str) -> Line<'a> {
	let active = form.field == field;
	let marker = if active { ">" } else { " " };
	let shown = if matches!(field, ConfigField::GithubToken | ConfigField::CodebergToken)
		&& !active
		&& !value.is_empty()
	{
		"••••••••"
	} else if value.is_empty() {
		"missing"
	} else {
		value
	};
	let style = if active {
		Style::default()
			.fg(Color::Cyan)
			.add_modifier(Modifier::BOLD)
	} else if value.is_empty() {
		Style::default().fg(Color::Red)
	} else {
		Style::default().fg(Color::Gray)
	};
	Line::from(vec![
		Span::raw(marker),
		Span::raw(" "),
		Span::styled(format!("{:<14}", field.label()), style),
		Span::raw(" "),
		Span::styled(shown, style),
	])
}

fn draw_repo_table(frame: &mut Frame<'_>, app: &App, area: ratatui::layout::Rect) {
	let today_key = today_key_utc();
	let visible_rows = area.height.saturating_sub(1).max(1) as usize;
	let start = if app.cursor >= visible_rows {
		app.cursor + 1 - visible_rows
	} else {
		0
	};
	let end = (start + visible_rows).min(app.rows.len());

	let header = Row::new(vec![
		Cell::from(""),
		Cell::from(""),
		Cell::from("loc"),
		Cell::from("gh"),
		Cell::from("cb"),
		Cell::from("repo"),
		Cell::from("path / description"),
		Cell::from("updated"),
		Cell::from("status"),
	])
	.style(
		Style::default()
			.fg(Color::DarkGray)
			.add_modifier(Modifier::BOLD),
	);

	let rows = app.rows[start..end]
		.iter()
		.enumerate()
		.map(|(offset, row)| {
			let index = start + offset;
			Row::new(vec![
				Cell::from(if index == app.cursor { ">" } else { " " }),
				selection_indicator(row.selected, app.selection_anchor == Some(index)),
				indicator(row.is_local(), "⌂", Color::Blue),
				indicator(row.is_on_github(), "◆", Color::Magenta),
				indicator(row.is_on_codeberg(), "●", Color::Green),
				Cell::from(row.repo_label(&app.config.project_dir))
					.style(Style::default().add_modifier(Modifier::BOLD)),
				Cell::from(row.detail(&app.config.project_dir)),
				Cell::from(row.updated_label(today_key)),
				Cell::from(row.status_label()).style(row_status_style(row)),
			])
			.style(row_style(row.selected, index == app.cursor))
		})
		.collect::<Vec<_>>();

	let table = Table::new(
		rows,
		[
			Constraint::Length(1),
			Constraint::Length(1),
			Constraint::Length(3),
			Constraint::Length(2),
			Constraint::Length(2),
			Constraint::Length(30),
			Constraint::Percentage(42),
			Constraint::Length(14),
			Constraint::Length(26),
		],
	)
	.header(header)
	.column_spacing(2);

	frame.render_widget(table, area);
}

fn count_segment(
	icon: &'static str,
	count: usize,
	loading: bool,
	spinner: &'static str,
	color: Color,
	label: &'static str,
) -> Vec<Span<'static>> {
	let loading_text = if loading { spinner } else { "" };
	vec![
		Span::styled(
			icon,
			Style::default().fg(color).add_modifier(Modifier::BOLD),
		),
		Span::raw(format!(" {count}{loading_text} {label}")),
	]
}

fn row_style(selected: bool, cursor: bool) -> Style {
	match (selected, cursor) {
		(true, true) => Style::default()
			.bg(Color::Rgb(35, 82, 108))
			.fg(Color::White)
			.add_modifier(Modifier::BOLD),
		(true, false) => Style::default().bg(Color::Rgb(20, 48, 70)),
		(false, true) => Style::default()
			.bg(Color::Rgb(52, 58, 66))
			.fg(Color::White)
			.add_modifier(Modifier::BOLD),
		(false, false) => Style::default(),
	}
}

fn selection_indicator(selected: bool, anchored: bool) -> Cell<'static> {
	let symbol = match (selected, anchored) {
		(true, true) => "◉",
		(false, true) => "◇",
		(true, false) => "✓",
		(false, false) => " ",
	};
	Cell::from(symbol).style(
		Style::default()
			.fg(if selected || anchored {
				Color::Cyan
			} else {
				Color::DarkGray
			})
			.add_modifier(Modifier::BOLD),
	)
}

fn indicator(active: bool, label: &'static str, color: Color) -> Cell<'static> {
	if active {
		Cell::from(label).style(Style::default().fg(color).add_modifier(Modifier::BOLD))
	} else {
		Cell::from(" ")
	}
}

fn today_key_utc() -> i64 {
	let Ok(duration) = SystemTime::now().duration_since(UNIX_EPOCH) else {
		return 0;
	};
	let days = (duration.as_secs() / 86_400) as i64;
	let (year, month, day) = civil_from_days(days);
	year * 10_000 + month * 100 + day
}

fn spinner_frame() -> &'static str {
	let millis = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|duration| duration.as_millis() as usize)
		.unwrap_or(0);
	spinner_frame_for_tick(millis / 100)
}

fn spinner_frame_for_tick(tick: usize) -> &'static str {
	SPINNER_FRAMES[tick % SPINNER_FRAMES.len()]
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

fn row_status_style(row: &migrate_github_to_codeberg::app::RepoRow) -> Style {
	match (&row.copy_status, &row.local_status) {
		(CopyStatus::Failed(_), _) | (_, LocalStatus::Failed(_)) => Style::default().fg(Color::Red),
		(CopyStatus::Running, _)
		| (_, LocalStatus::Pushing)
		| (_, LocalStatus::WaitingForCodeberg) => Style::default().fg(Color::Yellow),
		(CopyStatus::Copied | CopyStatus::AlreadyExists, LocalStatus::Updated) => {
			Style::default().fg(Color::Green)
		}
		(CopyStatus::Copied | CopyStatus::AlreadyExists, _) => Style::default().fg(Color::Green),
		_ if row.has_upstream_remote() => Style::default().fg(Color::Yellow),
		_ => Style::default().fg(Color::Gray),
	}
}

fn draw_processing_row(frame: &mut Frame<'_>, app: &App, area: ratatui::layout::Rect) {
	let spinner = spinner_frame();
	let running_copies = app
		.rows
		.iter()
		.filter(|row| row.copy_status == CopyStatus::Running)
		.count();
	let mut parts = Vec::new();
	if app.local_loading {
		parts.push("⌂ scanning local".to_string());
	}
	if app.github_loading {
		parts.push("◆ loading GitHub".to_string());
	}
	if app.codeberg_loading {
		parts.push("● loading Codeberg".to_string());
	}
	if app.access_check_running {
		parts.push("check running".to_string());
	}
	if running_copies > 0 {
		parts.push(format!("copying {running_copies}"));
	}
	let latest = app
		.messages
		.back()
		.map(|message| format!("  {message}"))
		.unwrap_or_default();
	frame.render_widget(
		Paragraph::new(vec![Line::from(format!(
			"{spinner} {}{latest}",
			parts.join("  ")
		))])
		.wrap(Wrap { trim: true })
		.style(Style::default().fg(Color::Yellow)),
		area,
	);
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn spinner_cycles_frames() {
		assert_eq!(spinner_frame_for_tick(0), "⠋");
		assert_eq!(spinner_frame_for_tick(1), "⠙");
		assert_eq!(spinner_frame_for_tick(SPINNER_FRAMES.len()), "⠋");
	}
}

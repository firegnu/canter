//! `canter schedule` subcommand for managing scheduled tasks on the local or remote server.

use canter_protocol::{
    PermissionMode, ReasoningEffort, Schedule, ScheduleCreateParams, ScheduleInput, ScheduleRun,
    ScheduleRunStatus, ScheduleSpec, ScheduleTrigger, ScheduleUpdateParams, parse_days_spec,
    parse_duration_ms, parse_once_time, parse_time_hhmm,
};
use canter_tui::schedules::{
    format_schedule_spec, format_timestamp_in, format_timestamp_with_tz, is_once_done,
    resolve_schedule_input, schedule_directory_label, timezone_label,
};
use chrono::Utc;
use std::path::Path;

pub const HELP: &str = "\
Usage:
  canter [--server <name>] schedule add [options]
  canter [--server <name>] schedule list
  canter [--server <name>] schedule edit <id> [options]
  canter [--server <name>] schedule pause <id>
  canter [--server <name>] schedule resume <id>
  canter [--server <name>] schedule rm <id>
  canter [--server <name>] schedule run <id>
  canter [--server <name>] schedule runs [<schedule-id>] [--limit <n>] [--unread]
  canter [--server <name>] schedule read <run-id> | --all

Add / edit options:
  --cwd <path>          Working directory on the server (required for --server;
                        defaults to the current directory locally)
  --at <HH:MM>          Run daily at HH:MM (24-hour, server local timezone)
  --days <spec>         With --at: weekdays (e.g. mon-fri, mon,wed,fri, weekends)
  --cron <expr>         Standard 5-field cron expression (server local timezone)
  --in <duration>       Run once after a relative duration (e.g. 30m, 2h, 1h30m)
  --once <time>         Run once at HH:MM (next occurrence) or 'YYYY-MM-DD HH:MM'
                        (server local timezone)
  --prompt <text>       Prompt sent as the first user message of the session
  --name <name>         Task name (optional on add; derived from prompt if omitted)
  --model <model>       Model override (use --default-model on edit to clear)
  --effort <level>      Reasoning effort: none|low|medium|high|xhigh|max
                        (use --default-effort on edit to clear)
  --mode <mode>         Permission mode: auto-review (default), ask-for-execution,
                        always-ask, allow-all
  --paused              Create or set the task as paused (--active on edit to resume)
";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Add(AddArgs),
    List,
    Edit(EditArgs),
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Remove {
        id: String,
    },
    Run {
        id: String,
    },
    Read {
        run_id: Option<String>,
    },
    Runs {
        unread: bool,
        id: Option<String>,
        limit: Option<usize>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct AddArgs {
    pub cwd: Option<String>,
    pub schedule: ScheduleInput,
    pub prompt: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub approval_policy: PermissionMode,
    pub paused: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct EditArgs {
    pub id: String,
    pub cwd: Option<String>,
    pub schedule: Option<ScheduleInput>,
    pub prompt: Option<String>,
    pub name: Option<String>,
    pub model: Option<String>,
    pub clear_model: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub clear_reasoning_effort: bool,
    pub approval_policy: Option<PermissionMode>,
    pub paused: Option<bool>,
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Ok(Command::Help);
    };
    match sub {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "list" | "ls" => {
            if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
                return Ok(Command::Help);
            }
            if args.len() != 1 {
                return Err("schedule list does not accept arguments".into());
            }
            Ok(Command::List)
        }
        "add" => parse_add(&args[1..]),
        "edit" => parse_edit(&args[1..]),
        "pause" => parse_single_id("pause", &args[1..], |id| Command::Pause { id }),
        "resume" => parse_single_id("resume", &args[1..], |id| Command::Resume { id }),
        "rm" | "remove" | "delete" => {
            parse_single_id("rm", &args[1..], |id| Command::Remove { id })
        }
        "run" => parse_single_id("run", &args[1..], |id| Command::Run { id }),
        "read" => match &args[1..] {
            [flag] if flag == "--all" => Ok(Command::Read { run_id: None }),
            _ => parse_single_id("read", &args[1..], |id| Command::Read { run_id: Some(id) }),
        },
        "runs" => parse_runs(&args[1..]),
        other => Err(format!(
            "unknown schedule subcommand '{other}'; use add, list, edit, pause, resume, rm, run, runs, or read"
        )),
    }
}

fn parse_single_id(
    sub: &str,
    args: &[String],
    build: impl FnOnce(String) -> Command,
) -> Result<Command, String> {
    match args {
        [flag] if flag == "-h" || flag == "--help" => Ok(Command::Help),
        [id] if !id.starts_with('-') && !id.trim().is_empty() => Ok(build(id.clone())),
        _ => Err(format!("usage: canter schedule {sub} <id>")),
    }
}

fn parse_add(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(Command::Help);
    }
    let mut cwd = None;
    let mut at = None;
    let mut days = None;
    let mut cron = None;
    let mut in_duration = None;
    let mut once = None;
    let mut prompt = None;
    let mut name = None;
    let mut model = None;
    let mut reasoning_effort = None;
    let mut approval_policy = PermissionMode::AutoReview;
    let mut paused = false;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--cwd" => cwd = Some(next_value(&mut iter, "--cwd")?),
            "--at" => at = Some(next_value(&mut iter, "--at")?),
            "--days" => days = Some(next_value(&mut iter, "--days")?),
            "--cron" => cron = Some(next_value(&mut iter, "--cron")?),
            "--in" => in_duration = Some(next_value(&mut iter, "--in")?),
            "--once" => once = Some(next_value(&mut iter, "--once")?),
            "--prompt" => prompt = Some(next_value(&mut iter, "--prompt")?),
            "--name" => name = Some(next_value(&mut iter, "--name")?),
            "--model" => model = Some(next_value(&mut iter, "--model")?),
            "--effort" => {
                reasoning_effort = Some(parse_effort(&next_value(&mut iter, "--effort")?)?)
            }
            "--mode" => approval_policy = parse_mode(&next_value(&mut iter, "--mode")?)?,
            "--paused" => paused = true,
            other => return Err(format!("unknown schedule add option: {other}")),
        }
    }
    let schedule = build_schedule_input(
        at.as_deref(),
        days.as_deref(),
        cron.as_deref(),
        in_duration.as_deref(),
        once.as_deref(),
    )?
    .ok_or(
        "schedule add requires --at <HH:MM> [--days <spec>], --cron <expr>, --in <duration>, or --once <time>",
    )?;
    let prompt = prompt.ok_or("schedule add requires --prompt <text>")?;
    if prompt.trim().is_empty() {
        return Err("--prompt cannot be empty".into());
    }
    Ok(Command::Add(AddArgs {
        cwd,
        schedule,
        prompt,
        name,
        model,
        reasoning_effort,
        approval_policy,
        paused,
    }))
}

fn parse_edit(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(Command::Help);
    }
    let Some(id) = args.first().filter(|id| !id.starts_with('-')) else {
        return Err("usage: canter schedule edit <id> [options]".into());
    };
    let mut edit = EditArgs {
        id: id.clone(),
        ..Default::default()
    };
    let mut at = None;
    let mut days = None;
    let mut cron = None;
    let mut in_duration = None;
    let mut once = None;

    let mut iter = args[1..].iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--cwd" => edit.cwd = Some(next_value(&mut iter, "--cwd")?),
            "--at" => at = Some(next_value(&mut iter, "--at")?),
            "--days" => days = Some(next_value(&mut iter, "--days")?),
            "--cron" => cron = Some(next_value(&mut iter, "--cron")?),
            "--in" => in_duration = Some(next_value(&mut iter, "--in")?),
            "--once" => once = Some(next_value(&mut iter, "--once")?),
            "--prompt" => edit.prompt = Some(next_value(&mut iter, "--prompt")?),
            "--name" => edit.name = Some(next_value(&mut iter, "--name")?),
            "--model" => {
                let value = next_value(&mut iter, "--model")?;
                if value.trim().is_empty() {
                    edit.clear_model = true;
                    edit.model = None;
                } else {
                    edit.model = Some(value);
                    edit.clear_model = false;
                }
            }
            "--default-model" => {
                edit.clear_model = true;
                edit.model = None;
            }
            "--effort" => {
                let value = next_value(&mut iter, "--effort")?;
                if value.trim().is_empty() {
                    edit.clear_reasoning_effort = true;
                    edit.reasoning_effort = None;
                } else {
                    edit.reasoning_effort = Some(parse_effort(&value)?);
                    edit.clear_reasoning_effort = false;
                }
            }
            "--default-effort" => {
                edit.clear_reasoning_effort = true;
                edit.reasoning_effort = None;
            }
            "--mode" => edit.approval_policy = Some(parse_mode(&next_value(&mut iter, "--mode")?)?),
            "--paused" => edit.paused = Some(true),
            "--active" => edit.paused = Some(false),
            other => return Err(format!("unknown schedule edit option: {other}")),
        }
    }
    edit.schedule = build_schedule_input(
        at.as_deref(),
        days.as_deref(),
        cron.as_deref(),
        in_duration.as_deref(),
        once.as_deref(),
    )?;
    if edit.cwd.is_none()
        && edit.schedule.is_none()
        && edit.prompt.is_none()
        && edit.name.is_none()
        && edit.model.is_none()
        && !edit.clear_model
        && edit.reasoning_effort.is_none()
        && !edit.clear_reasoning_effort
        && edit.approval_policy.is_none()
        && edit.paused.is_none()
    {
        return Err("schedule edit requires at least one field to update".into());
    }
    Ok(Command::Edit(edit))
}

fn parse_runs(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(Command::Help);
    }
    let mut id = None;
    let mut limit = None;
    let mut unread = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--unread" => unread = true,
            "--limit" => {
                let value = next_value(&mut iter, "--limit")?;
                let parsed: usize = value
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or("--limit must be a positive integer")?;
                limit = Some(parsed);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown schedule runs option: {other}"));
            }
            positional => {
                if id.is_some() {
                    return Err(
                        "usage: canter schedule runs [<schedule-id>] [--limit <n>] [--unread]"
                            .into(),
                    );
                }
                id = Some(positional.to_string());
            }
        }
    }
    Ok(Command::Runs { id, limit, unread })
}

fn next_value(iter: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<String, String> {
    iter.next()
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn build_schedule_input(
    at: Option<&str>,
    days: Option<&str>,
    cron: Option<&str>,
    in_duration: Option<&str>,
    once: Option<&str>,
) -> Result<Option<ScheduleInput>, String> {
    let has_at_or_days = at.is_some() || days.is_some();
    let kind_count = usize::from(has_at_or_days)
        + usize::from(cron.is_some())
        + usize::from(in_duration.is_some())
        + usize::from(once.is_some());
    if kind_count > 1 {
        return Err("use only one of --at [--days], --cron, --in, or --once".into());
    }
    if days.is_some() && at.is_none() {
        return Err("--days requires --at <HH:MM>".into());
    }
    if let Some(expr) = cron {
        let spec = ScheduleSpec::Cron {
            expression: expr.trim().to_string(),
        };
        spec.to_cron_expression()?;
        return Ok(Some(ScheduleInput::Recurring(spec)));
    }
    if let Some(duration) = in_duration {
        let duration_ms = parse_duration_ms(duration)?;
        return Ok(Some(ScheduleInput::In { duration_ms }));
    }
    if let Some(target) = once {
        let parsed = parse_once_time(target)?;
        return Ok(Some(ScheduleInput::Once(parsed)));
    }
    if let Some(at) = at {
        let (hour, minute) = parse_time_hhmm(at)?;
        let spec = match days {
            None => ScheduleSpec::Daily { hour, minute },
            Some(spec) => match parse_days_spec(spec)? {
                None => ScheduleSpec::Daily { hour, minute },
                Some(days) => ScheduleSpec::Weekly { days, hour, minute },
            },
        };
        return Ok(Some(ScheduleInput::Recurring(spec)));
    }
    Ok(None)
}

pub fn parse_mode(value: &str) -> Result<PermissionMode, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto-review" | "autoreview" => Ok(PermissionMode::AutoReview),
        "ask-for-execution" | "askforexecution" => Ok(PermissionMode::AskForExecution),
        "always-ask" | "alwaysask" => Ok(PermissionMode::AlwaysAsk),
        "allow-all" | "allowall" => Ok(PermissionMode::AllowAll),
        other => Err(format!(
            "unknown permission mode '{other}'; use auto-review, ask-for-execution, always-ask, or allow-all"
        )),
    }
}

pub fn format_mode(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::AutoReview => "auto-review",
        PermissionMode::AskForExecution => "ask-for-execution",
        PermissionMode::AlwaysAsk => "always-ask",
        PermissionMode::AllowAll => "allow-all",
        PermissionMode::Unknown => "unknown",
    }
}

pub fn parse_effort(value: &str) -> Result<ReasoningEffort, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(ReasoningEffort::None),
        "low" => Ok(ReasoningEffort::Low),
        "medium" => Ok(ReasoningEffort::Medium),
        "high" => Ok(ReasoningEffort::High),
        "xhigh" => Ok(ReasoningEffort::Xhigh),
        "max" => Ok(ReasoningEffort::Max),
        other => Err(format!(
            "unknown reasoning effort '{other}'; use none, low, medium, high, xhigh, or max"
        )),
    }
}

fn resolve_cwd(
    context: &crate::Context,
    cwd: Option<String>,
    required: bool,
) -> Result<Option<String>, String> {
    if context.server.is_some() {
        match cwd {
            Some(path) if Path::new(&path).is_absolute() => Ok(Some(path)),
            Some(_) => Err("--cwd must be an absolute path on the server machine".into()),
            None if required => {
                Err("Remote schedules require --cwd <absolute path on the server machine>".into())
            }
            None => Ok(None),
        }
    } else {
        match cwd {
            Some(path) => {
                let p = Path::new(&path);
                let abs = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    context.cwd.join(p)
                };
                abs.to_str()
                    .map(|s| Some(s.to_string()))
                    .ok_or_else(|| "directory path is not UTF-8".into())
            }
            None if required => context
                .cwd
                .to_str()
                .map(|s| Some(s.to_string()))
                .ok_or_else(|| "current directory path is not UTF-8".into()),
            None => Ok(None),
        }
    }
}

fn format_next_run(schedule: &Schedule, timezone: &str) -> String {
    if is_once_done(schedule, &[]) {
        "done".into()
    } else if schedule.paused {
        "paused".into()
    } else if let Some(next) = schedule.next_run_at {
        format_timestamp_with_tz(
            next,
            schedule.next_run_utc_offset_seconds,
            timezone,
            "%Y-%m-%d %H:%M",
        )
    } else {
        "none".into()
    }
}

fn format_status(status: ScheduleRunStatus) -> &'static str {
    match status {
        ScheduleRunStatus::Running => "running",
        ScheduleRunStatus::WaitingApproval => "waiting approval",
        ScheduleRunStatus::Completed => "completed",
        ScheduleRunStatus::Failed => "failed",
        ScheduleRunStatus::Interrupted => "interrupted",
        ScheduleRunStatus::Skipped => "skipped",
        ScheduleRunStatus::Missed => "missed",
        ScheduleRunStatus::Unknown => "unknown",
    }
}

fn format_trigger(trigger: ScheduleTrigger) -> &'static str {
    match trigger {
        ScheduleTrigger::Scheduled => "scheduled",
        ScheduleTrigger::Manual => "manual",
        ScheduleTrigger::Unknown => "unknown",
    }
}

fn format_run_line(run: &ScheduleRun, timezone: &str) -> String {
    let when = format_timestamp_in(
        run.started_at.unwrap_or(run.scheduled_at),
        run.utc_offset_seconds,
        timezone,
        "%Y-%m-%d %H:%M",
    );
    let cost = run
        .cost
        .as_ref()
        .map(canter_tui::usage::format_cost)
        .unwrap_or_else(|| "-".into());
    let session = run
        .session_id
        .as_deref()
        .map(|id| format!(" · session {id}"))
        .unwrap_or_default();
    let mut line = format!(
        "{when}  {}  [{}]  {}  cost {cost}{session}",
        run.schedule_name,
        format_trigger(run.trigger),
        format_status(run.status)
    );
    if !run.read {
        line.push_str(" [unread]");
    }
    line.push_str(&format!(" · run {}", run.id));
    if let Some(reason) = &run.reason {
        line.push_str(&format!("\n  {reason}"));
    }
    line
}

pub async fn run(command: Command, context: crate::Context) -> Result<String, String> {
    if command == Command::Help {
        return Ok(HELP.to_string());
    }
    let connection = context.connect().await?;
    if let Some(warning) = &connection.warning {
        eprintln!("{warning}");
    }
    let client = connection.client;
    match command {
        Command::Help => unreachable!(),
        Command::Add(args) => {
            let cwd = resolve_cwd(&context, args.cwd, true)?.expect("required cwd");
            let schedule = match &args.schedule {
                ScheduleInput::Recurring(spec) => spec.clone(),
                ScheduleInput::In { .. } => {
                    resolve_schedule_input(&args.schedule, Utc::now().timestamp_millis(), "", None)?
                }
                ScheduleInput::Once(_) => {
                    let list = client
                        .list_schedules()
                        .await
                        .map_err(|error| error.to_string())?;
                    let sample_offset =
                        list.data.iter().find_map(|s| s.next_run_utc_offset_seconds);
                    resolve_schedule_input(
                        &args.schedule,
                        Utc::now().timestamp_millis(),
                        &list.timezone,
                        sample_offset,
                    )?
                }
            };
            let response = client
                .create_schedule(&ScheduleCreateParams {
                    name: args.name,
                    kind: Default::default(),
                    cwd,
                    prompt: args.prompt,
                    schedule,
                    model: args.model,
                    reasoning_effort: args.reasoning_effort,
                    approval_policy: Some(args.approval_policy),
                    paused: args.paused,
                })
                .await
                .map_err(|error| error.to_string())?;
            let s = response.schedule;
            Ok(format!(
                "Created schedule {} ({})\n  When: {}\n  Next run: {}\n  Mode: {}\n  Directory: {}\n",
                s.id,
                s.name,
                format_schedule_spec(
                    &s.schedule,
                    s.next_run_utc_offset_seconds,
                    &response.timezone
                ),
                format_next_run(&s, &response.timezone),
                format_mode(s.approval_policy),
                s.cwd,
            ))
        }
        Command::List => {
            let response = client
                .list_schedules()
                .await
                .map_err(|error| error.to_string())?;
            let (sample_ms, sample_offset) = response
                .data
                .iter()
                .find_map(|s| {
                    s.next_run_at
                        .map(|ms| (Some(ms), s.next_run_utc_offset_seconds))
                })
                .unwrap_or((None, None));
            let tz_label = timezone_label(&response.timezone, sample_ms, sample_offset);
            if response.data.is_empty() {
                return Ok(format!(
                    "No scheduled tasks (server timezone: {tz_label}).\n"
                ));
            }
            let mut out = format!("Schedules (timezone: {tz_label}):\n");
            for s in &response.data {
                let state = if is_once_done(s, &[]) {
                    "done"
                } else if s.paused {
                    "paused"
                } else {
                    "active"
                };
                let model = s.model.as_deref().unwrap_or("default");
                let effort = s.reasoning_effort.map(|e| e.as_str()).unwrap_or("default");
                out.push_str(&format!(
                    "  {}  {}  [{}]  {}  next: {}  mode: {}  model: {model} ({effort})\n    cwd: {}\n",
                    s.id,
                    s.name,
                    state,
                    format_schedule_spec(
                        &s.schedule,
                        s.next_run_utc_offset_seconds,
                        &response.timezone
                    ),
                    format_next_run(s, &response.timezone),
                    format_mode(s.approval_policy),
                    schedule_directory_label(s),
                ));
            }
            Ok(out)
        }
        Command::Edit(args) => {
            let cwd = resolve_cwd(&context, args.cwd, false)?;
            let schedule = if let Some(input) = &args.schedule {
                let existing = client
                    .get_schedule(&args.id)
                    .await
                    .map_err(|error| error.to_string())?;
                if existing.schedule.schedule == ScheduleSpec::Unknown {
                    return Err("cannot edit the schedule time of an unknown schedule type".into());
                }
                let resolved = resolve_schedule_input(
                    input,
                    Utc::now().timestamp_millis(),
                    &existing.timezone,
                    existing.schedule.next_run_utc_offset_seconds,
                )?;
                Some(resolved)
            } else {
                None
            };
            let model = if args.clear_model {
                Some(String::new())
            } else {
                args.model
            };
            let response = client
                .update_schedule(
                    &args.id,
                    &ScheduleUpdateParams {
                        name: args.name,
                        cwd,
                        prompt: args.prompt,
                        schedule,
                        model,
                        reasoning_effort: args.reasoning_effort,
                        clear_reasoning_effort: args.clear_reasoning_effort,
                        approval_policy: args.approval_policy,
                        paused: args.paused,
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            let s = response.schedule;
            Ok(format!(
                "Updated schedule {} ({})\n  When: {}\n  Next run: {}\n  Mode: {}\n",
                s.id,
                s.name,
                format_schedule_spec(
                    &s.schedule,
                    s.next_run_utc_offset_seconds,
                    &response.timezone
                ),
                format_next_run(&s, &response.timezone),
                format_mode(s.approval_policy),
            ))
        }
        Command::Pause { id } => {
            let response = client
                .pause_schedule(&id)
                .await
                .map_err(|error| error.to_string())?;
            Ok(format!(
                "Paused schedule {} ({}).\n",
                response.schedule.id, response.schedule.name
            ))
        }
        Command::Resume { id } => {
            let response = client
                .resume_schedule(&id)
                .await
                .map_err(|error| error.to_string())?;
            let s = response.schedule;
            Ok(format!(
                "Resumed schedule {} ({}). Next run: {}.\n",
                s.id,
                s.name,
                format_next_run(&s, &response.timezone)
            ))
        }
        Command::Remove { id } => {
            let response = client
                .delete_schedule(&id)
                .await
                .map_err(|error| error.to_string())?;
            Ok(format!("Removed schedule {}.\n", response.id))
        }
        Command::Run { id } => {
            let response = client
                .run_schedule(&id)
                .await
                .map_err(|error| error.to_string())?;
            let run = response.run;
            let session = run.session_id.as_deref().unwrap_or("-");
            Ok(format!(
                "Started manual run {} for {} ({}) in session {session}.\n",
                run.id, run.schedule_id, run.schedule_name
            ))
        }
        Command::Read { run_id } => {
            client
                .require_schedule_inbox()
                .await
                .map_err(|e| e.to_string())?;
            let counts = client
                .mark_schedule_read(run_id.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "Marked as read. Unread results: {}.\n",
                counts.unread_count
            ))
        }
        Command::Runs { id, limit, unread } => {
            let response = client
                .filtered_schedule_runs(id.as_deref(), limit, unread)
                .await
                .map_err(|error| error.to_string())?;
            if response.data.is_empty() {
                return Ok(if unread {
                    "No unread scheduled results.\n"
                } else {
                    "No schedule runs recorded.\n"
                }
                .into());
            }
            let (sample_ms, sample_offset) = response
                .data
                .first()
                .map(|r| {
                    (
                        Some(r.started_at.unwrap_or(r.scheduled_at)),
                        r.utc_offset_seconds,
                    )
                })
                .unwrap_or((None, None));
            let tz_label = timezone_label(&response.timezone, sample_ms, sample_offset);
            let mut out = format!("Schedule runs (timezone: {tz_label}):\n");
            for run in &response.data {
                out.push_str(&format_run_line(run, &response.timezone));
                out.push('\n');
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canter_protocol::Weekday;

    #[test]
    fn parses_add_with_at_days_and_options() {
        let args: Vec<String> = [
            "add",
            "--cwd",
            "/work",
            "--at",
            "09:00",
            "--days",
            "mon-fri",
            "--prompt",
            "Check CI",
            "--name",
            "Morning CI",
            "--model",
            "deepseek-flash",
            "--effort",
            "low",
            "--mode",
            "ask-for-execution",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = parse(&args).unwrap();
        assert_eq!(
            parsed,
            Command::Add(AddArgs {
                cwd: Some("/work".into()),
                schedule: ScheduleInput::Recurring(ScheduleSpec::Weekly {
                    days: vec![
                        Weekday::Mon,
                        Weekday::Tue,
                        Weekday::Wed,
                        Weekday::Thu,
                        Weekday::Fri,
                    ],
                    hour: 9,
                    minute: 0,
                }),
                prompt: "Check CI".into(),
                name: Some("Morning CI".into()),
                model: Some("deepseek-flash".into()),
                reasoning_effort: Some(ReasoningEffort::Low),
                approval_policy: PermissionMode::AskForExecution,
                paused: false,
            })
        );
    }

    #[test]
    fn parses_add_with_cron_and_defaults_to_auto_review() {
        let args: Vec<String> = ["add", "--cron", "0 9 * * 1-5", "--prompt", "Daily summary"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed = parse(&args).unwrap();
        match parsed {
            Command::Add(add) => {
                assert_eq!(
                    add.schedule,
                    ScheduleInput::Recurring(ScheduleSpec::Cron {
                        expression: "0 9 * * 1-5".into(),
                    })
                );
                assert_eq!(add.approval_policy, PermissionMode::AutoReview);
            }
            other => panic!("expected Add, got {other:?}"),
        }
    }

    #[test]
    fn rejects_conflicting_at_and_cron() {
        let args: Vec<String> = [
            "add",
            "--at",
            "09:00",
            "--cron",
            "0 9 * * *",
            "--prompt",
            "hi",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(parse(&args).is_err());
    }

    // Rework item 12 / Re-review item 3 (CLI side): creation/list next-run and run-history
    // timestamps format using the server-provided UTC offset for that instant (never client-bundled
    // timezone rules), and unknown/missing-offset fallbacks never mislabel client local time.
    #[test]
    fn formats_schedule_and_run_times_in_server_timezone() {
        // 2026-12-10T01:00:00Z (+08:00 Asia/Shanghai => 2026-12-10 09:00; -05:00 NY => 2026-12-09 20:00)
        let fixed_ms = 1_796_864_400_000i64;
        // 2026-12-10T16:00:00Z (-07:00 America/Vancouver 2026f permanent DST => 2026-12-10 09:00)
        let vancouver_ms = 1_796_918_400_000i64;
        let mut schedule = Schedule {
            id: "sched-1".into(),
            name: "Morning check".into(),
            kind: Default::default(),
            cwd: "/work".into(),
            prompt: "Check".into(),
            schedule: ScheduleSpec::Daily { hour: 9, minute: 0 },
            model: None,
            reasoning_effort: None,
            approval_policy: PermissionMode::AutoReview,
            paused: false,
            next_run_at: Some(fixed_ms),
            next_run_utc_offset_seconds: Some(8 * 3600),
            created_at: fixed_ms,
            updated_at: fixed_ms,
        };
        let mut run = ScheduleRun {
            id: "run-1".into(),
            schedule_id: "sched-1".into(),
            schedule_name: "Morning check".into(),
            trigger: ScheduleTrigger::Scheduled,
            status: ScheduleRunStatus::Completed,
            read: true,
            scheduled_at: fixed_ms,
            started_at: Some(fixed_ms),
            utc_offset_seconds: Some(8 * 3600),
            completed_at: Some(fixed_ms + 5_000),
            missed_until: None,
            missed_count: None,
            session_id: Some("sess-1".into()),
            reason: None,
            cost: None,
        };

        assert_eq!(
            format_next_run(&schedule, "Asia/Shanghai"),
            "2026-12-10 09:00 (Asia/Shanghai)"
        );
        assert!(
            format_run_line(&run, "Asia/Shanghai").starts_with("2026-12-10 09:00  Morning check"),
            "unexpected Shanghai run line: {}",
            format_run_line(&run, "Asia/Shanghai")
        );

        schedule.next_run_at = Some(vancouver_ms);
        schedule.next_run_utc_offset_seconds = Some(-7 * 3600);
        run.scheduled_at = vancouver_ms;
        run.started_at = Some(vancouver_ms);
        run.utc_offset_seconds = Some(-7 * 3600);
        assert_eq!(
            format_next_run(&schedule, "America/Vancouver"),
            "2026-12-10 09:00 (America/Vancouver)"
        );
        assert!(
            format_run_line(&run, "America/Vancouver")
                .starts_with("2026-12-10 09:00  Morning check"),
            "unexpected Vancouver run line: {}",
            format_run_line(&run, "America/Vancouver")
        );

        schedule.next_run_at = Some(fixed_ms);
        schedule.next_run_utc_offset_seconds = Some(-5 * 3600);
        run.scheduled_at = fixed_ms;
        run.started_at = Some(fixed_ms);
        run.utc_offset_seconds = Some(-5 * 3600);
        assert_eq!(
            format_next_run(&schedule, "America/New_York"),
            "2026-12-09 20:00 (America/New_York)"
        );
        assert!(
            format_run_line(&run, "America/New_York")
                .starts_with("2026-12-09 20:00  Morning check"),
            "unexpected New York run line: {}",
            format_run_line(&run, "America/New_York")
        );

        // Fixed offset string works even if offset_seconds is absent.
        schedule.next_run_utc_offset_seconds = None;
        assert_eq!(
            format_next_run(&schedule, "+05:30"),
            "2026-12-10 06:30 (+05:30)"
        );

        // Missing server offset with non-fixed timezone name must never mislabel client local time.
        let fallback = format_next_run(&schedule, "Mars/Olympus");
        assert!(
            fallback.contains("local ") && fallback.contains("server: Mars/Olympus"),
            "unexpected fallback label: {fallback}"
        );
    }

    #[test]
    fn parses_in_and_once_flags_and_rejects_conflicts() {
        let add_in: Vec<String> = ["add", "--in", "1h30m", "--prompt", "Ping later"]
            .into_iter()
            .map(String::from)
            .collect();
        match parse(&add_in).unwrap() {
            Command::Add(args) => assert_eq!(
                args.schedule,
                ScheduleInput::In {
                    duration_ms: 90 * 60_000,
                }
            ),
            other => panic!("expected Add, got {other:?}"),
        }

        let add_once: Vec<String> = [
            "add",
            "--once",
            "2026-12-10 09:00",
            "--prompt",
            "Release check",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        match parse(&add_once).unwrap() {
            Command::Add(args) => assert_eq!(
                args.schedule,
                ScheduleInput::Once(canter_protocol::OnceTime::DateTime {
                    year: 2026,
                    month: 12,
                    day: 10,
                    hour: 9,
                    minute: 0,
                })
            ),
            other => panic!("expected Add, got {other:?}"),
        }

        let edit_once: Vec<String> = ["edit", "sched-1", "--once", "18:30"]
            .into_iter()
            .map(String::from)
            .collect();
        match parse(&edit_once).unwrap() {
            Command::Edit(args) => assert_eq!(
                args.schedule,
                Some(ScheduleInput::Once(canter_protocol::OnceTime::Time {
                    hour: 18,
                    minute: 30,
                }))
            ),
            other => panic!("expected Edit, got {other:?}"),
        }

        for bad in [
            vec!["add", "--in", "30m", "--once", "18:30", "--prompt", "x"],
            vec!["add", "--in", "30m", "--at", "09:00", "--prompt", "x"],
            vec![
                "add",
                "--once",
                "18:30",
                "--cron",
                "0 9 * * *",
                "--prompt",
                "x",
            ],
            vec![
                "add", "--once", "18:30", "--days", "mon-fri", "--prompt", "x",
            ],
        ] {
            let args: Vec<String> = bad.into_iter().map(String::from).collect();
            assert!(
                parse(&args).is_err(),
                "expected conflict error for {args:?}"
            );
        }
    }

    #[test]
    fn formats_once_and_done_schedules() {
        // 2026-12-09 18:30 Asia/Shanghai (+08:00) == 2026-12-09 10:30:00Z
        let at_ms = 1_796_812_200_000i64;
        let done = Schedule {
            id: "sched-once".into(),
            name: "One-shot".into(),
            kind: Default::default(),
            cwd: "/work".into(),
            prompt: "Run once".into(),
            schedule: ScheduleSpec::Once { at: at_ms },
            model: None,
            reasoning_effort: None,
            approval_policy: PermissionMode::AutoReview,
            paused: true,
            next_run_at: None,
            next_run_utc_offset_seconds: None,
            created_at: at_ms - 60_000,
            updated_at: at_ms,
        };
        assert_eq!(
            format_schedule_spec(&done.schedule, None, "Asia/Shanghai"),
            "once 12-09 18:30"
        );
        assert_eq!(format_next_run(&done, "Asia/Shanghai"), "done");
        assert!(is_once_done(&done, &[]));

        let paused_before_firing = Schedule {
            updated_at: at_ms - 30_000,
            ..done
        };
        assert_eq!(
            format_next_run(&paused_before_firing, "Asia/Shanghai"),
            "paused"
        );
        assert!(!is_once_done(&paused_before_firing, &[]));
    }
}

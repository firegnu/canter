//! `canter move <session> --to <server|local>`: move a session between servers
//! using the shared `canter_tui::session_move` orchestrator.

use std::io::{self, Write};

use canter_protocol::MoveReason;
use canter_tui::session_move::{
    MoveDecision, MoveProgress, MovePrompt, MoveRequest, continue_command, move_session_with_prompt,
};

use crate::Context;

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub session_id: String,
    pub to: String,
    pub model: Option<String>,
    pub stop_background: bool,
    pub existing_clone: Option<String>,
}

pub fn parse(args: &[String]) -> Result<Args, String> {
    let usage = "use canter move <session-id> --to <server|local> [--model <model>] [--stop-background] [--clone <target-directory>]";
    let mut session_id: Option<String> = None;
    let mut to: Option<String> = None;
    let mut model: Option<String> = None;
    let mut stop_background = false;
    let mut existing_clone = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--to" => {
                if to.is_some() {
                    return Err("--to may only be given once".into());
                }
                to = Some(
                    iter.next()
                        .filter(|v| !v.is_empty() && !v.starts_with('-'))
                        .ok_or("--to needs a server name or 'local'")?
                        .clone(),
                );
            }
            "-m" | "--model" => {
                if model.is_some() {
                    return Err("--model may only be given once".into());
                }
                model = Some(
                    iter.next()
                        .filter(|v| !v.is_empty() && !v.starts_with('-'))
                        .ok_or("--model needs a model name")?
                        .clone(),
                );
            }
            "--clone" if existing_clone.is_none() => {
                existing_clone = Some(
                    iter.next()
                        .filter(|v| !v.is_empty() && !v.starts_with('-'))
                        .ok_or("--clone needs a directory on the target server")?
                        .clone(),
                );
            }
            "--stop-background" => stop_background = true,
            option if option.starts_with('-') => {
                return Err(format!("unknown option: {option}"));
            }
            value => {
                if session_id.is_some() {
                    return Err(usage.into());
                }
                session_id = Some(value.to_owned());
            }
        }
    }
    let session_id = session_id.ok_or_else(|| usage.to_owned())?;
    let to = to.ok_or_else(|| usage.to_owned())?;
    Ok(Args {
        session_id,
        to,
        model,
        stop_background,
        existing_clone,
    })
}

pub async fn run(args: Args, context: Context) -> Result<String, String> {
    let source_name = context.server.clone().unwrap_or_else(|| "local".into());
    if args.to == source_name {
        return Err(if source_name == "local" {
            "This session is already on the local server.".into()
        } else {
            format!("This session is already on server '{source_name}'.")
        });
    }
    let source = context.connect().await?;
    if let Some(warning) = &source.warning {
        let _ = writeln!(std::io::stderr(), "{warning}");
    }
    let target = if args.to == "local" {
        crate::connect_local(&context.state_dir, &context.executable).await?
    } else {
        crate::remotes::find(&context.state_dir, &args.to)?
            .connect()
            .await
            .map(|(connected, _)| connected)
            .map_err(|error| error.to_string())?
    };
    if let Some(warning) = &target.warning {
        let _ = writeln!(std::io::stderr(), "{warning}");
    }

    let request = MoveRequest {
        session_id: args.session_id,
        source_name,
        target_name: args.to.clone(),
        model_override: args.model,
        existing_clone: args.existing_clone,
        stop_background_commands: args.stop_background,
    };

    let mut last_phase = String::new();
    let outcome = move_session_with_prompt(
        &source.client,
        &target.client,
        request,
        move |progress| {
            let line = progress.to_string();
            let phase = match progress {
                MoveProgress::Transferring { transferred, total }
                    if transferred > 0 && transferred < total =>
                {
                    return;
                }
                _ => line.clone(),
            };
            if phase != last_phase {
                last_phase = phase;
                let _ = writeln!(std::io::stderr(), "{line}");
            }
        },
        |path, prompt| async move {
            tokio::task::spawn_blocking(move || {
                choose_move(&path, prompt).unwrap_or(MoveDecision::Cancel)
            })
            .await
            .unwrap_or(MoveDecision::Cancel)
        },
    )
    .await
    .map_err(|failure| {
        let mut msg = failure.to_string();
        if failure.reason == Some(MoveReason::ModelUnavailable)
            && !failure.available_models.is_empty()
        {
            msg.push_str(&format!(
                "\nAvailable models on {}: {}\nRetry with --model <model>.",
                args.to,
                failure.available_models.join(", ")
            ));
        } else if failure.reason == Some(MoveReason::BackgroundCommands)
            && !failure.background_commands.is_empty()
        {
            msg.push_str("\nRunning background commands:");
            for command in &failure.background_commands {
                msg.push_str(&format!("\n  #{} {}", command.id, command.command));
            }
            msg.push_str("\nRetry with --stop-background to stop them first.");
        }
        msg
    })?;

    let verb = if outcome.move_back {
        "Moved session back to"
    } else {
        "Moved session to"
    };
    let mut output = format!(
        "{verb} {}: {}\nTo continue: {}\n",
        outcome.target_name,
        outcome.session_id,
        continue_command(&outcome.session_id, &outcome.target_name)
    );
    for warning in outcome.warnings {
        output.push_str(&format!("Warning: {warning}\n"));
    }
    Ok(output)
}

fn choose_move(path: &str, prompt: MovePrompt) -> io::Result<MoveDecision> {
    match prompt {
        MovePrompt::WorkConflict(text) => {
            eprintln!("The target path changed: {path}\n{}", text.title);
            loop {
                eprint!(
                    "{} [k], {} [i], keep the target state for all remaining paths [a], or cancel [q]? ",
                    text.keep, text.apply
                );
                io::stderr().flush()?;
                let mut reply = String::new();
                if io::stdin().read_line(&mut reply)? == 0 {
                    return Ok(MoveDecision::Cancel);
                }
                return Ok(match reply.trim().to_ascii_lowercase().as_str() {
                    "k" => MoveDecision::Keep,
                    "i" => MoveDecision::Apply,
                    "a" => MoveDecision::KeepRemaining,
                    "q" => MoveDecision::Cancel,
                    _ => continue,
                });
            }
        }
        MovePrompt::NewWorktree => eprintln!(
            "The original workspace changed. Stay on the source, or move to a new worktree at {path}?"
        ),
        MovePrompt::Directory => eprintln!("Move the session into {path}?"),
    }
    eprint!("Enter y to move, or press Enter to stay on the source [y/N]: ");
    io::stderr().flush()?;
    let mut reply = String::new();
    io::stdin().read_line(&mut reply)?;
    Ok(
        if matches!(reply.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            MoveDecision::Apply
        } else {
            MoveDecision::Keep
        },
    )
}

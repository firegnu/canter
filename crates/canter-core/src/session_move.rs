//! Session move helpers: migration notice, rewind boundary, readiness inspection, and move-out close.
use crate::{
    CoreError, Session,
    context::HistoryEntry,
    session::{State, owned},
};
use canter_model::Message;
use canter_protocol::*;
use canter_store::{SessionWriter, Store};

pub const MOVE_NOTICE_PREFIX: &str = "This session was moved from ";

pub fn moved_out_message(target: Option<&str>) -> String {
    match target.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("This session was moved to {name}. Continue it there."),
        None => "This session was moved to another server. Continue it there.".into(),
    }
}

pub fn move_notice_text(
    kind: SessionKind,
    from: &str,
    to: Option<&str>,
    cwd: &str,
    uploads_dir: Option<&str>,
    cleared_additional_dirs: bool,
) -> String {
    let from_label = match from.trim() {
        "" => "another machine",
        name => name,
    };
    let to_label = to
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("this machine");
    let dir_label = if kind == SessionKind::Chat {
        "The session directory"
    } else {
        "The working directory"
    };
    let uploads_part = uploads_dir
        .map(|dir| format!(", and uploaded files are now under {dir}"))
        .unwrap_or_default();
    let cleared_part = if cleared_additional_dirs {
        " Previously added directories were cleared because they pointed to the old machine."
    } else {
        ""
    };
    format!(
        "{MOVE_NOTICE_PREFIX}{from_label} to {to_label}. {dir_label} is now {cwd}{uploads_part}. File paths mentioned earlier in this conversation refer to the previous machine and may not exist here.{cleared_part}"
    )
}

pub(crate) fn is_notice(message: &Message) -> bool {
    matches!(message, Message::User { text } if text.starts_with(MOVE_NOTICE_PREFIX))
}

/// Append the private move boundary (disabling file rewind across the move) and
/// the migration notice for the model when activating a moved-in session.
pub fn record_activation_history(
    writer: &mut SessionWriter,
    kind: SessionKind,
    from: &str,
    to: Option<&str>,
    cwd: &str,
    uploads_dir: Option<&str>,
    cleared_additional_dirs: bool,
) -> Result<(), CoreError> {
    writer.append_model_history(&HistoryEntry::MoveBoundary)?;
    let message = Message::User {
        text: move_notice_text(kind, from, to, cwd, uploads_dir, cleared_additional_dirs),
    };
    writer.append_model_history(&HistoryEntry::MoveNotice { message })?;
    Ok(())
}

pub struct MoveReadiness {
    pub moving: bool,
    pub moved_out_target: Option<Option<String>>,
    pub pending_requests: bool,
    pub busy: bool,
    pub background_commands: Vec<BackgroundCommand>,
    pub subagent_running: bool,
    pub kind: SessionKind,
    pub parent: Option<SessionParent>,
}

impl State {
    pub(crate) async fn restate_move_notice(&mut self) -> Result<(), CoreError> {
        if let Some(message) = self.move_notice.clone() {
            self.journal
                .record(HistoryEntry::MoveNotice {
                    message: message.clone(),
                })
                .await?;
            self.plan_mode_notices.push(message);
            crate::context::flush_plan_mode_notices(&mut self.history, &mut self.plan_mode_notices);
        }
        Ok(())
    }
}

fn readiness_from_state(state: &State, auto_wake_limit: u32) -> MoveReadiness {
    let snapshot = &state.journal.snapshot;
    let moved_out_target = snapshot
        .move_state
        .as_ref()
        .filter(|m| m.state == SessionMoveState::MovedOut)
        .map(|m| m.target.clone());
    let pending_requests = snapshot.status == SessionStatus::WaitingApproval
        || !state.requests.is_empty()
        || !snapshot.pending_requests.is_empty()
        || !snapshot.agent_requests.is_empty();
    let busy = state.active.is_some()
        || !state.queue.is_empty()
        || !state.steers.is_empty()
        || state.btw.is_some()
        || state.goal_deadline.is_some()
        || (!state.automatic_turns_paused
            && state.background_events.has_pending_wake(auto_wake_limit));
    let background_commands = snapshot
        .background_commands
        .iter()
        .filter(|command| command.running)
        .cloned()
        .collect();
    let subagent_running = snapshot
        .agent
        .as_ref()
        .is_some_and(|agent| agent.status == AgentStatus::Running);
    MoveReadiness {
        moving: state.moving,
        moved_out_target,
        pending_requests,
        busy,
        background_commands,
        subagent_running,
        kind: snapshot.kind(),
        parent: snapshot.parent.clone(),
    }
}

fn apply_moving_locked(state: &mut State, moving: bool, target: Option<String>) {
    state.moving = moving;
    let payload = EventPayload::SessionMoving { moving, target };
    let event = Event {
        seq: 0,
        session_id: state.journal.snapshot.id.clone(),
        timestamp: crate::journal::now(),
        payload: payload.clone(),
    };
    let _ = apply_event_mut(&mut state.journal.snapshot, &event);
    state.journal.ephemeral(payload);
}

impl Session {
    pub async fn move_readiness(&self) -> MoveReadiness {
        let state = self.shared.state.lock().await;
        readiness_from_state(&state, self.shared.next_options().auto_wake_limit)
    }

    /// Atomically verify idle move readiness and freeze the session under the same
    /// Core state lock so no concurrent input can slip in between check and freeze.
    pub async fn try_begin_move(
        &self,
        target: Option<String>,
        allow_subagent: bool,
    ) -> Result<(MoveReadiness, u64, String), MoveReadiness> {
        let mut state = self.shared.state.lock().await;
        let readiness = readiness_from_state(&state, self.shared.next_options().auto_wake_limit);
        let eligible = !readiness.moving
            && readiness.moved_out_target.is_none()
            && !readiness.pending_requests
            && !readiness.busy
            && readiness.background_commands.is_empty()
            && !readiness.subagent_running
            && (allow_subagent
                || (readiness.parent.is_none() && readiness.kind != SessionKind::Work));
        if !eligible {
            return Err(readiness);
        }
        apply_moving_locked(&mut state, true, target);
        Ok((
            readiness,
            state.journal.snapshot.last_event_seq,
            state.journal.snapshot.settings.model.clone(),
        ))
    }

    pub async fn set_moving(&self, moving: bool, target: Option<String>) {
        let mut state = self.shared.state.lock().await;
        apply_moving_locked(&mut state, moving, target);
    }

    /// Hold Core's state lock while packing the session directory on disk so no
    /// journal writes can race with reading the files.
    pub async fn with_move_pack_lock<T, F>(&self, work: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Store, &str, u64) -> Result<T, CoreError> + Send + 'static,
    {
        let state = self.shared.state.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let store = &state.journal.store;
            let id = &state.journal.snapshot.id;
            let last_seq = state.journal.snapshot.last_event_seq;
            work(store, id, last_seq)
        })
        .await
        .map_err(|_| CoreError::internal())?
    }

    /// Atomically mark this open session moved out and close it, releasing its writer lock.
    pub async fn close_for_move_out(&self, target: String) -> Result<u64, CoreError> {
        let session = self.clone();
        owned(async move {
            {
                let mut state = session.shared.state.lock().await;
                state.moving = false;
                if !matches!(
                    state.journal.snapshot.move_state.as_ref().map(|m| m.state),
                    Some(SessionMoveState::MovedOut)
                ) {
                    state
                        .journal
                        .append(vec![EventPayload::SessionMovedOut { target }])
                        .await?;
                }
            }
            let response = session.close().await?;
            Ok(response.event_seq)
        })
        .await
    }
}

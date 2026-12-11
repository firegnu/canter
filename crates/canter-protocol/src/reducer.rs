use crate::{
    ApprovalDecision, ApprovalResolution, Event, EventPayload, Item, ItemDelta, RequestKind,
    SessionSnapshot, SessionStatus, TokenUsage, TurnStatus,
};

#[derive(Debug, thiserror::Error)]
pub enum ReduceError {
    #[error("event belongs to another session")]
    WrongSession,
    #[error("expected event sequence {expected}, received {actual}")]
    Sequence { expected: u64, actual: u64 },
    #[error("event sequence exhausted")]
    SequenceExhausted,
    #[error("event refers to a missing turn")]
    MissingTurn,
    #[error("turn already exists")]
    DuplicateTurn,
    #[error("delta does not match the item or its text part index")]
    InvalidDelta,
}

/// Pure convenience wrapper. Streaming consumers should use `apply_event_mut`.
pub fn apply_event(
    snapshot: &SessionSnapshot,
    event: &Event,
) -> Result<SessionSnapshot, ReduceError> {
    let mut next = snapshot.clone();
    apply_event_mut(&mut next, event)?;
    Ok(next)
}

/// Check every fallible precondition without cloning or changing the snapshot.
/// Storage uses this before committing the event to disk.
pub fn validate_event(snapshot: &SessionSnapshot, event: &Event) -> Result<(), ReduceError> {
    if event.session_id != snapshot.id {
        return Err(ReduceError::WrongSession);
    }
    if event.seq <= snapshot.last_event_seq {
        return Ok(());
    }
    let expected = snapshot
        .last_event_seq
        .checked_add(1)
        .ok_or(ReduceError::SequenceExhausted)?;
    if event.seq != expected {
        return Err(ReduceError::Sequence {
            expected,
            actual: event.seq,
        });
    }
    match &event.payload {
        EventPayload::SessionRewound { before_turn_id, .. }
        | EventPayload::TurnRetracted {
            turn_id: before_turn_id,
        } => {
            if !snapshot.turns.iter().any(|turn| turn.id == *before_turn_id) {
                return Err(ReduceError::MissingTurn);
            }
        }
        EventPayload::TurnStarted { turn, .. } => {
            if snapshot.turns.iter().any(|existing| existing.id == turn.id) {
                return Err(ReduceError::DuplicateTurn);
            }
        }
        EventPayload::TurnCompleted { turn } => {
            if !snapshot.turns.iter().any(|existing| existing.id == turn.id) {
                return Err(ReduceError::MissingTurn);
            }
        }
        EventPayload::ItemStarted { turn_id, item }
        | EventPayload::ItemCompleted { turn_id, item }
            if item.id().is_some() =>
        {
            if !snapshot.turns.iter().any(|turn| turn.id == *turn_id) {
                return Err(ReduceError::MissingTurn);
            }
        }
        EventPayload::ItemDelta {
            turn_id,
            item_id,
            delta,
        } if !matches!(delta, ItemDelta::Unknown) => {
            let turn = snapshot
                .turns
                .iter()
                .find(|turn| turn.id == *turn_id)
                .ok_or(ReduceError::MissingTurn)?;
            if let Some(item) = turn.items.iter().find(|item| item.id() == Some(item_id)) {
                let valid = match (item, delta) {
                    (Item::AgentMessage { .. }, ItemDelta::AgentMessage { .. })
                    | (Item::CommandExecution { .. }, ItemDelta::CommandExecution { .. })
                    | (Item::ContextCompaction { .. }, ItemDelta::ContextCompaction { .. }) => true,
                    (
                        Item::Reasoning { summary, .. },
                        ItemDelta::ReasoningSummary { summary_index, .. },
                    ) => (*summary_index as usize) <= summary.len(),
                    (
                        Item::Reasoning { content, .. },
                        ItemDelta::ReasoningContent { content_index, .. },
                    ) => (*content_index as usize) <= content.len(),
                    _ => false,
                };
                if !valid {
                    return Err(ReduceError::InvalidDelta);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// In-place replay. All validation precedes mutation, so errors leave state intact.
pub fn apply_event_mut(snapshot: &mut SessionSnapshot, event: &Event) -> Result<(), ReduceError> {
    validate_event(snapshot, event)?;
    if let EventPayload::SessionSandboxUpdated { pending_enabled } = &event.payload {
        snapshot.sandbox_pending = *pending_enabled;
        return Ok(());
    }
    if let EventPayload::SessionMoving { moving, target } = &event.payload {
        if *moving {
            if !matches!(
                snapshot.move_state.as_ref().map(|state| state.state),
                Some(crate::SessionMoveState::MovedOut)
            ) {
                snapshot.move_state = Some(crate::SessionMove {
                    state: crate::SessionMoveState::Moving,
                    target: target.clone(),
                });
            }
        } else if matches!(
            snapshot.move_state.as_ref().map(|state| state.state),
            Some(crate::SessionMoveState::Moving)
        ) {
            snapshot.move_state = None;
        }
        return Ok(());
    }
    if event.seq <= snapshot.last_event_seq {
        return Ok(());
    }
    // Times come from event timestamps only. A running turn's `durationMs`
    // gains the time since the previous event (`updatedAt`) with every event,
    // so a snapshot read part way through times the rest of the turn just as
    // one replay does. A clock set back counts as no time.
    let elapsed = u64::try_from(event.timestamp.saturating_sub(snapshot.updated_at)).unwrap_or(0);
    // Turns start at the end, one at a time, so only the last can be running.
    for turn in snapshot.turns.iter_mut().rev() {
        if turn.status != TurnStatus::InProgress {
            break;
        }
        add_time(&mut turn.duration_ms, elapsed);
    }
    match &event.payload {
        EventPayload::AgentRequestOpened { forwarded } => {
            snapshot.agent_requests.retain(|old| {
                old.agent_id != forwarded.agent_id || old.request.id != forwarded.request.id
            });
            snapshot.agent_requests.push(forwarded.clone());
        }
        EventPayload::AgentRequestResolved {
            agent_id,
            request_id,
            ..
        } => {
            snapshot
                .agent_requests
                .retain(|old| &old.agent_id != agent_id || &old.request.id != request_id);
        }
        EventPayload::SessionKind { kind } => snapshot.kind = Some(*kind),
        EventPayload::SessionParent { parent } => {
            snapshot.parent = Some(parent.clone());
            snapshot.agent = Some(crate::AgentState {
                status: crate::AgentStatus::Running,
                result: None,
                stopped_by_user: false,
            });
        }
        EventPayload::SessionScheduled { schedule } => {
            snapshot.schedule = Some(schedule.clone());
        }
        EventPayload::SessionMovedOut { target } => {
            snapshot.move_state = Some(crate::SessionMove {
                state: crate::SessionMoveState::MovedOut,
                target: Some(target.clone()),
            });
        }
        EventPayload::SessionMovedIn { from } => {
            snapshot.move_state = None;
            snapshot.moved_from = Some(from.clone());
        }
        EventPayload::SessionMoveReclaimed => {
            snapshot.move_state = None;
        }
        EventPayload::TurnRetracted { turn_id } => {
            snapshot.turns.retain(|turn| turn.id != *turn_id);
        }
        EventPayload::LanguageServerUpdated { server } => {
            if let Some(old) = snapshot
                .language_servers
                .iter_mut()
                .find(|s| s.id == server.id)
            {
                *old = server.clone();
            } else {
                snapshot.language_servers.push(server.clone());
            }
        }
        EventPayload::BackgroundCommandUpdated { command } => {
            if let Some(existing) = snapshot
                .background_commands
                .iter_mut()
                .find(|entry| entry.id == command.id)
            {
                *existing = command.clone();
            } else {
                snapshot.background_commands.push(command.clone());
            }
        }
        EventPayload::SessionRewound {
            before_turn_id,
            rewind_conversation,
            record,
        } => {
            if *rewind_conversation {
                let index = snapshot
                    .turns
                    .iter()
                    .position(|turn| turn.id == *before_turn_id)
                    .expect("validated turn");
                snapshot.turns.truncate(index);
                snapshot.error = None;
            }
            snapshot.turns.push(record.clone());
        }
        EventPayload::SessionUpdated { settings } => snapshot.settings = settings.clone(),
        EventPayload::SessionGoalUpdated { goal } => snapshot.goal = goal.clone(),
        EventPayload::SessionStatus {
            status,
            close_reason,
        } => {
            snapshot.status = *status;
            snapshot.close_reason = if *status == SessionStatus::Closed {
                *close_reason
            } else {
                None
            };
        }
        EventPayload::TurnStarted { turn, input_id } => {
            let mut turn = turn.clone();
            turn.items.retain(|item| item.id().is_some());
            turn.started_at = Some(event.timestamp.div_euclid(1000));
            turn.completed_at = None;
            turn.duration_ms = Some(0);
            snapshot.turns.push(turn);
            if let Some(id) = input_id {
                snapshot.queued_inputs.retain(|input| input.id != *id);
            }
        }
        EventPayload::InputQueued { input } => {
            if !snapshot
                .queued_inputs
                .iter()
                .any(|existing| existing.id == input.id)
            {
                snapshot.queued_inputs.push(input.clone());
            }
        }
        EventPayload::InputRemoved { input_ids, .. } => {
            snapshot
                .queued_inputs
                .retain(|input| !input_ids.contains(&input.id));
        }
        EventPayload::TurnCompleted { turn } => {
            let existing = snapshot
                .turns
                .iter_mut()
                .find(|existing| existing.id == turn.id)
                .expect("validated turn");
            existing.status = turn.status;
            // Prompt hooks may defer the input until after TurnStarted.
            if existing.input.is_empty() {
                existing.input = turn.input.clone();
            }
            existing.error = turn.error.clone();
            existing.usage = turn.usage.clone();
            existing.completed_at = Some(event.timestamp.div_euclid(1000));
        }
        EventPayload::ItemStarted { turn_id, item }
        | EventPayload::ItemCompleted { turn_id, item } => {
            if let Some(id) = item.id() {
                let turn = snapshot
                    .turns
                    .iter_mut()
                    .find(|turn| turn.id == *turn_id)
                    .expect("validated turn");
                let existing = turn
                    .items
                    .iter_mut()
                    .find(|existing| existing.id() == Some(id));
                let mut item = item.clone();
                // Include the wait since the previous event (the request),
                // then keep accumulated time; an unseen start stays unknown.
                if let Item::Reasoning { duration_ms, .. } = &mut item {
                    *duration_ms = match existing.as_deref() {
                        Some(Item::Reasoning {
                            duration_ms: so_far,
                            ..
                        }) => *so_far,
                        _ if matches!(event.payload, EventPayload::ItemStarted { .. }) => {
                            Some(elapsed)
                        }
                        _ => None,
                    };
                }
                match existing {
                    Some(existing) => *existing = item,
                    None => turn.items.push(item),
                }
            }
        }
        EventPayload::ItemDelta {
            turn_id,
            item_id,
            delta,
        } => {
            if !matches!(delta, ItemDelta::Unknown) {
                let turn = snapshot
                    .turns
                    .iter_mut()
                    .find(|turn| turn.id == *turn_id)
                    .expect("validated turn");
                // A future item may have been skipped, along with its deltas.
                if let Some(item) = turn
                    .items
                    .iter_mut()
                    .find(|item| item.id() == Some(item_id))
                {
                    match (item, delta) {
                        (Item::ContextCompaction { part, .. }, ItemDelta::ContextCompaction { part: current }) => {
                            *part = Some(*current);
                        }
                        (Item::AgentMessage { text, .. }, ItemDelta::AgentMessage { delta }) => {
                            text.push_str(delta)
                        }
                        (
                            Item::CommandExecution {
                                aggregated_output, ..
                            },
                            ItemDelta::CommandExecution { delta },
                        ) => aggregated_output.push_str(delta),
                        (
                            Item::Reasoning {
                                summary,
                                duration_ms,
                                ..
                            },
                            ItemDelta::ReasoningSummary {
                                summary_index,
                                delta,
                            },
                        ) => {
                            append_part(summary, *summary_index, delta);
                            add_time(duration_ms, elapsed);
                        }
                        (
                            Item::Reasoning {
                                content,
                                duration_ms,
                                ..
                            },
                            ItemDelta::ReasoningContent {
                                content_index,
                                delta,
                            },
                        ) => {
                            append_part(content, *content_index, delta);
                            add_time(duration_ms, elapsed);
                        }
                        _ => unreachable!("validated delta"),
                    }
                }
            }
        }
        EventPayload::RequestOpened { request } => {
            if !snapshot
                .pending_requests
                .iter()
                .any(|existing| existing.id == request.id)
            {
                snapshot.pending_requests.push(request.clone());
            }
        }
        EventPayload::RequestResolved {
            request_id,
            resolution,
            ..
        } => {
            if let ApprovalResolution::Answered {
                decision: ApprovalDecision::DeclineWithFeedback,
                feedback: Some(feedback),
            } = resolution
                && let Some(request) = snapshot
                    .pending_requests
                    .iter()
                    .find(|r| r.id == *request_id)
                && let RequestKind::Approval(approval) | RequestKind::SandboxApproval(approval) =
                    &request.kind
            {
                snapshot
                    .approval_feedback
                    .insert(approval.item_id.clone(), feedback.clone());
            }
            snapshot
                .pending_requests
                .retain(|request| request.id != *request_id);
        }
        EventPayload::SessionUsage { token_usage } => {
            // The turn in progress adds up its own requests, as the server
            // does for it, so clients can show them while it runs. Its cost
            // is left out; `turn.completed` brings the server's usage.
            if let Some(turn) = snapshot
                .turns
                .iter_mut()
                .rev()
                .find(|turn| turn.status == TurnStatus::InProgress)
            {
                let mut total = turn
                    .usage
                    .as_ref()
                    .map(|usage| usage.total.clone())
                    .unwrap_or_default();
                total.add(&token_usage.last);
                turn.usage = Some(TokenUsage {
                    total,
                    cost: None,
                    ..token_usage.clone()
                });
            }
            snapshot.token_usage = Some(token_usage.clone())
        }
        EventPayload::SessionBtwUsage { token_usage } => {
            snapshot.token_usage = Some(token_usage.clone())
        }
        EventPayload::Error { error, .. } => snapshot.error = Some(error.clone()),
        EventPayload::SessionPromptSuggestion { .. }
        | EventPayload::SessionSandboxUpdated { .. }
        | EventPayload::SessionMoving { .. }
        | EventPayload::SessionPromptSuggestionsReduced
        | EventPayload::TelemetryCompaction { .. }
        | EventPayload::TelemetryToolResult { .. }
        | EventPayload::TelemetryApproval { .. }
        | EventPayload::TelemetryModelRequest { .. }
        | EventPayload::Warning { .. }
        // `agent.stopped` is applied by `update_agent`; `agent.updated` is for clients.
        | EventPayload::AgentStopped { .. }
        | EventPayload::AgentUpdated { .. }
        | EventPayload::Unknown => {}
    }
    if matches!(
        event.payload,
        EventPayload::SessionRewound { .. } | EventPayload::TurnRetracted { .. }
    ) {
        snapshot.approval_feedback.retain(|id, _| {
            snapshot
                .turns
                .iter()
                .any(|turn| turn.items.iter().any(|item| item.id() == Some(id)))
        });
    }
    if snapshot.parent.is_some() {
        update_agent(snapshot, &event.payload);
    }
    if snapshot.last_event_seq == 0 {
        snapshot.created_at = event.timestamp;
    }
    snapshot.last_event_seq = event.seq;
    snapshot.updated_at = event.timestamp;
    Ok(())
}

fn update_agent(snapshot: &mut SessionSnapshot, payload: &EventPayload) {
    use crate::{AgentState, AgentStatus, SessionCloseReason};
    let is_agent_turn = |turn: &crate::Turn| crate::is_agent_turn(&turn.client_name);
    if let EventPayload::AgentStopped { .. } = payload {
        if let Some(agent) = snapshot
            .agent
            .as_mut()
            .filter(|agent| agent.status == AgentStatus::Interrupted)
        {
            agent.stopped_by_user = true;
        }
        return;
    }
    if matches!(payload, EventPayload::TurnStarted { turn, .. } | EventPayload::TurnCompleted { turn } if !is_agent_turn(turn))
    {
        return;
    }
    let status = match payload {
        EventPayload::TurnStarted { .. } => AgentStatus::Running,
        EventPayload::TurnCompleted { .. }
        | EventPayload::TurnRetracted { .. }
        | EventPayload::SessionRewound { .. } => match snapshot
            .turns
            .iter()
            .rev()
            .find(|turn| is_agent_turn(turn))
            .map(|turn| turn.status)
        {
            Some(TurnStatus::InProgress) => AgentStatus::Running,
            Some(TurnStatus::Completed) => AgentStatus::Completed,
            Some(TurnStatus::Failed) => AgentStatus::Failed,
            _ => AgentStatus::Interrupted,
        },
        EventPayload::SessionStatus {
            status: SessionStatus::Closed,
            close_reason: Some(SessionCloseReason::ClientRequest),
        } => AgentStatus::Closed,
        EventPayload::SessionStatus {
            status: SessionStatus::Closed,
            close_reason: Some(SessionCloseReason::ServerShutdown),
        } if snapshot
            .agent
            .as_ref()
            .is_some_and(|agent| agent.status == AgentStatus::Running) =>
        {
            AgentStatus::Interrupted
        }
        _ => return,
    };
    let result = if status == AgentStatus::Closed {
        snapshot
            .agent
            .as_ref()
            .and_then(|agent| agent.result.clone())
    } else {
        (status == AgentStatus::Completed)
            .then(|| {
                snapshot
                    .turns
                    .iter()
                    .rev()
                    .find(|turn| is_agent_turn(turn))
                    .and_then(|turn| {
                        turn.items.iter().rev().find_map(|item| match item {
                            Item::AgentMessage {
                                text,
                                status: None | Some(crate::ItemStatus::Completed),
                                ..
                            } => Some(text.clone()),
                            _ => None,
                        })
                    })
            })
            .flatten()
    };
    // "Stopped by you" lasts while the stopped turn is the latest.
    let stopped_by_user = status == AgentStatus::Interrupted
        && snapshot
            .agent
            .as_ref()
            .is_some_and(|agent| agent.stopped_by_user);
    snapshot.agent = Some(AgentState {
        status,
        result,
        stopped_by_user,
    });
}

/// Adds to a known time; an unknown one stays unknown.
fn add_time(duration_ms: &mut Option<u64>, elapsed: u64) {
    if let Some(duration) = duration_ms {
        *duration = duration.saturating_add(elapsed);
    }
}

fn append_part(parts: &mut Vec<String>, index: u32, delta: &str) {
    let index = index as usize;
    if index == parts.len() {
        parts.push(delta.to_owned());
    } else {
        parts[index].push_str(delta);
    }
}

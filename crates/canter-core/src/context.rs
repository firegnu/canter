use crate::{
    CoreError,
    prompt::{self, Segment, SegmentKind},
};
use canter_model::{AssistantContent, Message, ToolDefinition};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Read, path::PathBuf};

const MAX_INSTRUCTION_BYTES: u64 = 64 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum HistoryEntry {
    AgentRole {
        role: crate::roles::Snapshot,
    },
    TurnBoundary {
        turn_id: String,
    },
    FileCheckpoint {
        checkpoint: crate::rewind::FileChange,
    },
    FileAborted {
        id: String,
    },
    Rewind {
        rewind: Box<crate::rewind::Rewind>,
    },
    Retract {
        turn_id: String,
        event_seq: u64,
    },
    Context {
        messages: Vec<Message>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        segments: Option<Vec<Segment>>,
    },
    Message {
        message: Message,
        #[serde(default)]
        user_input: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skill_input: Option<crate::skill_invocation::Invocation>,
    },
    /// Durable attachments waiting for every tool result in the batch.
    ToolImages {
        content: Vec<canter_model::UserContent>,
    },
    /// A hidden mode notice is queued until the current tool batch is complete.
    PlanModeNotice {
        message: Message,
    },
    ForkNotice {
        message: Message,
    },
    MoveBoundary,
    MoveNotice {
        message: Message,
    },
    SkillNotice {
        message: Message,
    },
    RestoredFileNotice {
        message: Message,
    },
    GoalNotice {
        message: Message,
    },
    DirectoriesNotice {
        message: Message,
    },
    BackgroundNotice {
        message: Message,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command_id: Option<u64>,
        #[serde(default)]
        visible: bool,
        /// P2-179: the sub-agent a result card is for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<canter_protocol::CollabAgent>,
    },
    AgentResultDelivered {
        notice_id: String,
        withdrawn: bool,
    },
    DiagnosticsNotice {
        message: Message,
    },
    HookContext {
        event: String,
        text: String,
    },
    ContextBudgetNotice {
        message: Message,
        threshold: u8,
    },
    CompactionRequest {
        messages: Vec<Message>,
    },
    ReplayRejected {
        scopes: Vec<String>,
    },
    Compaction {
        summary: String,
        messages: Vec<Message>,
        #[serde(default)]
        user_messages: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        user_inputs: Vec<Message>,
    },
    #[serde(other, skip_serializing)]
    Unknown,
}

pub(crate) fn known(message: Message) -> Option<Message> {
    match message {
        Message::Unknown => None,
        Message::Assistant {
            mut content,
            replay,
        } => {
            content.retain(|part| !matches!(part, AssistantContent::Unknown));
            let replay = replay.filter(|replay| !matches!(replay, canter_model::Replay::Unknown));
            if content.is_empty() && replay.is_none() {
                None
            } else {
                Some(Message::Assistant { content, replay })
            }
        }
        message => Some(message),
    }
}

pub(crate) struct Restored {
    pub acknowledged_agent_results: std::collections::HashSet<String>,
    pub context_budget_notices: BTreeMap<usize, u8>,
    pub restored_file_notices: std::collections::BTreeSet<usize>,
    pub diagnostic_notices: std::collections::BTreeSet<usize>,
    pub hook_contexts: std::collections::BTreeSet<usize>,
    pub retracted_session_start: std::collections::VecDeque<String>,
    pub invoked_skills: Vec<crate::skill_invocation::Invocation>,
    pub background_cards: BTreeMap<String, canter_protocol::Item>,
    pub prefix: Vec<Message>,
    pub segments: Option<Vec<Segment>>,
    pub history: Vec<Message>,
    pub rejected_replays: std::collections::HashSet<String>,
    pub users: Vec<Message>,
    pub summary_index: Option<usize>,
    pub plan_mode_notices: Vec<Message>,
    pub tool_images: Vec<canter_model::UserContent>,
}

pub(crate) fn restore(
    entries: Vec<HistoryEntry>,
    rewind: &mut crate::rewind::Checkpoints,
) -> Restored {
    let acknowledged_agent_results = entries
        .iter()
        .filter_map(|entry| match entry {
            HistoryEntry::AgentResultDelivered { notice_id, .. } => Some(notice_id.clone()),
            _ => None,
        })
        .collect();
    // Omit withdrawn notices during replay so all message indices and rewind
    // boundaries are rebuilt from the same history as the live session.
    let withdrawn: std::collections::HashSet<_> = entries
        .iter()
        .filter_map(|entry| match entry {
            HistoryEntry::AgentResultDelivered {
                notice_id,
                withdrawn: true,
            } => Some(notice_id.clone()),
            _ => None,
        })
        .collect();
    let mut prefix = Vec::new();
    let mut invoked_skills = Vec::new();
    let mut segments = None;
    let mut history = Vec::new();
    let mut users = Vec::new();
    let mut summary_index = None;
    let mut plan_mode_notices = Vec::new();
    let mut tool_images = Vec::new();
    let mut background_cards = BTreeMap::new();
    let mut diagnostic_notices = std::collections::BTreeSet::new();
    let mut hook_contexts = std::collections::BTreeSet::new();
    let mut retracted_session_start = std::collections::VecDeque::new();
    let mut restored_file_notices = std::collections::BTreeSet::new();
    let mut context_budget_notices = BTreeMap::new();
    let mut rejected_replays = std::collections::HashSet::new();
    for entry in entries {
        match entry {
            HistoryEntry::HookContext { event, text } => {
                // The retry is a normal HookContext in its new turn, acknowledging
                // the pending copy reconstructed from the earlier Retract.
                if event == "SessionStart" && retracted_session_start.front() == Some(&text) {
                    retracted_session_start.pop_front();
                }
                hook_contexts.insert(history.len());
                history.push(crate::hooks::context_message(&event, &text));
            }
            HistoryEntry::ContextBudgetNotice { message, threshold } => {
                context_budget_notices.insert(history.len(), threshold);
                history.push(message);
            }
            HistoryEntry::RestoredFileNotice { message } => {
                restored_file_notices.insert(history.len());
                history.push(message);
            }
            HistoryEntry::DiagnosticsNotice { message } => {
                diagnostic_notices.insert(history.len());
                history.push(message);
            }
            HistoryEntry::ToolImages { content } => tool_images.extend(content),
            HistoryEntry::PlanModeNotice { message }
            | HistoryEntry::ForkNotice { message }
            | HistoryEntry::MoveNotice { message }
            | HistoryEntry::SkillNotice { message }
            | HistoryEntry::GoalNotice { message }
            | HistoryEntry::DirectoriesNotice { message } => plan_mode_notices.push(message),
            HistoryEntry::MoveBoundary => rewind.move_boundary(),
            HistoryEntry::BackgroundNotice {
                message,
                event_id,
                command_id,
                visible,
                agent,
            } => {
                if event_id
                    .as_deref()
                    .or_else(|| crate::background::event_id(&message))
                    .is_some_and(|id| withdrawn.contains(id))
                {
                    continue;
                }
                if visible && let (Some(id), Message::User { text }) = (event_id, &message) {
                    background_cards.insert(
                        id.clone(),
                        canter_protocol::Item::BackgroundEvent {
                            id,
                            command_id,
                            text: crate::background::notice_text(text).into(),
                            agent,
                        },
                    );
                }
                plan_mode_notices.push(message);
            }
            HistoryEntry::TurnBoundary { turn_id } => {
                rewind.boundary(turn_id, history.len(), users.len(), invoked_skills.len())
            }
            HistoryEntry::Rewind { rewind: entry } => {
                if let Some((messages, user_count, skills)) = rewind.apply(&entry) {
                    tool_images.clear();
                    history.truncate(messages);
                    diagnostic_notices.retain(|index| *index < messages);
                    hook_contexts.retain(|index| *index < messages);
                    restored_file_notices.retain(|index| *index < messages);
                    context_budget_notices.retain(|index, _| *index < messages);
                    users.truncate(user_count);
                    invoked_skills.truncate(skills);
                }
            }
            HistoryEntry::Retract { turn_id, .. } => {
                if let Some((messages, user_count, skills)) = rewind.retract(&turn_id) {
                    retracted_session_start.extend(crate::hooks::retracted_start_contexts(
                        &history,
                        &hook_contexts,
                        messages,
                    ));
                    tool_images.clear();
                    history.truncate(messages);
                    diagnostic_notices.retain(|index| *index < messages);
                    hook_contexts.retain(|index| *index < messages);
                    restored_file_notices.retain(|index| *index < messages);
                    context_budget_notices.retain(|index, _| *index < messages);
                    users.truncate(user_count);
                    invoked_skills.truncate(skills);
                }
            }
            HistoryEntry::FileCheckpoint { checkpoint } => rewind.record_file(checkpoint),
            HistoryEntry::FileAborted { id } => rewind.abort(&id),
            HistoryEntry::Context {
                messages,
                segments: saved,
            } => {
                prefix = messages;
                segments = saved;
            }
            HistoryEntry::Message {
                message,
                user_input,
                skill_input,
            } => {
                if user_input && matches!(message, Message::User { .. } | Message::UserParts { .. })
                {
                    users.push(
                        skill_input
                            .as_ref()
                            .map_or_else(|| message.clone(), |input| input.user_message.clone()),
                    );
                }
                invoked_skills.extend(skill_input);
                history.extend(known(message));
            }
            HistoryEntry::Compaction {
                messages,
                user_messages,
                user_inputs,
                ..
            } => {
                rewind.clear_boundaries();
                tool_images.clear();
                history = messages.into_iter().filter_map(known).collect();
                diagnostic_notices.clear();
                hook_contexts.clear();
                restored_file_notices.clear();
                context_budget_notices.clear();
                summary_index = history.len().checked_sub(1);
                users = if user_inputs.is_empty() {
                    user_messages
                        .into_iter()
                        .map(|text| Message::User { text })
                        .collect()
                } else {
                    user_inputs.into_iter().filter_map(known).collect()
                };
            }
            HistoryEntry::CompactionRequest { .. } => {}
            HistoryEntry::ReplayRejected { scopes } => rejected_replays.extend(scopes),
            HistoryEntry::AgentResultDelivered { .. } => {}
            HistoryEntry::Unknown | HistoryEntry::AgentRole { .. } => {}
        }
        flush_tool_images(&mut history, &mut users, &mut tool_images);
        flush_plan_mode_notices(&mut history, &mut plan_mode_notices);
    }
    for message in &mut history {
        if let Message::Assistant { replay, .. } = message
            && replay.as_ref().is_some_and(|replay| {
                replay
                    .scope()
                    .is_some_and(|scope| rejected_replays.contains(scope))
            })
        {
            discard_replay(message);
        }
    }
    Restored {
        acknowledged_agent_results,
        context_budget_notices,
        restored_file_notices,
        diagnostic_notices,
        hook_contexts,
        retracted_session_start,
        invoked_skills,
        background_cards,
        prefix,
        segments,
        history,
        rejected_replays,
        users,
        summary_index,
        plan_mode_notices,
        tool_images,
    }
}

/// Drop rejected output only from the request view. Remove the summary while
/// its origin is still known, so a later Chat Completions turn cannot reuse it.
pub(crate) fn discard_replay(message: &mut Message) {
    if let Message::Assistant { content, replay } = message {
        if matches!(replay, Some(canter_model::Replay::Responses { .. })) {
            content.retain(|part| !matches!(part, AssistantContent::Reasoning { .. }));
        }
        *replay = None;
    }
}

pub(crate) fn flush_tool_images(
    history: &mut Vec<Message>,
    retained: &mut Vec<Message>,
    pending: &mut Vec<canter_model::UserContent>,
) {
    if pending.is_empty() {
        return;
    }
    // Use the same batch boundary as other deferred notices, but put attachments first.
    let mut messages = vec![Message::ToolImages {
        content: pending.clone(),
    }];
    flush_plan_mode_notices(history, &mut messages);
    if messages.is_empty() {
        retained.push(Message::ToolImages {
            content: std::mem::take(pending),
        });
    }
}

/// Never separate an assistant's tool calls from their results. The notice record
/// itself is durable; replay applies this same rule without rewriting old entries.
pub(crate) fn flush_plan_mode_notices(history: &mut Vec<Message>, notices: &mut Vec<Message>) {
    if notices.is_empty() {
        return;
    }
    if let Some(index) = history.iter().rposition(|message| matches!(message, Message::Assistant { .. }))
        && let Message::Assistant { content, .. } = &history[index]
        && content.iter().any(|part| match part {
            AssistantContent::ToolCall(call) => !history[index + 1..].iter().any(|message| matches!(message, Message::ToolResult { tool_call_id, .. } if tool_call_id == &call.id)),
            _ => false,
        })
    {
        return;
    }
    history.append(notices);
}

pub(crate) fn estimate(text: &str) -> u64 {
    (text.len() as u64).div_ceil(3)
}

pub(crate) fn request_tokens(request: &canter_model::Request) -> u64 {
    measure_request(request).total()
}

/// Move the already-owned request; no telemetry-only copy of long histories.
pub(crate) async fn measure(
    request: canter_model::Request,
) -> Result<(canter_model::Request, canter_protocol::ContextEstimate), CoreError> {
    tokio::task::spawn_blocking(move || {
        let estimate = measure_request(&request);
        (request, estimate)
    })
    .await
    .map_err(|_| CoreError::internal())
}

pub(crate) fn measure_request(request: &canter_model::Request) -> canter_protocol::ContextEstimate {
    // Byte heuristic including role/JSON/tool-definition overhead.
    // Provider-reported input usage, when available, is also used by the loop.
    let mut result = canter_protocol::ContextEstimate {
        estimated: true,
        tool_definition_tokens: estimate(
            &serde_json::to_string(&request.tools).expect("tool definitions"),
        ),
        ..Default::default()
    };
    for message in &request.messages {
        let target = match message {
            Message::System { .. } => &mut result.system_tokens,
            Message::ToolResult { .. } | Message::ToolImages { .. } => {
                &mut result.tool_result_tokens
            }
            _ => &mut result.conversation_tokens,
        };
        *target += message_tokens(message);
    }
    result
}

pub(crate) fn message_tokens(message: &Message) -> u64 {
    if let Message::Assistant {
        content,
        replay: Some(_),
    } = message
    {
        // P2-204 estimates the ordinary view; encrypted replay is not token text.
        return message_tokens(&Message::Assistant {
            content: content.clone(),
            replay: None,
        });
    }
    if let Message::UserParts { content } | Message::ToolImages { content } = message {
        return 8 + content
            .iter()
            .map(|part| match part {
                canter_model::UserContent::Image { .. } => 1024,
                canter_model::UserContent::Text { .. } => {
                    estimate(&serde_json::to_string(part).expect("text part"))
                }
            })
            .sum::<u64>();
    }
    estimate(&serde_json::to_string(message).expect("known message")) + 8
}

/// The global AGENTS.md lives in canter's own directory: `CANTER_HOME`, or else
/// `~/.canter`, from the session environment; only an absolute path.
pub(crate) fn canter_home(environment: &BTreeMap<String, String>) -> Option<PathBuf> {
    let dir = match environment.get("CANTER_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(environment.get("HOME")?).join(".canter"),
    };
    dir.is_absolute().then_some(dir)
}

pub(crate) async fn prefix(
    cwd: String,
    home: Option<PathBuf>,
    canter_home: Option<PathBuf>,
    work_skills: Option<PathBuf>,
    tools: Vec<ToolDefinition>,
    scratch: Option<(PathBuf, bool)>,
) -> Result<(Vec<Segment>, Vec<String>, Vec<canter_protocol::Skill>), CoreError> {
    tokio::task::spawn_blocking(move || {
        let cwd = PathBuf::from(cwd);
        let home = home.map(|home| cwd.join(home));
        let git_root = cwd.ancestors().find(|path| path.join(".git").exists());
        let root = git_root.unwrap_or(&cwd);
        let mut paths: Vec<_> = cwd
            .ancestors()
            .take_while(|path| path.starts_with(root))
            .collect();
        paths.reverse();
        let opened = chrono::Local::now().fixed_offset();
        let mut segments = vec![Segment {
            kind: SegmentKind::Core,
            path: None,
            text: if work_skills.is_some() {
                prompt::WORK.trim_end().into()
            } else {
                prompt::core(&tools)
            },
        }];
        let mut warnings = Vec::new();
        let global = canter_home
            .filter(|_| work_skills.is_none())
            .map(|dir| ("Global", dir.join("AGENTS.md")));
        // A layer with an AGENTS.md keeps the two files from repeating; Claude
        // Code's @path imports are leftovers of a foreign syntax, so CLAUDE.md
        // content enters the prompt unchanged.
        let project = paths.into_iter().map(|dir| {
            let agents = dir.join("AGENTS.md");
            let path = if agents.exists() {
                agents
            } else {
                dir.join("CLAUDE.md")
            };
            ("Project", path)
        });
        for (scope, path) in global.into_iter().chain(project) {
            let instructions = (|| -> std::io::Result<String> {
                let mut bytes = Vec::new();
                std::fs::File::open(&path)?
                    .take(MAX_INSTRUCTION_BYTES + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_INSTRUCTION_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "exceeds the 64 KiB file limit",
                    ));
                }
                String::from_utf8(bytes).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "not valid UTF-8")
                })
            })();
            match instructions {
                Ok(instructions) if !instructions.trim().is_empty() => {
                    segments.push(Segment {
                        kind: if scope == "Global" {
                            SegmentKind::GlobalInstructions
                        } else {
                            SegmentKind::ProjectInstructions
                        },
                        path: Some(path.to_string_lossy().into_owned()),
                        text: instructions,
                    });
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => warnings.push(format!(
                    "Skipped {} instructions {}: {error}",
                    scope.to_ascii_lowercase(),
                    path.display()
                )),
            }
        }
        let skill_root = if work_skills.is_some() { &cwd } else { root };
        let skills = crate::skills::discover(work_skills, home, skill_root, &mut warnings);
        let mut skill_text = String::new();
        crate::skills::append_prompt(&mut skill_text, &skills);
        segments.push(Segment {
            kind: SegmentKind::Skills,
            path: None,
            text: skill_text,
        });
        segments.push(Segment {
            kind: SegmentKind::Environment,
            path: None,
            text: prompt::environment(
                &cwd,
                git_root,
                std::env::consts::OS,
                std::env::consts::ARCH,
                opened,
                scratch
                    .as_ref()
                    .map(|(path, sandbox)| (path.as_path(), *sandbox)),
            ),
        });
        (
            prompt::ordered(&segments).cloned().collect(),
            warnings,
            skills,
        )
    })
    .await
    .map_err(|_| CoreError::internal())
}

pub(crate) fn request(
    state: &crate::session::State,
    max_output_tokens: u32,
) -> canter_model::Request {
    use canter_model::{Request, RequestOptions};
    let effort = match state.journal.snapshot.settings.reasoning_effort {
        canter_protocol::ReasoningEffort::Unknown => canter_protocol::ReasoningEffort::High,
        effort => effort,
    };
    Request {
        session_id: Some(state.journal.snapshot.id.clone()),
        model: state.journal.snapshot.settings.model.clone(),
        messages: state.prefix.iter().chain(&state.history).cloned().collect(),
        tools: state.tool_definitions.clone(),
        custom_tools: state
            .tool_definitions
            .iter()
            .filter(|tool| tool.name == canter_tools::Tool::ApplyPatch.name())
            .map(|tool| (tool.name.clone(), canter_tools::apply_patch::GRAMMAR.into()))
            .collect(),
        options: RequestOptions {
            max_retries: None,
            thinking: Some(effort != canter_protocol::ReasoningEffort::None),
            reasoning_effort: Some(effort.as_str().to_owned()),
            max_output_tokens: Some(max_output_tokens),
        },
    }
}

impl crate::Session {
    pub async fn context(&self) -> canter_protocol::ContextResponse {
        use canter_model::UserContent;
        use canter_protocol::{ContextMessages, ContextResponse};
        let state = self.shared.state.lock().await;
        let request = request(&state, self.shared.runtime().options.max_output_tokens);
        let mut messages = ContextMessages::default();
        let mut compaction_tokens = None;
        for (index, message) in state.history.iter().enumerate() {
            let tokens = message_tokens(message);
            if state.summary_index == Some(index) {
                compaction_tokens = Some(tokens);
                continue;
            }
            messages.count += 1;
            messages.tokens += tokens;
            match message {
                Message::User { .. } => messages.user += tokens,
                Message::UserParts { content } | Message::ToolImages { content } => {
                    let images = content
                        .iter()
                        .filter(|part| matches!(part, UserContent::Image { .. }))
                        .count() as u64
                        * 1024;
                    messages.images += images;
                    if matches!(message, Message::ToolImages { .. }) {
                        messages.tool_results += tokens - images;
                    } else {
                        messages.user += tokens - images;
                    }
                }
                Message::ToolResult { .. } => messages.tool_results += tokens,
                _ => messages.assistant += tokens,
            }
        }
        let estimated_tokens = request_tokens(&request);
        ContextResponse {
            prefix: state.prefix_sections.clone(),
            skill_count: state
                .skills
                .iter()
                .filter(|skill| skill.model_invocation)
                .count(),
            tool_count: request.tools.len(),
            tool_tokens: estimate(
                &serde_json::to_string(&request.tools).expect("tool definitions"),
            ),
            compaction_tokens,
            messages,
            estimated_tokens,
            free_tokens: self
                .shared
                .runtime()
                .limits
                .context_window
                .saturating_sub(estimated_tokens),
            model_context_window: self.shared.runtime().limits.context_window,
            context_tokens: state
                .journal
                .snapshot
                .token_usage
                .as_ref()
                .filter(|usage| usage.model_context_window.is_some())
                .map(|usage| usage.context_tokens),
            auto_compact_tokens: Some(crate::compaction::input_limit(&self.shared)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canter_model::{FinishReason, Model, ModelEvent, ModelStream, Request};
    use canter_protocol::{
        InputMode, PermissionMode, ReasoningEffort, SessionInputParams, SessionSettings, UserInput,
    };
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    struct Reply;
    impl Model for Reply {
        fn stream(&self, _: Request, _: CancellationToken) -> ModelStream<'_> {
            Box::pin(futures_util::stream::iter([
                Ok(ModelEvent::TextDelta {
                    item_id: "text".into(),
                    delta: "saved summary".into(),
                }),
                Ok(ModelEvent::Finished(FinishReason::Stop)),
            ]))
        }
    }

    #[tokio::test]
    async fn project_layers_fall_back_to_claude_md_without_agents_md() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let cwd = repo.join("sub");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(repo.join("CLAUDE.md"), "claude root").unwrap();
        let instructions = || async {
            super::prefix(
                cwd.to_string_lossy().into_owned(),
                None,
                None,
                None,
                Vec::new(),
                None,
            )
            .await
            .unwrap()
            .0
        };
        let segments = instructions().await;
        let project: Vec<(&str, &str)> = segments
            .iter()
            .filter(|segment| matches!(segment.kind, SegmentKind::ProjectInstructions))
            .map(|segment| {
                (
                    std::path::Path::new(segment.path.as_deref().unwrap())
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap(),
                    segment.text.trim(),
                )
            })
            .collect();
        assert_eq!(project, [("CLAUDE.md", "claude root")]);
    }

    #[tokio::test]
    async fn a_layer_with_agents_md_skips_its_claude_md() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let cwd = repo.join("sub");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "agents root").unwrap();
        std::fs::write(repo.join("CLAUDE.md"), "claude root").unwrap();
        let segments = super::prefix(
            cwd.to_string_lossy().into_owned(),
            None,
            None,
            None,
            Vec::new(),
            None,
        )
        .await
        .unwrap()
        .0;
        assert_eq!(
            segments
                .iter()
                .filter(|segment| matches!(segment.kind, SegmentKind::ProjectInstructions))
                .map(|segment| segment.path.as_deref().unwrap())
                .collect::<Vec<_>>(),
            [repo.join("AGENTS.md").to_string_lossy().into_owned()]
        );
    }

    #[tokio::test]
    async fn layers_keep_order_when_one_has_claude_and_another_agents() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let cwd = repo.join("sub");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "agents root").unwrap();
        std::fs::write(cwd.join("CLAUDE.md"), "claude sub").unwrap();
        let segments = super::prefix(
            cwd.to_string_lossy().into_owned(),
            None,
            None,
            None,
            Vec::new(),
            None,
        )
        .await
        .unwrap()
        .0;
        assert_eq!(
            segments
                .iter()
                .filter(|segment| matches!(segment.kind, SegmentKind::ProjectInstructions))
                .map(|segment| (
                    std::path::Path::new(segment.path.as_deref().unwrap())
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap(),
                    segment.text.as_str(),
                ))
                .collect::<Vec<_>>(),
            [("AGENTS.md", "agents root"), ("CLAUDE.md", "claude sub")]
        );
    }

    #[tokio::test]
    async fn global_instructions_never_read_claude_md() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("canter");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("AGENTS.md"), "global agents").unwrap();
        std::fs::write(home.join("CLAUDE.md"), "global claude").unwrap();
        let segments = super::prefix(
            temp.path().to_string_lossy().into_owned(),
            None,
            Some(home),
            None,
            Vec::new(),
            None,
        )
        .await
        .unwrap()
        .0;
        let global: Vec<&str> = segments
            .iter()
            .filter(|segment| matches!(segment.kind, SegmentKind::GlobalInstructions))
            .map(|segment| segment.path.as_deref().unwrap())
            .collect();
        assert_eq!(global.len(), 1);
        assert!(global[0].ends_with("AGENTS.md"), "{}", global[0]);
        assert!(
            !segments
                .iter()
                .any(|segment| segment.text == "global claude"),
            "read the global CLAUDE.md"
        );
    }

    #[tokio::test]
    async fn report_uses_existing_estimators_and_preserves_the_request_after_compaction() {
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("image.png");
        std::fs::write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
        let (session, _) = crate::Session::create(
            Arc::new(canter_store::Store::new(temp.path().join("state")).unwrap()),
            "context".into(),
            SessionSettings {
                tags: Default::default(),
                additional_directories: Vec::new(),
                plan_mode: false,
                pre_plan_approval_policy: None,
                plan_enabled: None,
                sandbox_enabled: None,
                restricted_mode: None,
                cwd: temp.path().to_string_lossy().into_owned(),
                name: None,
                model: "deepseek-flash".into(),
                reasoning_effort: ReasoningEffort::High,
                approval_policy: PermissionMode::AllowAll,
            },
            crate::RuntimeContext {
                environment: [("HOME".into(), temp.path().to_string_lossy().into_owned())].into(),
                ..Default::default()
            },
            Arc::new(Reply),
            crate::CoreOptions::default(),
        )
        .await
        .unwrap();
        let mut events = session.subscribe(0).await.unwrap();
        session
            .input(SessionInputParams {
                from_suggestion: false,
                non_interactive: false,
                approval_policy: None,
                review: None,
                input: vec![
                    UserInput::Text {
                        text: "inspect image".into(),
                    },
                    UserInput::LocalImage {
                        path: image.to_string_lossy().into_owned(),
                        name: None,
                    },
                ],
                mode: InputMode::Queue,
                client_name: "test".into(),
            })
            .await
            .unwrap();
        for compact in [false, true] {
            if compact {
                session.compact().await.unwrap();
            }
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while let Some(event) = events.recv().await.unwrap() {
                    if matches!(
                        event.payload,
                        canter_protocol::EventPayload::SessionStatus {
                            status: canter_protocol::SessionStatus::Idle,
                            ..
                        }
                    ) && session.shared.state.lock().await.active.is_none()
                    {
                        break;
                    }
                }
            })
            .await
            .unwrap();
            let before = {
                let state = session.shared.state.lock().await;
                request(&state, session.shared.runtime().options.max_output_tokens)
            };
            let snapshot = session.snapshot().await;
            let report = session.context().await;
            let after = {
                let state = session.shared.state.lock().await;
                request(&state, session.shared.runtime().options.max_output_tokens)
            };
            assert_eq!(before, after);
            assert_eq!(snapshot, session.snapshot().await);
            assert_eq!(report.estimated_tokens, request_tokens(&before));
            assert_eq!(
                report.tool_tokens,
                estimate(&serde_json::to_string(&before.tools).unwrap())
            );
            assert_eq!(report.messages.images, if compact { 0 } else { 1024 });
            assert_eq!(report.compaction_tokens.is_some(), compact);
            assert_eq!(
                report.estimated_tokens,
                report.prefix.iter().map(|part| part.tokens).sum::<u64>()
                    + report.tool_tokens
                    + report.compaction_tokens.unwrap_or(0)
                    + report.messages.tokens
            );
            let state = session.shared.state.lock().await;
            for (index, message) in state.history.iter().enumerate() {
                if state.summary_index == Some(index) {
                    assert_eq!(report.compaction_tokens, Some(message_tokens(message)));
                }
            }
        }
    }
}

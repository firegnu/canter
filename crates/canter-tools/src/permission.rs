use crate::{Action, PreparedCall, Risk, Tool};
use canter_protocol::{ApprovalDecision, ApprovalRequest, PermissionMode};
use std::collections::HashSet;

#[derive(Debug, PartialEq)]
pub enum PermissionCheck<'a> {
    Execute(ExecutionPermit<'a>),
    Ask(ApprovalRequest),
    Forbidden {
        reason: String,
    },
    Deny {
        cancel_turn: bool,
        feedback: Option<String>,
    },
}

/// An unforgeable, single-use permission for this exact prepared call.
pub struct ExecutionPermit<'a> {
    call: &'a PreparedCall,
}

impl<'a> ExecutionPermit<'a> {
    pub(crate) fn into_call(self) -> &'a PreparedCall {
        self.call
    }
}
impl std::fmt::Debug for ExecutionPermit<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionPermit").finish_non_exhaustive()
    }
}
impl PartialEq for ExecutionPermit<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.call, other.call)
    }
}

/// Own one gate per session. Grants are in-memory only and must not be restored from disk.
#[derive(Default)]
pub struct PermissionGate {
    grants: HashSet<String>,
    shell_grants: Vec<Vec<String>>,
    rules_file: Option<std::path::PathBuf>,
    rules_warning: std::sync::Mutex<(bool, Option<String>)>,
    file_rules_warning: std::sync::Mutex<(bool, Option<String>)>,
    additional_directories: Vec<std::path::PathBuf>,
}

impl PermissionGate {
    /// Call only after validating the answer against the pending proposal.
    pub fn save_rules(&self, prefixes: &[Vec<String>]) -> std::io::Result<std::path::PathBuf> {
        let path = self
            .rules_file
            .as_ref()
            .ok_or_else(|| std::io::Error::other("command rules are not configured"))?;
        crate::rules::append(path, prefixes)?;
        Ok(path.clone())
    }
    pub fn take_rules_warning(&self) -> Option<String> {
        self.rules_warning
            .lock()
            .unwrap()
            .1
            .take()
            .or_else(|| self.file_rules_warning.lock().unwrap().1.take())
    }

    fn read_rules<T>(
        &self,
        file_tools: bool,
        check: impl FnOnce(crate::rules::Rules) -> std::io::Result<T>,
    ) -> Result<T, ()> {
        let result = self
            .rules_file
            .as_deref()
            .map(|path| {
                if file_tools {
                    crate::rules::Rules::read_for_file_tools(path)
                } else {
                    crate::rules::Rules::read(path)
                }
            })
            .transpose()
            .and_then(|rules| check(rules.unwrap_or_default()));
        let mut warning = if file_tools {
            &self.file_rules_warning
        } else {
            &self.rules_warning
        }
        .lock()
        .unwrap();
        match result {
            Ok(rules) => {
                warning.0 = false;
                Ok(rules)
            }
            Err(error) => {
                if !warning.0 {
                    let fallback = if file_tools {
                        "File tools require one-time approval in asking modes and are blocked in Allow all until the rules can be evaluated."
                    } else {
                        "Model shell commands require one-time approval until the file is fixed."
                    };
                    warning.1 = Some(format!(
                        "Could not read or evaluate rules at {}: {error}. {fallback}",
                        self.rules_file.as_ref().unwrap().display()
                    ));
                    warning.0 = true;
                }
                Err(())
            }
        }
    }

    fn ask<'a>(&self, call: &'a PreparedCall, session: bool) -> PermissionCheck<'a> {
        let mut decisions = vec![ApprovalDecision::Accept];
        if session {
            decisions.push(ApprovalDecision::AcceptForSession);
        }
        decisions.extend([
            ApprovalDecision::Decline,
            ApprovalDecision::DeclineWithFeedback,
            ApprovalDecision::Cancel,
        ]);
        PermissionCheck::Ask(ApprovalRequest {
            proposed_execpolicy_amendment: None,
            session_prefixes: None,
            review_reason: None,
            item_id: call.id.clone(),
            tool: match &call.action {
                Action::Mcp(tool) => tool.name.clone(),
                _ => call.tool.name().into(),
            },
            arguments: call.arguments.clone(),
            available_decisions: decisions,
        })
    }
    /// The server's global rules file; never inferred from a model's arguments.
    pub fn with_rules_file(mut self, path: std::path::PathBuf) -> Self {
        self.rules_file = Some(path);
        self
    }
    /// Canonical roots from the session settings; changing roots keeps existing grants.
    pub fn set_additional_directories(&mut self, directories: &[String]) {
        self.additional_directories = directories.iter().map(Into::into).collect();
    }

    fn outside_directories(&self, call: &PreparedCall) -> bool {
        if !matches!(call.tool, Tool::Write | Tool::Edit | Tool::ApplyPatch)
            || self.scratch_write(call)
            || self.memory_write(call)
        {
            return false;
        }
        let paths = call.prepared_paths();
        if paths.is_empty() {
            return true;
        }
        let cwd = call.executor.cwd().canonicalize().ok();
        paths.into_iter().any(|(_, path)| {
            !cwd.as_ref().is_some_and(|cwd| path.starts_with(cwd))
                && !self
                    .additional_directories
                    .iter()
                    .any(|root| path.starts_with(root))
        })
    }

    fn scratch_write(&self, call: &PreparedCall) -> bool {
        if !call.executor.sandbox_enabled()
            || !matches!(call.tool, Tool::Write | Tool::Edit | Tool::ApplyPatch)
        {
            return false;
        }
        let paths = call.prepared_paths();
        call.executor
            .scratch_directory()
            .and_then(|scratch| scratch.resolved_path())
            .is_some_and(|root| {
                !paths.is_empty() && paths.into_iter().all(|(_, path)| path.starts_with(&root))
            })
    }

    fn memory_write(&self, call: &PreparedCall) -> bool {
        if !matches!(call.tool, Tool::Write | Tool::Edit | Tool::ApplyPatch) {
            return false;
        }
        let paths = call.prepared_paths();
        call.executor
            .memory()
            .and_then(|memory| memory.roots().ok().flatten())
            .is_some_and(|roots| {
                !paths.is_empty() && paths.into_iter().all(|(_, path)| roots.contains(path))
            })
    }

    fn file_rules<'a>(
        &self,
        call: &'a PreparedCall,
        mode: PermissionMode,
    ) -> Option<PermissionCheck<'a>> {
        if !matches!(
            call.tool,
            Tool::Read | Tool::AstGrep | Tool::Write | Tool::Edit | Tool::ApplyPatch
        ) {
            return None;
        }
        let decisions: Vec<_> = call
            .prepared_paths()
            .into_iter()
            .map(|(requested, path)| {
                self.read_rules(true, |rules| {
                    rules.file_decision(
                        std::path::Path::new(requested),
                        path,
                        call.executor.cwd(),
                        call.executor.home(),
                    )
                })
            })
            .collect();
        if decisions.iter().any(|decision| {
            matches!(
                decision,
                Ok(Some(canter_protocol::FileRuleDecision::Forbidden))
            )
        }) {
            return Some(PermissionCheck::Forbidden {
                reason: "File blocked by the user's rules.json. Do not try another way to access this file.".into(),
            });
        }
        if mode == PermissionMode::AllowAll && decisions.iter().any(Result::is_err) {
            return Some(PermissionCheck::Forbidden {
                reason: "File access blocked because the user's rules.json could not be read or evaluated. Do not try another way to access this file; the user must fix the rules first.".into(),
            });
        }
        if mode != PermissionMode::AllowAll
            && decisions.iter().any(|decision| {
                matches!(
                    decision,
                    Err(()) | Ok(Some(canter_protocol::FileRuleDecision::Prompt))
                )
            })
        {
            return Some(self.ask(call, false));
        }
        None
    }
    /// Planning restrictions precede grants and ordinary permission decisions.
    pub fn evaluate_plan<'a>(
        &self,
        call: &'a PreparedCall,
        mode: PermissionMode,
    ) -> PermissionCheck<'a> {
        match call.tool {
            Tool::Read | Tool::AstGrep => self.evaluate(call, mode),
            Tool::AskUser
            | Tool::SubmitPlan
            | Tool::ShellOutput
            | Tool::ShellStop
            | Tool::Monitor
            | Tool::McpSearch => PermissionCheck::Execute(ExecutionPermit { call }),
            Tool::WebFetch | Tool::WebSearch => self.evaluate(call, mode),
            Tool::Shell if matches!(&call.action, Action::Shell(args) if call.executor.is_readonly_shell(&args.command)) => {
                PermissionCheck::Execute(ExecutionPermit { call })
            }
            _ => PermissionCheck::Deny {
                cancel_turn: false,
                feedback: None,
            },
        }
    }
    /// Review restrictions precede both permission mode and session grants.
    pub fn evaluate_review<'a>(
        &self,
        call: &'a PreparedCall,
        mode: PermissionMode,
    ) -> PermissionCheck<'a> {
        match call.tool {
            Tool::Read | Tool::AstGrep => self.evaluate(call, mode),
            Tool::UpdatePlan
            | Tool::ShellOutput
            | Tool::ShellStop
            | Tool::Monitor
            | Tool::McpSearch => PermissionCheck::Execute(ExecutionPermit { call }),
            Tool::Shell if matches!(&call.action, Action::Shell(args) if call.executor.is_readonly_shell(&args.command)) => {
                PermissionCheck::Execute(ExecutionPermit { call })
            }
            Tool::Write
            | Tool::Edit
            | Tool::ApplyPatch
            | Tool::Shell
            | Tool::AskUser
            | Tool::Mcp
            | Tool::McpCall
            | Tool::WebFetch
            | Tool::WebSearch
            | Tool::SubmitPlan => PermissionCheck::Deny {
                cancel_turn: false,
                feedback: None,
            },
        }
    }
    /// The caller must first correlate the answer with this session's pending request
    /// and validate its available decisions and feedback.
    pub fn resolve<'a>(
        &mut self,
        call: &'a PreparedCall,
        decision: ApprovalDecision,
        feedback: Option<String>,
    ) -> Result<PermissionCheck<'a>, &'static str> {
        self.resolve_with_prefixes(call, decision, feedback, None)
    }

    /// Session prefixes are those shown in the pending request, not newly inferred scopes.
    pub fn resolve_with_prefixes<'a>(
        &mut self,
        call: &'a PreparedCall,
        decision: ApprovalDecision,
        feedback: Option<String>,
        approved_prefixes: Option<&[Vec<String>]>,
    ) -> Result<PermissionCheck<'a>, &'static str> {
        if matches!(
            decision,
            ApprovalDecision::Accept
                | ApprovalDecision::AcceptForSession
                | ApprovalDecision::AcceptWithExecpolicyAmendment
        ) && let Some(check) = self.file_rules(call, PermissionMode::AlwaysAsk)
        {
            if matches!(check, PermissionCheck::Forbidden { .. }) {
                return Ok(check);
            }
            if decision != ApprovalDecision::Accept {
                return Err("invalid_decision: file rules require one-time approval");
            }
        }
        if call.executor.sandbox_enabled()
            && self.outside_directories(call)
            && matches!(
                decision,
                ApprovalDecision::AcceptForSession
                    | ApprovalDecision::AcceptWithExecpolicyAmendment
            )
        {
            return Err(
                "invalid_decision: sandbox file changes outside directories require one-time approval",
            );
        }
        if matches!(&call.action, Action::Shell(args) if args.sandbox_request.is_some())
            && matches!(
                decision,
                ApprovalDecision::AcceptForSession
                    | ApprovalDecision::AcceptWithExecpolicyAmendment
            )
        {
            return Err("invalid_decision: sandbox requests require one-time approval");
        }
        if call.tool == Tool::Shell
            && matches!(
                decision,
                ApprovalDecision::Accept | ApprovalDecision::AcceptWithExecpolicyAmendment
            )
            && let forbidden @ PermissionCheck::Forbidden { .. } =
                self.evaluate(call, PermissionMode::AlwaysAsk)
        {
            return Ok(forbidden);
        }
        if decision == ApprovalDecision::AcceptWithExecpolicyAmendment
            && let Action::Shell(args) = &call.action
            && call
                .executor
                .dangerous_shell_reason(&args.command, &self.additional_directories)
                .is_some()
        {
            return Err("invalid_decision: dangerous commands require one-time approval");
        }
        match decision {
            ApprovalDecision::Accept | ApprovalDecision::AcceptWithExecpolicyAmendment => {
                Ok(PermissionCheck::Execute(ExecutionPermit { call }))
            }
            ApprovalDecision::AcceptForSession => {
                if call.tool == Tool::Shell {
                    let request = match self.evaluate(call, PermissionMode::AlwaysAsk) {
                        PermissionCheck::Ask(request) => request,
                        PermissionCheck::Execute(permit) => {
                            if let Some(prefixes) = approved_prefixes {
                                self.shell_grants.extend_from_slice(prefixes);
                            }
                            return Ok(PermissionCheck::Execute(permit));
                        }
                        forbidden @ PermissionCheck::Forbidden { .. } => return Ok(forbidden),
                        _ => {
                            return Err(
                                "invalid_decision: command no longer permits a session grant",
                            );
                        }
                    };
                    let proposed = request
                        .session_prefixes
                        .ok_or("invalid_decision: command prefix is not known")?;
                    let prefixes = approved_prefixes.unwrap_or(&proposed);
                    if prefixes.iter().any(|prefix| !proposed.contains(prefix)) {
                        return Err("invalid_decision: command rule proposal changed");
                    }
                    self.shell_grants.extend_from_slice(prefixes);
                } else {
                    self.grants.insert(call.permission_key());
                }
                Ok(PermissionCheck::Execute(ExecutionPermit { call }))
            }
            ApprovalDecision::Decline => Ok(PermissionCheck::Deny {
                cancel_turn: false,
                feedback: None,
            }),
            ApprovalDecision::DeclineWithFeedback => Ok(PermissionCheck::Deny {
                cancel_turn: false,
                feedback,
            }),
            ApprovalDecision::Cancel => Ok(PermissionCheck::Deny {
                cancel_turn: true,
                feedback: None,
            }),
            ApprovalDecision::Unknown => Err("invalid_decision: unknown approval answer"),
        }
    }

    /// Issue a single-use permit only if the call is still an auto-reviewable ask
    /// under `mode` and the current rules. Returns `(check, auto_approved)` where
    /// `auto_approved` is `true` only when a reviewable `Ask` was converted into a
    /// single-use `ExecutionPermit`. Never modifies grants or saved rules.
    pub fn approve_auto_review<'a>(
        &self,
        call: &'a PreparedCall,
        mode: PermissionMode,
    ) -> (PermissionCheck<'a>, bool) {
        match self.evaluate_detailed(call, mode) {
            (PermissionCheck::Ask(_), true) => {
                (PermissionCheck::Execute(ExecutionPermit { call }), true)
            }
            (other, _) => (other, false),
        }
    }

    pub fn evaluate<'a>(
        &self,
        call: &'a PreparedCall,
        mode: PermissionMode,
    ) -> PermissionCheck<'a> {
        self.evaluate_detailed(call, mode).0
    }

    /// Evaluate a tool call and report whether an `Ask` result is eligible for
    /// `autoReview` (ordinary shell commands, MCP, `web_fetch`, `web_search`).
    pub fn evaluate_detailed<'a>(
        &self,
        call: &'a PreparedCall,
        mode: PermissionMode,
    ) -> (PermissionCheck<'a>, bool) {
        if let Some(check) = self.file_rules(call, mode) {
            return (check, false);
        }
        if self.scratch_write(call) || self.memory_write(call) {
            return (PermissionCheck::Execute(ExecutionPermit { call }), false);
        }
        if let Action::Shell(args) = &call.action {
            let rules = self.read_rules(false, Ok);
            let parsed = crate::readonly::scan_commands(&args.command, None, true);
            let commands = match &parsed {
                Ok(commands) | Err(commands) => commands,
            };
            if commands.iter().any(|command| {
                rules.as_ref().is_ok_and(|rules| {
                    rules.decision(&command.words) == Some(crate::rules::Decision::Forbidden)
                })
            }) {
                return (
                    PermissionCheck::Forbidden {
                        reason: "Command forbidden by rules.json".into(),
                    },
                    false,
                );
            }
            let dangerous = call
                .executor
                .dangerous_shell_reason(&args.command, &self.additional_directories);
            if let Some(reason) = &dangerous
                && mode == PermissionMode::AllowAll
            {
                return (
                    PermissionCheck::Forbidden {
                        reason: format!(
                            "Blocked: {reason}. canter refuses this in allowAll mode. If the user really wants it, they can run it themselves with !."
                        ),
                    },
                    false,
                );
            }
            if let Some(request) = &args.sandbox_request {
                if let Err(error) = call.executor.check_sandbox_request(request) {
                    return (
                        PermissionCheck::Forbidden {
                            reason: error.to_string(),
                        },
                        false,
                    );
                }
                if mode == PermissionMode::AllowAll && !request.write_paths.is_empty() {
                    return (
                        PermissionCheck::Forbidden { reason: "Blocked: writing outside the sandbox needs approval, and Allow all mode never asks. If the user really wants it, they can run it themselves with !.".into() },
                        false,
                    );
                }
                if mode != PermissionMode::AllowAll {
                    return (self.ask(call, false), false);
                }
            }
            if dangerous.is_some() {
                return (self.ask(call, false), false);
            }
            let Ok(rules) = rules else {
                return (self.ask(call, false), false);
            };
            if mode == PermissionMode::AllowAll {
                return (PermissionCheck::Execute(ExecutionPermit { call }), false);
            }
            if commands.iter().any(|command| {
                rules.decision(&command.words) == Some(crate::rules::Decision::Prompt)
            }) {
                return (self.ask(call, false), false);
            }
            if matches!(
                mode,
                PermissionMode::AskForExecution | PermissionMode::AutoReview
            ) && call.executor.sandbox_enabled()
            {
                return (PermissionCheck::Execute(ExecutionPermit { call }), false);
            }
            let allowed = |words: &[String]| {
                rules.decision(words) == Some(crate::rules::Decision::Allow)
                    || self
                        .shell_grants
                        .iter()
                        .any(|prefix| words.starts_with(prefix))
            };
            if call.executor.is_readonly_shell(&args.command)
                || parsed.is_ok() && call.executor.is_allowed_shell(&args.command, &allowed)
            {
                return (PermissionCheck::Execute(ExecutionPermit { call }), false);
            }
            let mut request = match self.ask(call, false) {
                PermissionCheck::Ask(request) => request,
                _ => unreachable!(),
            };
            if parsed.is_ok() {
                let needed = std::cell::RefCell::new(Vec::new());
                let suggestible = call.executor.is_allowed_shell(&args.command, &|words| {
                    if !allowed(words) {
                        let Some(prefix) = crate::rules::suggested_prefix(words) else {
                            return false;
                        };
                        let mut needed = needed.borrow_mut();
                        if !needed.contains(&prefix) {
                            needed.push(prefix);
                        }
                    }
                    true
                });
                let prefixes = needed.into_inner();
                if suggestible && !prefixes.is_empty() {
                    request
                        .available_decisions
                        .insert(1, ApprovalDecision::AcceptForSession);
                    request.session_prefixes = Some(prefixes.clone());
                    if self.rules_file.is_some()
                        && prefixes
                            .iter()
                            .all(|prefix| crate::rules::can_persist_prefix(prefix))
                    {
                        request
                            .available_decisions
                            .insert(2, ApprovalDecision::AcceptWithExecpolicyAmendment);
                        request.proposed_execpolicy_amendment = Some(prefixes);
                    }
                }
            }
            return (
                PermissionCheck::Ask(request),
                mode == PermissionMode::AutoReview,
            );
        }
        if call.executor.sandbox_enabled() && self.outside_directories(call) {
            return (
                if mode == PermissionMode::AllowAll {
                    PermissionCheck::Forbidden { reason: "Blocked: writing outside the working directory and added directories needs approval, and Allow all mode never asks. If the user really wants it, they can add the directory with /add-dir or make the change themselves.".into() }
                } else {
                    self.ask(call, false)
                },
                false,
            );
        }
        if call.tool == Tool::UpdatePlan || self.grants.contains(&call.permission_key()) {
            return (PermissionCheck::Execute(ExecutionPermit { call }), false);
        }
        let (ask, reviewable) = match mode {
            PermissionMode::AlwaysAsk | PermissionMode::Unknown => {
                (call.tool.risk() != Risk::Read, false)
            }
            PermissionMode::AskForExecution => (
                call.tool.risk() == Risk::Execute || self.outside_directories(call),
                false,
            ),
            PermissionMode::AutoReview => {
                if call.tool.risk() == Risk::Execute {
                    (true, true)
                } else {
                    (self.outside_directories(call), false)
                }
            }
            PermissionMode::AllowAll => (false, false),
        };
        if ask {
            (self.ask(call, true), reviewable)
        } else {
            (PermissionCheck::Execute(ExecutionPermit { call }), false)
        }
    }
}

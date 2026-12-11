//! Opens a session (a new one, a given one, or one picked from the list) and
//! runs the conversation screen until the user quits. [`run`] drives the real
//! terminal; [`run_on`] does the same on any backend.
//!
//! When the event stream drops, the screen keeps going and says 「重连中」:
//! it finds the server again through the [`Connector`] and subscribes from the
//! last event it had. A new server process gets a `resume` with this terminal's
//! environment, unless the snapshot says the session was explicitly closed.
//! The same server still has the session open, unless another client closed
//! it, and then it stays closed.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::ops::ControlFlow;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use canter_protocol::{
    ErrorCode, Event, InputMode, PermissionMode, RequestResolveParams, SessionCloseReason,
    SessionCreateParams, SessionInputParams, SessionSnapshot, SessionStatus, SessionUpdateParams,
    UserInput,
};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event as TermEvent, KeyboardEnhancementFlags,
    MouseButton, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement,
};
use crossterm::{cursor, execute, queue};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend, TestBackend};
use tokio::sync::{mpsc, watch};

use crate::client::{Client, ClientError, EventStream};
use crate::picker::{Pick, Picker};
use crate::tab_title::{TabState, TabTitle};
use crate::theme::{self, Theme};
use crate::{Action, App, Ui, now_ms};

/// The `clientName` prefix of the terminal client.
pub const CLIENT_NAME: &str = "canter-tui";

/// Pause between attempts to reach the server again.
const RETRY: Duration = Duration::from_millis(500);
/// Longest session name taken from a first message, in characters.
const TITLE_CHARS: usize = 80;

#[path = "run_trust.rs"]
mod trust;

#[cfg(test)]
#[path = "run_retract_tests.rs"]
mod retract_tests;

#[cfg(test)]
#[path = "run_image_tests.rs"]
mod image_tests;

#[cfg(test)]
#[path = "run_file_tests.rs"]
mod file_tests;

#[cfg(test)]
#[path = "run_input_tests.rs"]
mod input_tests;

#[cfg(test)]
#[path = "run_handoff_tests.rs"]
mod handoff_tests;

#[cfg(test)]
#[path = "run_editor_tests.rs"]
mod editor_tests;

#[cfg(test)]
#[path = "run_steer_tests.rs"]
mod steer_tests;

#[cfg(test)]
#[path = "run_suggestion_tests.rs"]
mod suggestion_tests;

#[cfg(test)]
#[path = "run_goal_tests.rs"]
mod goal_tests;

#[cfg(test)]
#[path = "run_lsp_tests.rs"]
mod lsp_tests;

#[cfg(test)]
#[path = "run_doctor_tests.rs"]
mod doctor_tests;

#[cfg(test)]
#[path = "run_sandbox_tests.rs"]
mod sandbox_tests;

#[cfg(test)]
#[path = "run_session_management_tests.rs"]
mod session_management_tests;

#[cfg(test)]
#[path = "run_agents_tests.rs"]
mod agents_tests;

/// A connection to the server.
pub struct Connected {
    pub client: Client,
    /// Shown to the user, e.g. that the server runs another version.
    pub warning: Option<String>,
    /// Which server process this is (its registered instance). `None` when
    /// the connector cannot tell, and then every reconnect checks the snapshot
    /// to decide whether to resume.
    pub server: Option<String>,
}

/// Finds the server again after the connection dropped.
pub trait Connector: Send + Sync + 'static {
    /// Looks up where the server is now and connects to it.
    fn connect(&self) -> impl Future<Output = Result<Connected, ConnectError>> + Send;

    /// Connects to another named server (or `"local"` for the local server) for `/move`.
    /// Returns `(target_client, source_display_name, target_display_name)`.
    fn connect_target(
        &self,
        target: &str,
    ) -> impl Future<Output = Result<(Client, String, String), ConnectError>> + Send {
        let _ = target;
        async {
            Err(ConnectError {
                message: "Moving sessions to another server is not available in this client."
                    .into(),
                retryable: false,
            })
        }
    }
}

/// Preserve terminal connection failures for non-interactive callers.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ConnectError {
    pub message: String,
    pub retryable: bool,
}

impl From<String> for ConnectError {
    fn from(message: String) -> Self {
        Self {
            message,
            retryable: true,
        }
    }
}

impl From<ClientError> for ConnectError {
    fn from(error: ClientError) -> Self {
        let unauthorized = match &error {
            ClientError::Server { status, .. } => *status == reqwest::StatusCode::UNAUTHORIZED,
            ClientError::Http(error) => error.status() == Some(reqwest::StatusCode::UNAUTHORIZED),
            _ => false,
        };
        Self {
            message: error.to_string(),
            retryable: !unauthorized,
        }
    }
}

/// A server on a fixed socket, such as the fake server.
pub struct SocketConnector(pub PathBuf);

impl Connector for SocketConnector {
    async fn connect(&self) -> Result<Connected, ConnectError> {
        let client = Client::new(&self.0)?;
        Ok(Connected {
            client,
            warning: None,
            server: None,
        })
    }
}

/// Which session to show.
pub enum Open {
    /// A new session in `cwd`; `first` is sent as its first message. An empty
    /// model means the server's default.
    New {
        tags: std::collections::BTreeMap<String, String>,
        additional_directories: Vec<String>,
        cwd: String,
        model: String,
        approval_policy: PermissionMode,
        first: Option<String>,
    },
    /// An existing session. Without an id the user picks one, starting with
    /// the sessions in `cwd`. `update` is applied after resuming.
    Resume {
        id: Option<String>,
        cwd: String,
        update: SessionUpdateParams,
    },
    /// The latest session in `cwd`, the first in the session list, then
    /// `update`. Without one, a new session there (with `update`'s model
    /// and permission mode) and a line saying so.
    Continue {
        cwd: String,
        update: SessionUpdateParams,
    },
}

/// Everything [`run`] needs.
pub struct Launch<C> {
    pub kind: canter_protocol::SessionKind,
    /// Optional publication of the session, prepared before opening the UI.
    pub session_file: Option<crate::session_file::SessionFile>,
    pub connector: C,
    /// The first connection.
    pub connected: Connected,
    pub open: Open,
    /// This terminal's environment, given to a new session and with every resume.
    pub env: BTreeMap<String, String>,
    /// Sent with everything this terminal does; other terminals show it.
    pub client_name: String,
    /// The user's home directory, for showing paths as `~/…`.
    pub home: Option<String>,
    /// The version line the welcome header shows after `canter`, such as
    /// `0.1.0 · 37489fe`.
    pub version: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("{0}")]
    SessionFile(String),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("no such session: {0}")]
    NoSession(String),
    #[error("terminal: {0}")]
    Io(#[from] io::Error),
    /// The model asked for by name (`-m`) is not one the server lists.
    #[error("{0}. Run /model to see configured models")]
    UnknownModel(ClientError),
}

impl RunError {
    /// Says where to see the configured models when the server does not
    /// list the one asked for.
    pub fn with_model_hint(self) -> Self {
        match self {
            Self::Client(error) if error.unknown_model() => Self::UnknownModel(error),
            other => other,
        }
    }
}

/// Terminal events for [`run_on`], from an [`InputSender`]. Each one carries
/// the number of the frame on screen and the time (Unix ms) when it came in,
/// so that a key acts on what the user saw, not on a frame drawn after it
/// was pressed.
pub struct Input {
    events: mpsc::UnboundedReceiver<(u64, i64, TermEvent)>,
    frames: Arc<AtomicU64>,
    /// Whether the window is in front, as the terminal last reported; see
    /// [`InputSender::send`].
    focused: Arc<AtomicBool>,
    // Real terminals also check hangup independently of the event reader.
    tty: Option<OwnedFd>,
    /// The reader reads the terminal only holding this; the external editor
    /// holds it while it runs, so its keys stay its own.
    reading: Arc<tokio::sync::Mutex<()>>,
}

/// Sends terminal events to [`run_on`]; see [`input`].
#[derive(Clone)]
pub struct InputSender {
    events: mpsc::UnboundedSender<(u64, i64, TermEvent)>,
    frames: Arc<AtomicU64>,
    focused: Arc<AtomicBool>,
}

/// A channel for terminal events.
pub fn input() -> (InputSender, Input) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let frames = Arc::new(AtomicU64::new(0));
    // A terminal that never reports focus counts as in front, as in Codex.
    let focused = Arc::new(AtomicBool::new(true));
    let input = Input {
        events: receiver,
        frames: frames.clone(),
        focused: focused.clone(),
        tty: None,
        reading: Arc::default(),
    };
    let sender = InputSender {
        events: sender,
        frames,
        focused,
    };
    (sender, input)
}

impl InputSender {
    /// Sends `event`, stamped with the frame on screen and the time now.
    /// False once the screen is gone. The window coming to the front or
    /// going behind counts at once, wherever the screen is.
    pub fn send(&self, event: TermEvent) -> bool {
        match event {
            TermEvent::FocusGained => self.focused.store(true, Ordering::SeqCst),
            TermEvent::FocusLost => self.focused.store(false, Ordering::SeqCst),
            _ => {}
        }
        let frame = self.frames.load(Ordering::SeqCst);
        self.events.send((frame, now_ms(), event)).is_ok()
    }

    /// How many frames have been put on screen so far.
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::SeqCst)
    }
}

impl Input {
    /// Whether the terminal window is in front, as far as known.
    fn focused(&self) -> bool {
        self.focused.load(Ordering::SeqCst)
    }

    async fn recv(&mut self) -> Option<(u64, i64, TermEvent)> {
        let Some(tty) = &self.tty else {
            return self.events.recv().await;
        };
        loop {
            // A hangup can race the reader's native poll and trap crossterm
            // inside its EOF/EIO loop, leaving the sender alive indefinitely.
            // Detect it here too, then use the ordinary input-ended cleanup.
            if !terminal_input_open(tty.as_fd(), 0).unwrap_or(false) {
                return None;
            }
            tokio::select! {
                event = self.events.recv() => return event,
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
    }

    /// The frame just drawn is on screen now; returns its number. Events sent
    /// from here on carry it.
    fn frame_on_screen(&self) -> u64 {
        self.frames.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// Lets a frame, history included, appear at once in terminals that support it.
pub trait FrameSync: Backend {
    fn begin_frame(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn end_frame(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Writes `sequence` to the terminal as it is, between frames: OSC 52
    /// that puts a copy on the clipboard in tmux or over SSH.
    fn write_sequence(&mut self, _sequence: &str) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Gives the terminal to the external editor: the normal screen, line
    /// mode, and no mouse, paste, focus or keyboard reporting.
    fn suspend(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Takes the terminal back after [`FrameSync::suspend`], as it was.
    fn resume(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl<W: Write> FrameSync for CrosstermBackend<W> {
    fn begin_frame(&mut self) -> io::Result<()> {
        queue!(self, BeginSynchronizedUpdate)
    }
    fn end_frame(&mut self) -> io::Result<()> {
        execute!(self, EndSynchronizedUpdate)
    }
    fn write_sequence(&mut self, sequence: &str) -> io::Result<()> {
        Write::write_all(self, sequence.as_bytes())?;
        Write::flush(self)
    }
    /// As [`restore_terminal`], keeping [`TerminalSession`]'s flags for
    /// [`FrameSync::resume`].
    fn suspend(&mut self) -> io::Result<()> {
        if KEYBOARD_ENHANCED.load(Ordering::SeqCst) {
            execute!(self, PopKeyboardEnhancementFlags)?;
        }
        execute!(
            self,
            DisableBracketedPaste,
            DisableFocusChange,
            DisableMouseCapture,
            LeaveAlternateScreen,
            cursor::Show
        )?;
        disable_raw_mode()
    }
    /// As [`TerminalSession::start`].
    fn resume(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        execute!(
            self,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        )?;
        if KEYBOARD_ENHANCED.load(Ordering::SeqCst) {
            execute!(
                self,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        Ok(())
    }
}

impl FrameSync for TestBackend {}

/// A child screen belongs to its main session, including a handoff return.
async fn publish_session(
    file: &mut crate::session_file::SessionFile,
    client: &Client,
    snapshot: &SessionSnapshot,
) -> Result<(), RunError> {
    if let Some(parent) = &snapshot.parent {
        let main = client.read_session(&parent.session_id).await?.session;
        file.publish(&main).map_err(RunError::SessionFile)
    } else {
        file.publish(snapshot).map_err(RunError::SessionFile)
    }
}

/// Runs in the real terminal, taking over the whole screen, until the user
/// quits; the screen is as it was before once this returns. Returns the
/// session's id, or `None` when the user closed the session list without
/// picking one.
pub async fn run<C: Connector>(launch: Launch<C>) -> Result<Option<String>, RunError> {
    let _session = TerminalSession::start()?;
    // The terminal answers on its input, so ask before the reader takes it.
    theme::set(Theme::detect());
    let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let (sender, mut input) = input();
    let (reader, tty) = TerminalReader::spawn(sender, input.reading.clone())?;
    input.tty = Some(tty);
    let result = run_on(terminal, input, launch).await;
    reader.stop().await;
    result
}

/// [`run`] on any backend, with terminal events from `input`.
pub async fn run_on<B, C>(
    terminal: Terminal<B>,
    input: Input,
    launch: Launch<C>,
) -> Result<Option<String>, RunError>
where
    B: FrameSync,
    B::Error: std::error::Error + Send + Sync + 'static,
    C: Connector,
{
    let Some(id) = launch.connected.client.managed_id.clone() else {
        return run_connected(terminal, input, launch).await;
    };
    let mut shutdown = Shutdown::listen()?;
    let managed = crate::managed::Managed::new(launch.connector, id);
    let watch = managed.watch();
    let operation = async {
        let connected = managed.attach(launch.connected).await?;
        run_connected(
            terminal,
            input,
            Launch {
                kind: launch.kind,
                connector: managed.clone(),
                connected,
                session_file: launch.session_file,
                open: launch.open,
                env: launch.env,
                client_name: launch.client_name,
                home: launch.home,
                version: launch.version,
            },
        )
        .await
    };
    let result = tokio::select! {
        biased;
        _ = shutdown.wait() => Ok(None),
        result = operation => result,
    };
    drop(watch);
    managed.close().await;
    result
}

async fn app_for_client(
    client: &Client,
    snapshot: SessionSnapshot,
    home: Option<String>,
    env: &BTreeMap<String, String>,
) -> Result<App, RunError> {
    let mut app = if client.is_remote() {
        let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
        App::new_remote(snapshot, home, now_ms(), cwd, env.get("HOME").cloned())
    } else {
        App::new(snapshot, home, now_ms())
    }
    .with_workspace(client.clone());
    app.load_workspace().await;
    Ok(app)
}

async fn run_connected<B, C>(
    mut terminal: Terminal<B>,
    mut input: Input,
    launch: Launch<C>,
) -> Result<Option<String>, RunError>
where
    B: FrameSync,
    B::Error: std::error::Error + Send + Sync + 'static,
    C: Connector,
{
    let mut shutdown = Shutdown::listen()?;
    let Launch {
        kind,
        mut session_file,
        connector,
        connected,
        open,
        env,
        client_name,
        home,
        version,
    } = launch;
    let status_line = crate::statusline::load(&env);
    let (notify, notify_warnings) = crate::notify::Settings::load(&env);
    let notifier = crate::notify::Notifier::new(notify, &env);
    let client = connected.client;
    let capability = match kind {
        canter_protocol::SessionKind::Chat => Some(("chatSessions", "chat")),
        canter_protocol::SessionKind::Work => Some(("workSessions", "work")),
        canter_protocol::SessionKind::Code => None,
    };
    if let Some((required, label)) = capability
        && !client
            .info()
            .await?
            .features
            .unwrap_or_default()
            .iter()
            .any(|feature| feature == required)
    {
        return Err(ClientError::Protocol(client.upgrade_hint(&format!(
            "This server does not support {label} sessions; run canter serve --replace and retry"
        )))
        .into());
    }
    let named_first = matches!(&open, Open::New { first: Some(_), .. });
    let mut tab = TabTitle::new(&env);
    // Every way out of here, a title written over the session list included,
    // goes through the clearing below.
    let mut none_to_continue = false;
    let mut directory_notices = Vec::new();
    let mut opening_warning = None;
    let opened: Result<Option<(SessionSnapshot, EventStream)>, RunError> = async {
        let open = match open {
            Open::Continue { cwd, update } => {
                let sessions = client.list_sessions().await?;
                match Picker::for_kind(kind, sessions, cwd.clone(), None).first() {
                    Some(id) => Open::Resume {
                        id: Some(id),
                        cwd,
                        update,
                    },
                    None => {
                        if kind != canter_protocol::SessionKind::Chat
                            && client.is_remote()
                            && cwd.is_empty()
                        {
                            return Err(ClientError::Protocol(
                                "No remote session found; use --cwd to start a new session".into(),
                            )
                            .into());
                        }
                        none_to_continue = true;
                        Open::New {
                            tags: Default::default(),
                            additional_directories: update.add_directories,
                            cwd,
                            model: update.model.unwrap_or_default(),
                            approval_policy: update
                                .approval_policy
                                .unwrap_or(kind.default_approval()),
                            first: None,
                        }
                    }
                }
            }
            open => open,
        };
        let opened: Result<SessionSnapshot, RunError> = match open {
            Open::New {
                tags,
                additional_directories,
                cwd,
                model,
                approval_policy,
                first,
            } => {
                if !tags.is_empty() {
                    require_tags(&client).await?;
                }
                let requested_directories = additional_directories.len();
                if requested_directories > 0 {
                    require_add_directories(&client).await?;
                }
                let Some(opening) = trust::confirm(
                    kind,
                    &client,
                    &cwd,
                    home.as_deref(),
                    &mut terminal,
                    &mut input,
                    &mut shutdown,
                )
                .await?
                else {
                    return Ok(None);
                };
                opening_warning = opening.warning;
                let params = SessionCreateParams {
                    sandbox_disabled: false,
                    restricted_mode: opening.restricted,
                    tags,
                    additional_directories,
                    workspace: canter_protocol::CreateWorkspace::for_kind(
                        kind,
                        cwd,
                        approval_policy,
                    ),
                    env: Some(env.clone()),
                    model,
                    input: first.clone().map(|text| vec![UserInput::Text { text }]),
                    reasoning_effort: None,
                    name: first.as_deref().map(session_title),
                    client_name: client_name.clone(),
                };
                let created = client.create_session(&params).await?;
                directory_notices.extend(directory_messages(
                    requested_directories,
                    &[],
                    &created.session.settings.additional_directories,
                ));
                Ok(created.session)
            }
            Open::Resume { id, cwd, update } => {
                let id = match id {
                    Some(id) => Some(id),
                    None => {
                        let dir = crate::tab_title::dir_name(&cwd, home.as_deref());
                        let picker = Picker::for_kind(
                            kind,
                            client.list_sessions().await?,
                            cwd,
                            home.clone(),
                        );
                        let tab = (&mut tab, dir.as_str());
                        match pick(
                            &mut terminal,
                            &mut input,
                            picker,
                            &client,
                            &mut shutdown,
                            tab,
                        )
                        .await?
                        {
                            Pick::Open(id) => Some(id),
                            Pick::Cancel | Pick::Exit => return Ok(None),
                            Pick::Trash(_) => unreachable!("handled inside the picker"),
                        }
                    }
                };
                match id {
                    Some(id) => {
                        let (target_kind, cwd) = resume_location(&client, &id).await?;
                        if let Some((_, label)) = capability
                            && target_kind != kind
                        {
                            return Err(ClientError::Protocol(format!(
                                "This is not a {label} session."
                            ))
                            .into());
                        }
                        let Some(opening) = trust::confirm(
                            target_kind,
                            &client,
                            &cwd,
                            home.as_deref(),
                            &mut terminal,
                            &mut input,
                            &mut shutdown,
                        )
                        .await?
                        else {
                            return Ok(None);
                        };
                        opening_warning = opening.warning;
                        let snapshot = match resume(
                            &client,
                            &id,
                            &env,
                            &SessionUpdateParams::default(),
                            opening.restricted,
                        )
                        .await
                        {
                            Ok(snapshot) => {
                                directory_notices
                                    .extend(update_settings(&client, &id, &update).await?);
                                snapshot
                            }
                            Err(RunError::Client(error)) if error.is_session_moved() => {
                                client.read_session(&id).await?.session
                            }
                            Err(error) => return Err(error),
                        };
                        Ok(snapshot)
                    }
                    None => return Ok(None),
                }
            }
            Open::Continue { .. } => unreachable!("opened as Resume or New above"),
        };
        let snapshot = opened?;
        if let Some(file) = session_file.as_mut() {
            publish_session(file, &client, &snapshot).await?;
        }
        let stream = client
            .subscribe(&snapshot.id, snapshot.last_event_seq)
            .await?;
        Ok(Some((snapshot, stream)))
    }
    .await
    .map_err(RunError::with_model_hint);
    let (snapshot, stream) = match opened {
        Ok(Some(opened)) => opened,
        other => {
            leave_tab(terminal.backend_mut(), &mut tab);
            return other.map(|_| None);
        }
    };

    let session = snapshot.id.clone();
    let mut app = app_for_client(&client, snapshot, home.clone(), &env)
        .await?
        .with_client_name(client_name.clone())
        .with_welcome(version.clone())
        .with_status_line(status_line.clone(), env.clone())
        .with_tips(&env)
        .with_input_history(&env);
    match client.list_models().await {
        Ok(models) => app.set_model_list(models),
        Err(error) => app.warning(&format!("Could not read image capabilities: {error}")),
    }
    match client.list_skills(&session).await {
        Ok(skills) => app.set_skills(skills),
        Err(error) => app.warning(&format!("Could not load skill commands: {error}")),
    }
    if let Some(warning) = &connected.warning {
        app.warning(warning);
    }
    for warning in &notify_warnings {
        app.warning(warning);
    }
    if let Some(warning) = opening_warning {
        app.warning(&warning);
    }
    if none_to_continue {
        app.warning("No session in this directory yet; started a new one");
    }
    for notice in directory_notices {
        app.information(&notice);
    }
    let mut ui = Ui::with_terminal(terminal, app);
    let connector = Arc::new(connector);
    let (sender, mut messages) = mpsc::unbounded_channel();
    let naming = AutoName::new(ui.app().snapshot(), named_first, sender.clone());
    let pump = tokio::spawn(pump(
        connector.clone(),
        stream,
        connected.server.clone(),
        ui.app().schedule_inbox_client(),
        session.clone(),
        env.clone(),
        sender.clone(),
    ));
    let mut chat = Chat {
        move_reply: None,
        session_file,
        connector,
        client,
        server: connected.server,
        session,
        env,
        client_name,
        home,
        version,
        status_line,
        sender,
        pump,
        main_pump: None,
        btw: None,
        file_upload: None,
        naming,
    };
    chat.follow_main(&mut ui).await;
    let mut every = ui.app().redraw_every(now_ms());
    let mut tick = tokio::time::interval(every);

    let mut refresh_runs = tokio::task::JoinSet::new();
    let result = 'run: loop {
        if shutdown.requested() {
            break Ok(());
        }
        if let Err(error) = draw(&mut ui, &input, &mut tab, &notifier) {
            break Err(error);
        }
        if input.focused()
            && let Some(run_id) = ui.app_mut().take_visible_schedule_read()
        {
            let (client, sender) = (chat.client.clone(), chat.sender.clone());
            tokio::spawn(async move {
                match client.mark_schedule_read(Some(&run_id)).await {
                    Ok(_)
                    | Err(ClientError::Server {
                        code: ErrorCode::ScheduleNotFound,
                        ..
                    }) => {}
                    Err(error) => {
                        let _ = sender.send(Message::Warning(format!(
                            "Could not mark scheduled result as read: {error}"
                        )));
                    }
                }
            });
        }
        if refresh_runs.is_empty()
            && let Some(chooser) = ui.app_mut().take_schedule_refresh()
        {
            let (client, sender) = (chat.client.clone(), chat.sender.clone());
            refresh_runs.spawn(async move {
                let runs = recent_schedule_runs(&client).await;
                (sender, chooser, runs)
            });
        }
        // Faster for a moment while a copy's light sweeps, then as before.
        let wanted = ui.app().redraw_every(now_ms());
        if wanted != every {
            every = wanted;
            tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        }
        let mut next = None;
        let mut quit = tokio::select! {
            biased;
            _ = shutdown.wait() => break 'run Ok(()),
            event = input.recv() => match event {
                Some(event) => {
                    next = Some(event);
                    false
                }
                None => true,
            },
            Some(message) = messages.recv() => chat.message(&mut ui, message),
            Some(Ok((sender, chooser, runs))) = refresh_runs.join_next(), if !refresh_runs.is_empty() => {
                if sender.same_channel(&chat.sender) {
                    ui.app_mut().refreshed_schedule_runs(chooser, runs);
                }
                false
            }
            _ = tick.tick() => false,
        };
        while let Ok(message) = messages.try_recv() {
            quit |= chat.message(&mut ui, message);
        }
        while let Some((frame, at, event)) = next.take().or_else(|| input.events.try_recv().ok()) {
            match terminal_event(ui.app_mut(), frame, at, event) {
                None => {}
                Some(Action::Quit) => {
                    quit = true;
                    break;
                }
                Some(Action::NewSession) => {
                    let cwd = ui.app().snapshot().settings.cwd.clone();
                    if let Some(opening) =
                        trust::in_ui(&chat.client, &cwd, &mut ui, &mut input, &mut shutdown).await
                        && let Some(receiver) = chat.new_session(&mut ui, None, opening).await
                    {
                        messages = receiver;
                    }
                }
                Some(Action::ForkSession) => {
                    if let Some(receiver) = chat.fork_session(&mut ui).await {
                        messages = receiver;
                    }
                }
                Some(Action::MoveSession {
                    existing_clone,
                    target,
                    model,
                    stop_background,
                }) => {
                    chat.start_move(&mut ui, target, model, stop_background, existing_clone);
                }
                Some(Action::PickSession) => {
                    let picked = chat
                        .pick_session(&mut ui, &mut input, &mut shutdown, &mut tab)
                        .await;
                    // Not the redraws missed while the list was up, all at once.
                    tick.reset();
                    match picked {
                        Ok(ControlFlow::Break(())) => break 'run Ok(()),
                        Ok(ControlFlow::Continue(Some(receiver))) => messages = receiver,
                        Ok(ControlFlow::Continue(None)) => {}
                        Err(error) => break 'run Err(error),
                    }
                }
                Some(Action::ReturnFromHandoff(source)) => {
                    if let Some(receiver) = chat.return_from_handoff(&mut ui, &source).await {
                        messages = receiver;
                    }
                }
                Some(Action::ResolvePlan {
                    request_id,
                    plan,
                    answer,
                }) => {
                    let cwd = ui.app().snapshot().settings.cwd.clone();
                    let opening = if answer.decision == canter_protocol::PlanDecision::ClearContext
                    {
                        let Some(opening) =
                            trust::in_ui(&chat.client, &cwd, &mut ui, &mut input, &mut shutdown)
                                .await
                        else {
                            ui.app_mut()
                                .answer_failed(&request_id, "Folder was not opened");
                            continue;
                        };
                        opening
                    } else {
                        trust::Opening::default()
                    };
                    if let Some(receiver) = chat
                        .resolve_plan(&mut ui, &request_id, &plan, answer, opening)
                        .await
                    {
                        messages = receiver;
                    }
                }
                Some(Action::PickModel) => match chat.client.list_models().await {
                    Ok(models) => {
                        let data = models.data.clone();
                        ui.app_mut().set_model_list(models);
                        crate::commands::choose_model(ui.app_mut(), data);
                    }
                    Err(error) => ui
                        .app_mut()
                        .warning(&format!("Could not list models: {error}")),
                },
                Some(Action::ModelProviders(selected)) => {
                    crate::commands::choose_provider(ui.app_mut(), selected)
                }
                Some(Action::ProviderModels(provider)) => {
                    crate::commands::choose_provider_model(ui.app_mut(), provider)
                }
                Some(Action::Usage) => match chat.client.usage(Some(&chat.session)).await {
                    Ok(report) => ui.app_mut().show_usage(&report),
                    Err(error) => ui
                        .app_mut()
                        .warning(&format!("Could not read usage: {error}")),
                },
                Some(Action::BackgroundList) => {
                    match chat.client.background_commands(&chat.session).await {
                        Ok(list) => ui.app_mut().show_background(&list, now_ms()),
                        Err(error) => ui
                            .app_mut()
                            .warning(&format!("Could not list background commands: {error}")),
                    }
                }
                Some(Action::OpenAgent(id)) => {
                    let restricted = ui.app().snapshot().settings.restricted_mode == Some(true);
                    if let Some(receiver) = chat
                        .open(&mut ui, &id, "Could not open the session", restricted)
                        .await
                    {
                        messages = receiver;
                    }
                }
                Some(Action::BackgroundOutput(id)) => {
                    match chat.client.background_output(&chat.session, id).await {
                        Ok(output) => ui.app_mut().show_background_output(&output),
                        Err(error) => ui
                            .app_mut()
                            .warning(&format!("Could not read background output: {error}")),
                    }
                }
                Some(Action::BackgroundStop(id)) => {
                    match chat.client.background_stop(&chat.session, id).await {
                        Ok(list) => ui.app_mut().show_background(&list, now_ms()),
                        Err(error) => ui
                            .app_mut()
                            .warning(&format!("Could not stop background commands: {error}")),
                    }
                }
                Some(Action::ShellBackground(item_id)) => {
                    if let Err(error) = chat.client.shell_background(&chat.session, item_id).await {
                        ui.app_mut()
                            .warning(&format!("Could not move command to background: {error}"));
                    }
                }
                Some(Action::Mcp) => match chat.client.mcp().await {
                    Ok(report) => ui.app_mut().show_mcp(&report),
                    Err(error) => ui
                        .app_mut()
                        .warning(&format!("Could not read MCP status: {error}")),
                },
                Some(Action::CommandRules) => {
                    let result = chat
                        .client
                        .command_rules()
                        .await
                        .map_err(|error| error.to_string());
                    ui.app_mut().show_command_rules(result);
                }
                Some(Action::Memory) => {
                    let result = chat
                        .client
                        .memories(&chat.session)
                        .await
                        .map_err(|error| error.to_string());
                    ui.app_mut().show_memories(result);
                }
                Some(Action::DeleteMemory(params)) => {
                    match chat.client.delete_memory(&chat.session, &params).await {
                        Ok(()) => {
                            let result = chat
                                .client
                                .memories(&chat.session)
                                .await
                                .map_err(|error| error.to_string());
                            ui.app_mut().show_memories(result);
                        }
                        Err(error) => ui.app_mut().show_memories(Err(error.to_string())),
                    }
                }
                Some(Action::EditMemory(entry)) => {
                    if let Err(error) = edit_memory(&mut ui, &input, &chat.env, &entry.path).await {
                        break 'run Err(error);
                    }
                    let result = chat
                        .client
                        .memories(&chat.session)
                        .await
                        .map_err(|error| error.to_string());
                    ui.app_mut().show_memories(result);
                }
                Some(Action::OpenScheduleForm(prefill)) => {
                    match chat.client.list_schedules().await {
                        Ok(schedules) => {
                            let sample_offset = schedules
                                .data
                                .iter()
                                .find_map(|s| s.next_run_utc_offset_seconds);
                            ui.app_mut().open_schedule_form_with_timezone(
                                &prefill,
                                schedules.timezone,
                                sample_offset,
                            );
                        }
                        Err(error) => ui.app_mut().warning(&schedule_error_message(&error)),
                    }
                }
                Some(Action::CreateSchedule(params)) => {
                    match chat.client.create_schedule(&params).await {
                        Ok(response) => ui.app_mut().schedule_created(&response),
                        Err(error) => ui
                            .app_mut()
                            .show_schedule_form_error(&schedule_error_message(&error)),
                    }
                }
                Some(Action::UpdateSchedule {
                    id,
                    params,
                    return_to_list,
                }) => match chat.client.update_schedule(&id, &params).await {
                    Ok(response) => {
                        if return_to_list {
                            let loaded = load_schedules(&chat.client).await;
                            ui.app_mut().show_schedules(
                                loaded,
                                Some(format!("Updated \"{}\".", response.schedule.name)),
                            );
                        } else {
                            ui.app_mut().schedule_created(&response);
                        }
                    }
                    Err(error) => ui
                        .app_mut()
                        .show_schedule_form_error(&schedule_error_message(&error)),
                },
                Some(Action::Schedules) => {
                    let loaded = load_schedules(&chat.client).await;
                    ui.app_mut().show_schedules(loaded, None);
                }
                Some(Action::ToggleSchedulePause { id, pause }) => {
                    let res = if pause {
                        chat.client.pause_schedule(&id).await
                    } else {
                        chat.client.resume_schedule(&id).await
                    };
                    match res {
                        Ok(response) => {
                            let verb = if pause { "Paused" } else { "Resumed" };
                            let loaded = load_schedules(&chat.client).await;
                            ui.app_mut().show_schedules(
                                loaded,
                                Some(format!("{verb} \"{}\".", response.schedule.name)),
                            );
                        }
                        Err(error) => {
                            let loaded = load_schedules(&chat.client).await;
                            ui.app_mut()
                                .show_schedules(loaded, Some(schedule_error_message(&error)));
                        }
                    }
                }
                Some(Action::RunSchedule(id)) => match chat.client.run_schedule(&id).await {
                    Ok(response) => {
                        let loaded = load_schedules(&chat.client).await;
                        ui.app_mut().show_schedules(
                            loaded,
                            Some(format!("Started \"{}\".", response.run.schedule_name)),
                        );
                    }
                    Err(error) => {
                        let loaded = load_schedules(&chat.client).await;
                        ui.app_mut()
                            .show_schedules(loaded, Some(schedule_error_message(&error)));
                    }
                },
                Some(Action::DeleteSchedule(id)) => match chat.client.delete_schedule(&id).await {
                    Ok(_) => {
                        let loaded = load_schedules(&chat.client).await;
                        ui.app_mut()
                            .show_schedules(loaded, Some("Schedule deleted.".into()));
                    }
                    Err(error) => {
                        let loaded = load_schedules(&chat.client).await;
                        ui.app_mut()
                            .show_schedules(loaded, Some(schedule_error_message(&error)));
                    }
                },
                Some(Action::OpenScheduledSession(session_id)) => {
                    if let Some(receiver) = chat
                        .open(
                            &mut ui,
                            &session_id,
                            "Could not open scheduled session",
                            false,
                        )
                        .await
                    {
                        messages = receiver;
                    }
                }
                Some(action @ (Action::DeleteCommandRule(_) | Action::DeleteFileRule(_))) => {
                    let (description, result) = match action {
                        Action::DeleteCommandRule(rule) => (
                            crate::permissions::description(&rule),
                            chat.client.delete_command_rule(&rule).await,
                        ),
                        Action::DeleteFileRule(rule) => (
                            crate::permissions::file_description(&rule),
                            chat.client.delete_file_rule(&rule).await,
                        ),
                        _ => unreachable!(),
                    };
                    match result {
                        Ok(result) => {
                            ui.app_mut()
                                .information(&format!("{} {}", description, result.message));
                            let list = chat
                                .client
                                .command_rules()
                                .await
                                .map_err(|error| error.to_string());
                            ui.app_mut().show_command_rules(list);
                        }
                        Err(error) => ui.app_mut().show_command_rules(Err(error.to_string())),
                    }
                }
                Some(Action::Context) => match chat.client.context(&chat.session).await {
                    Ok(report) => ui.app_mut().show_context(&report),
                    Err(error) => ui
                        .app_mut()
                        .warning(&format!("Could not read context: {error}")),
                },
                Some(Action::Sandbox) => match chat.client.sandbox(&chat.session).await {
                    Ok(report) => ui.app_mut().show_sandbox(&report),
                    Err(error) => ui.app_mut().warning(&error.to_string()),
                },
                Some(Action::SetSandbox { enabled }) => {
                    if let Err(error) = chat.client.set_sandbox(&chat.session, enabled).await {
                        ui.app_mut().warning(&error.to_string());
                    }
                }
                Some(Action::ExternalEditor) => {
                    let temp = std::env::temp_dir();
                    if let Err(error) = edit_draft(&mut ui, &input, &chat.env, &temp).await {
                        break 'run Err(error);
                    }
                    // Not the redraws missed while the editor was open, all at once.
                    tick.reset();
                }
                Some(Action::RewindList) => match chat.client.rewind_list(&chat.session).await {
                    Ok(report) => crate::rewind::choose_turn(ui.app_mut(), report),
                    Err(error) => ui.app_mut().warning(&format!("Could not rewind: {error}")),
                },
                Some(Action::RewindMode(turn)) => crate::rewind::choose_mode(ui.app_mut(), turn),
                Some(Action::RewindPreview(params)) => {
                    match chat.client.rewind_preview(&chat.session, &params).await {
                        Ok(report) => crate::rewind::confirm(ui.app_mut(), params, report),
                        Err(error) => ui
                            .app_mut()
                            .warning(&format!("Could not preview rewind: {error}")),
                    }
                }
                Some(Action::Rewind(params)) => {
                    match chat.client.rewind(&chat.session, &params).await {
                        Ok(response) if params.rewind_conversation => {
                            ui.app_mut().rewind_draft(&response.input)
                        }
                        Ok(_) => {}
                        Err(ClientError::Server {
                            code: ErrorCode::Conflict,
                            ..
                        }) => {
                            ui.app_mut()
                                .warning("Changes since preview; review and confirm again.");
                            match chat.client.rewind_preview(&chat.session, &params).await {
                                Ok(report) => crate::rewind::confirm(ui.app_mut(), params, report),
                                Err(error) => ui
                                    .app_mut()
                                    .warning(&format!("Could not preview rewind: {error}")),
                            }
                        }
                        Err(error) => ui.app_mut().warning(&format!("Could not rewind: {error}")),
                    }
                }
                Some(Action::ListSkills) => match chat.client.list_skills(&chat.session).await {
                    Ok(skills) => ui.app_mut().show_skills(skills),
                    Err(error) => ui
                        .app_mut()
                        .warning(&format!("Could not list skills: {error}")),
                },
                Some(Action::ListRoles) => match chat.client.list_roles(&chat.session).await {
                    Ok(roles) => ui.app_mut().show_roles(&roles),
                    Err(error) => ui
                        .app_mut()
                        .warning(&format!("Could not list roles: {error}")),
                },
                Some(action) => chat.act(ui.app_mut(), action),
            }
        }
        if quit {
            break Ok(());
        }
        if let Some(note) = ui.app_mut().take_handoff() {
            let cwd = ui.app().snapshot().settings.cwd.clone();
            if let Some(opening) =
                trust::in_ui(&chat.client, &cwd, &mut ui, &mut input, &mut shutdown).await
                && let Some(receiver) = chat.new_session(&mut ui, Some(note), opening).await
            {
                messages = receiver;
            }
        }
    };
    chat.pump.abort();
    chat.cancel_btw();
    ui.app_mut().stop_status_line().await;
    leave_tab(ui.backend_mut(), &mut tab);
    result.map(|()| Some(chat.session.clone()))
}

/// A session's name from its first message: the first non-empty line, cut
/// to [`TITLE_CHARS`] characters. The session list shows it.
fn session_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut chars = line.chars();
    let title: String = chars.by_ref().take(TITLE_CHARS).collect();
    if chars.next().is_some() {
        format!("{title}…")
    } else {
        title
    }
}

async fn resume(
    client: &Client,
    id: &str,
    env: &BTreeMap<String, String>,
    update: &SessionUpdateParams,
    restricted: bool,
) -> Result<SessionSnapshot, RunError> {
    let snapshot = match client.resume_in_mode(id, env, restricted).await {
        Ok(resumed) => resumed.session,
        Err(ClientError::Server {
            code: ErrorCode::SessionNotFound,
            ..
        }) => return Err(RunError::NoSession(id.to_owned())),
        Err(error) => return Err(error.into()),
    };
    // The change arrives as a session.updated event after the snapshot.
    if *update != SessionUpdateParams::default() {
        client.update(id, update).await?;
    }
    Ok(snapshot)
}

async fn resume_location(
    client: &Client,
    id: &str,
) -> Result<(canter_protocol::SessionKind, String), RunError> {
    match client.read_session(id).await {
        Ok(response) => Ok((response.session.kind(), response.session.settings.cwd)),
        Err(ClientError::Server {
            code: ErrorCode::SessionNotFound,
            ..
        }) => Err(RunError::NoSession(id.to_owned())),
        Err(error) => Err(error.into()),
    }
}

async fn require_add_directories(client: &Client) -> Result<(), ClientError> {
    if client
        .info()
        .await?
        .features
        .unwrap_or_default()
        .iter()
        .any(|feature| feature == "addDirectories")
    {
        Ok(())
    } else {
        Err(ClientError::Protocol(client.upgrade_hint(
            "This server does not support /add-dir; run canter serve --replace and retry",
        )))
    }
}

async fn require_tags(client: &Client) -> Result<(), ClientError> {
    if client
        .info()
        .await?
        .features
        .unwrap_or_default()
        .iter()
        .any(|feature| feature == "tags")
    {
        Ok(())
    } else {
        Err(ClientError::Protocol(client.upgrade_hint(
            "This server does not support session tags; run canter serve --replace and retry",
        )))
    }
}

async fn require_fork(client: &Client) -> Result<(), ClientError> {
    if client
        .info()
        .await?
        .features
        .unwrap_or_default()
        .iter()
        .any(|feature| feature == "sessionFork")
    {
        Ok(())
    } else {
        Err(ClientError::Protocol(client.upgrade_hint(
            "This server does not support /fork; run canter serve --replace and retry",
        )))
    }
}

/// Revalidate inherited roots on the server before any initial input runs.
/// Directory rejection happens before the session is stored, so retrying it
/// cannot leave an extra session or send the initial input twice.
async fn create_with_inherited_directories(
    client: &Client,
    params: &mut SessionCreateParams,
    notices: &mut Vec<String>,
) -> Result<canter_protocol::SessionCreateResponse, ClientError> {
    if !params.tags.is_empty() {
        require_tags(client).await?;
    }
    if !params.additional_directories.is_empty()
        && !client
            .info()
            .await?
            .features
            .unwrap_or_default()
            .iter()
            .any(|feature| feature == "addDirectories")
    {
        params.additional_directories.clear();
    }
    loop {
        let response = client.create_session(params).await;
        if let Err(ClientError::Server {
            code: ErrorCode::InvalidRequest,
            message,
            ..
        }) = &response
            && let Some(index) = params.additional_directories.iter().position(|directory| {
                message.starts_with(&format!("Cannot add directory {directory:?}: "))
            })
        {
            // Match the server's directory-specific rejection only; unrelated
            // creation errors must retain their existing handling.
            params.additional_directories.remove(index);
            notices.push(format!("Skipped inherited directory: {message}"));
            continue;
        }
        return response;
    }
}

fn directory_messages(requested: usize, previous: &[String], current: &[String]) -> Vec<String> {
    if requested == 0 {
        return Vec::new();
    }
    let mut messages: Vec<_> = current
        .iter()
        .filter(|dir| !previous.contains(dir))
        .map(|dir| format!("Added directory: {dir}"))
        .collect();
    if messages.len() < requested {
        messages.push("Some requested directories are already covered by the working or additional directories; they were not added again.".into());
    }
    messages
}

async fn update_settings(
    client: &Client,
    session: &str,
    params: &SessionUpdateParams,
) -> Result<Vec<String>, ClientError> {
    if *params == SessionUpdateParams::default() {
        return Ok(Vec::new());
    }
    let previous = if params.add_directories.is_empty() {
        Vec::new()
    } else {
        require_add_directories(client).await?;
        client
            .read_session(session)
            .await?
            .session
            .settings
            .additional_directories
    };
    client.update(session, params).await?;
    if params.add_directories.is_empty() {
        return Ok(Vec::new());
    }
    let current = client
        .read_session(session)
        .await?
        .session
        .settings
        .additional_directories;
    Ok(directory_messages(
        params.add_directories.len(),
        &previous,
        &current,
    ))
}

/// Shows the session list, distinguishing dismissal from terminal shutdown.
/// Meanwhile the tab shows `tab`'s directory, idle.
async fn pick<B>(
    terminal: &mut Terminal<B>,
    input: &mut Input,
    mut picker: Picker,
    client: &Client,
    shutdown: &mut Shutdown,
    (tab, dir): (&mut TabTitle, &str),
) -> Result<Pick, RunError>
where
    B: FrameSync,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let mut requested = None;
    let mut searching: Option<
        futures_util::future::BoxFuture<
            'static,
            Result<canter_protocol::SessionSearchResponse, ClientError>,
        >,
    > = None;
    loop {
        if shutdown.requested() {
            return Ok(Pick::Exit);
        }
        let params = picker.search_params();
        if params != requested {
            requested = params.clone();
            let client = client.clone();
            // Dropping the previous future cancels its request. Only the
            // current query can supply results, even after leaving search.
            searching = params.map(|params| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    client.search_sessions(&params).await
                }) as futures_util::future::BoxFuture<'static, _>
            });
        }
        terminal
            .backend_mut()
            .begin_frame()
            .map_err(terminal_error)?;
        let drawn = terminal
            .draw(|frame| {
                let area = frame.area();
                picker.view(area.width, area.height).render(frame);
            })
            .map(drop);
        terminal.backend_mut().end_frame().map_err(terminal_error)?;
        drawn.map_err(terminal_error)?;
        let title = tab.update(TabState::Idle, dir, now_ms());
        if !title.is_empty() {
            terminal
                .backend_mut()
                .write_sequence(&title)
                .map_err(terminal_error)?;
        }
        input.frame_on_screen();
        // Keys keep flowing while the latest search request is pending.
        let event = tokio::select! {
            biased;
            _ = shutdown.wait() => return Ok(Pick::Exit),
            event = input.recv() => event,
            result = async { searching.as_mut().unwrap().await }, if searching.is_some() => {
                searching = None;
                picker.search_finished(result.map(|response| response.data).map_err(|error| error.to_string()));
                continue;
            }
        };
        match event {
            None => return Ok(Pick::Exit),
            Some((_, _, TermEvent::Key(key))) => {
                if let Some(picked) = picker.handle_key(key) {
                    if let Pick::Trash(id) = picked {
                        let result = tokio::select! {
                            biased;
                            _ = shutdown.wait() => return Ok(Pick::Exit),
                            result = client.trash_session(&id) => result,
                        };
                        match result {
                            Ok(()) => picker.trashed(&id),
                            Err(error) => picker.deletion_failed(error.to_string()),
                        }
                    } else {
                        return Ok(picked);
                    }
                }
            }
            Some((_, _, TermEvent::Paste(text))) => picker.paste(&text),
            Some(_) => {}
        }
    }
}

/// Ctrl+G: the draft in the user's editor, run on a file under `temp`. The
/// editor has the terminal to itself meanwhile: the reader leaves the keys
/// alone, and server events wait in their channel. Afterwards the whole
/// screen is drawn again. Errs only when the terminal cannot be handed over
/// or taken back.
async fn edit_draft<B>(
    ui: &mut Ui<B>,
    input: &Input,
    env: &BTreeMap<String, String>,
    temp: &std::path::Path,
) -> Result<(), RunError>
where
    B: FrameSync,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let (program, args) = match crate::editor::command(env) {
        Ok(command) => command,
        Err(reason) => {
            ui.app_mut().editor_failed(&reason, now_ms());
            return Ok(());
        }
    };
    let draft = ui.app().editor_draft();
    let _reading = input.reading.lock().await;
    ui.backend_mut().suspend().map_err(terminal_error)?;
    let edited = crate::editor::edit(&program, &args, &draft, temp).await;
    if let Some(tty) = &input.tty {
        // Typed after the editor quit, or the terminal's late answers to it:
        // not keys for canter. `tty` stays open through the call.
        unsafe { nix::libc::tcflush(tty.as_raw_fd(), nix::libc::TCIFLUSH) };
    }
    ui.backend_mut().resume().map_err(terminal_error)?;
    // Focus was not reported meanwhile; the user just closed the editor here.
    input.focused.store(true, Ordering::SeqCst);
    ui.terminal_mut().clear().map_err(terminal_error)?;
    ui.app_mut().editor_closed(edited, now_ms());
    Ok(())
}

async fn edit_memory<B>(
    ui: &mut Ui<B>,
    input: &Input,
    env: &BTreeMap<String, String>,
    path: &str,
) -> Result<(), RunError>
where
    B: FrameSync,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let (program, args) = match crate::editor::command(env) {
        Ok(command) => command,
        Err(reason) => {
            ui.app_mut().warning(&reason);
            return Ok(());
        }
    };
    let _reading = input.reading.lock().await;
    ui.backend_mut().suspend().map_err(terminal_error)?;
    let result = crate::editor::open(&program, &args, std::path::Path::new(path)).await;
    if let Some(tty) = &input.tty {
        unsafe { nix::libc::tcflush(tty.as_raw_fd(), nix::libc::TCIFLUSH) };
    }
    ui.backend_mut().resume().map_err(terminal_error)?;
    input.focused.store(true, Ordering::SeqCst);
    ui.terminal_mut().clear().map_err(terminal_error)?;
    if let Err(reason) = result {
        ui.app_mut().warning(&reason);
    }
    Ok(())
}

/// Draws a frame, then writes what goes between frames: a copy for the
/// clipboard, the tab title, a notification.
fn draw<B>(
    ui: &mut Ui<B>,
    input: &Input,
    tab: &mut TabTitle,
    notifier: &crate::notify::Notifier,
) -> Result<(), RunError>
where
    B: FrameSync,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    ui.backend_mut().begin_frame().map_err(terminal_error)?;
    let drawn = ui.render(now_ms());
    ui.backend_mut().end_frame().map_err(terminal_error)?;
    drawn.map_err(terminal_error)?;
    if let Some(sequence) = ui.app_mut().take_osc52() {
        ui.backend_mut()
            .write_sequence(&sequence)
            .map_err(terminal_error)?;
    }
    let app = ui.app();
    let title = tab.update(app.tab_state(), &app.tab_dir(), now_ms());
    if !title.is_empty() {
        ui.backend_mut()
            .write_sequence(&title)
            .map_err(terminal_error)?;
    }
    let pending = ui.app_mut().take_notifications();
    if let Some(sequence) = notifier.sequence(pending, input.focused()) {
        ui.backend_mut()
            .write_sequence(&sequence)
            .map_err(terminal_error)?;
    }
    // Only now is the frame on screen; keys that came in while it was drawn
    // were pressed on the one before.
    let frame = input.frame_on_screen();
    ui.app_mut().frame_on_screen(frame, now_ms());
    Ok(())
}

fn terminal_error<E: std::error::Error + Send + Sync + 'static>(error: E) -> RunError {
    RunError::Io(io::Error::other(error))
}

/// Empties the tab's title and mark on quitting. The terminal may be gone
/// (SIGHUP), so a failed write is let go.
fn leave_tab<B: FrameSync>(backend: &mut B, tab: &mut TabTitle) {
    let sequence = tab.leave();
    if !sequence.is_empty() {
        let _ = backend.write_sequence(&sequence);
    }
}

/// What the background tasks tell the screen.
enum Message {
    MoveProgress(String),
    MoveChoice {
        path: String,
        prompt: crate::session_move::MovePrompt,
        reply: tokio::sync::oneshot::Sender<crate::session_move::MoveDecision>,
    },
    MoveFinished {
        existing_clone: Option<String>,
        target: String,
        model: Option<String>,
        stop_background: bool,
        result: Box<Result<crate::session_move::MoveOutcome, crate::session_move::MoveFailure>>,
    },
    ScheduleEvent(canter_protocol::ScheduleEvent),
    Doctor(Result<canter_protocol::DoctorResponse, String>),
    /// `/lsp`: the servers, or `None` when the server has no `lsp` feature.
    LanguageServers(Result<Option<Vec<canter_protocol::LanguageServer>>, String>),
    /// What a stop or retry from `/lsp` returned.
    LanguageServerChanged(Result<Vec<canter_protocol::LanguageServer>, String>),
    Goal {
        response: canter_protocol::GoalResponse,
        show: bool,
        starting: bool,
    },
    GoalFailed {
        error: String,
        starting: bool,
    },
    ShellSent,
    ShellFailed {
        error: String,
        draft: Option<crate::input::InputBox>,
    },
    Btw {
        id: usize,
        event: canter_protocol::BtwEvent,
    },
    Sent {
        event_seq: u64,
        turn_id: Option<String>,
        /// Sent with Tab, `mode: steer`.
        steer: bool,
        title: String,
        input: Vec<UserInput>,
    },
    ImageSendFailed(String),
    FileUploadProgress {
        sent: u64,
        total: u64,
    },
    FileUploadFailed {
        name: String,
        error: String,
    },
    FileSendFailed(String),
    ServerInfo(canter_protocol::InfoResponse),
    Models(canter_protocol::ModelListResponse),
    Skills(Vec<canter_protocol::Skill>),
    Server(Box<Event>),
    SendFailed {
        error: String,
        draft: Option<crate::input::InputBox>,
    },
    NameFailed(String),
    Warning(String),
    Information(String),
    /// `/diff` collected the changes.
    Diff(crate::uncommitted::Changes),
    Files(canter_protocol::WorkspaceStatus),
    SandboxRefreshed {
        chooser: u64,
        report: canter_protocol::SessionSandboxResponse,
    },
    AnswerFailed {
        request_id: String,
        error: String,
    },
    AnswerLate,
    InterruptFailed {
        turn_id: String,
        connection_error: bool,
        message: String,
    },
    /// `stopped`: this request stopped the turn, retracted or not.
    Interrupted {
        turn_id: String,
        stopped: bool,
    },
    Reconnecting(String),
    Reconnected(Connected),
    /// On a sub-agent's screen: an event of the main session.
    Main(Box<Event>),
    /// The main session's sub-agents, read again.
    Agents(Vec<canter_protocol::AgentSummary>),
    /// A sub-agent's entry after the user stopped it.
    AgentUpdated(canter_protocol::AgentSummary),
    /// `/agents`: the list to show.
    AgentList(Vec<canter_protocol::AgentSummary>),
}

/// `event` came in at `at` (Unix ms) while frame `frame` was on screen.
/// Returns what the user asked for.
fn terminal_event(app: &mut App, frame: u64, at: i64, event: TermEvent) -> Option<Action> {
    match event {
        TermEvent::Key(key) => app.handle_key_on(key, frame, at),
        TermEvent::Paste(text) => {
            app.handle_paste(&text);
            None
        }
        TermEvent::Mouse(mouse) => app.handle_mouse_on(mouse, frame, at),
        _ => None,
    }
}

/// Carries out what the user asked for, without blocking the screen, except
/// for switching to another session.
struct Chat<C> {
    move_reply: Option<tokio::sync::oneshot::Sender<crate::session_move::MoveDecision>>,
    session_file: Option<crate::session_file::SessionFile>,
    connector: Arc<C>,
    client: Client,
    /// The server process `client` reaches, as [`Connected::server`].
    server: Option<String>,
    /// The session on screen.
    session: String,
    env: BTreeMap<String, String>,
    client_name: String,
    home: Option<String>,
    /// The welcome header's version line, as [`Launch::version`].
    version: String,
    status_line: Option<String>,
    /// Background tasks report here; replaced, with the receiver, when the
    /// screen switches sessions, so nothing about the session before shows.
    sender: mpsc::UnboundedSender<Message>,
    /// Forwards the session's events.
    pump: tokio::task::JoinHandle<()>,
    /// On a sub-agent's screen: forwards the main session's events.
    main_pump: Option<tokio::task::JoinHandle<()>>,
    btw: Option<(usize, tokio::task::JoinHandle<()>)>,
    file_upload: Option<tokio::task::JoinHandle<()>>,
    naming: AutoName,
}

impl<C> Drop for Chat<C> {
    fn drop(&mut self) {
        // Only managed runs can be cancelled by the outer signal deadline.
        if self.client.managed_id.is_none() {
            return;
        }
        self.pump.abort();
        if let Some(pump) = &self.main_pump {
            pump.abort();
        }
        if let Some((_, task)) = &self.btw {
            task.abort();
        }
        if let Some(task) = &self.file_upload {
            task.abort();
        }
    }
}

/// Only titles assigned by this terminal are undone. Serialize title updates
/// so a slow original PATCH cannot overwrite its clear or the next title.
struct AutoName {
    turn: Option<(String, String)>,
    clearing: Option<String>,
    eligible: bool,
    updates: mpsc::UnboundedSender<(Client, String, String)>,
}

impl AutoName {
    fn new(
        snapshot: &SessionSnapshot,
        named_first: bool,
        messages: mpsc::UnboundedSender<Message>,
    ) -> Self {
        let (updates, mut receive) = mpsc::unbounded_channel::<(Client, String, String)>();
        let session = snapshot.id.clone();
        tokio::spawn(async move {
            while let Some((client, name, expected)) = receive.recv().await {
                let result = async {
                    // Recheck the connected server; it may have been replaced.
                    let conditional = client
                        .info()
                        .await?
                        .features
                        .unwrap_or_default()
                        .iter()
                        .any(|feature| feature == "conditionalName");
                    client
                        .update(
                            &session,
                            &SessionUpdateParams {
                                name: Some(name),
                                expected_name: conditional.then_some(expected),
                                ..Default::default()
                            },
                        )
                        .await
                }
                .await;
                if let Err(error) = result {
                    let _ = messages.send(Message::NameFailed(error.to_string()));
                }
            }
        });
        Self {
            turn: if named_first {
                snapshot
                    .turns
                    .first()
                    .zip(snapshot.settings.name.as_ref())
                    .map(|(turn, name)| (turn.id.clone(), name.clone()))
            } else {
                None
            },
            clearing: None,
            eligible: snapshot.settings.name.is_none()
                && snapshot.turns.is_empty()
                && snapshot.queued_inputs.is_empty(),
            updates,
        }
    }

    fn sent(
        &mut self,
        snapshot: &SessionSnapshot,
        client: &Client,
        seq: u64,
        turn_id: Option<String>,
        title: String,
    ) {
        let Some(turn) = turn_id else {
            return;
        };
        // Hooks can start this turn with empty input and fill it in later.
        let first = snapshot
            .turns
            .iter()
            .find(|first| !first.input.is_empty() || first.id == turn);
        // A delayed input reply may arrive after this turn was retracted.
        if !self.eligible
            || first.is_some_and(|first| first.id != turn)
            || (seq <= snapshot.last_event_seq && first.is_none())
            || snapshot
                .settings
                .name
                .as_ref()
                .is_some_and(|name| Some(name) != self.clearing.as_ref())
        {
            return;
        }
        self.eligible = false;
        self.turn = Some((turn, title.clone()));
        self.clearing = None;
        let _ = self.updates.send((client.clone(), title, String::new()));
    }

    fn retracted(&mut self, turn: &str, snapshot: &SessionSnapshot, client: &Client) {
        if self.turn.as_ref().is_some_and(|(id, _)| id == turn) {
            let (_, title) = self.turn.take().expect("named turn");
            // Do not clear a name explicitly replaced by another client.
            self.eligible = snapshot
                .settings
                .name
                .as_ref()
                .is_none_or(|name| *name == title);
            if self.eligible {
                self.clearing = Some(title.clone());
                let _ = self.updates.send((client.clone(), String::new(), title));
            }
        }
    }
}

impl<C: Connector> Chat<C> {
    async fn resolve_plan<B: Backend>(
        &mut self,
        ui: &mut Ui<B>,
        request_id: &str,
        plan: &str,
        answer: canter_protocol::PlanAnswer,
        opening: trust::Opening,
    ) -> Option<mpsc::UnboundedReceiver<Message>> {
        let params = RequestResolveParams {
            execpolicy_amendment: None,
            plan: Some(answer.clone()),
            decision: None,
            feedback: None,
            answer: None,
            client_name: self.client_name.clone(),
        };
        match self
            .client
            .resolve(
                ui.app().snapshot().request_session(request_id),
                request_id,
                &params,
            )
            .await
        {
            Ok(response) if response.already_resolved => {
                ui.app_mut().answer_late();
                return None;
            }
            Ok(_) => {}
            Err(error) => {
                ui.app_mut().answer_failed(request_id, &error.to_string());
                return None;
            }
        }
        if answer.decision != canter_protocol::PlanDecision::ClearContext {
            return None;
        }
        if ui.app().snapshot().request_session(request_id) != self.session {
            return None;
        }
        let turn_id = ui
            .app()
            .snapshot()
            .pending_requests
            .iter()
            .find(|request| request.id == request_id)?
            .turn_id
            .clone();
        let (drafts, draft) = ui.app().plan_handoff_drafts(&turn_id);
        let (inputs, missing_images) = match self
            .plan_withdrawn_inputs(&turn_id, ui.app().snapshot().last_event_seq, drafts)
            .await
        {
            Ok(restored) => restored,
            Err(error) => {
                ui.app_mut().warning(&format!(
                    "Could not recover the original session's withdrawn input: {error}"
                ));
                return None;
            }
        };
        let settings = &ui.app().snapshot().settings;
        let checklist = if settings.plan_enabled != Some(false) {
            " First call update_plan to turn the plan's steps into a checklist, then implement and update each step as it is completed."
        } else {
            ""
        };
        let mut params = SessionCreateParams {
            sandbox_disabled: false,
            restricted_mode: opening.restricted,
            tags: settings.tags.clone(),
            additional_directories: settings.additional_directories.clone(),
            workspace: canter_protocol::CreateWorkspace::for_kind(
                ui.app().snapshot().kind(),
                settings.cwd.clone(),
                answer.approval_policy,
            ),
            env: Some(self.env.clone()),
            model: settings.model.clone(),
            reasoning_effort: (settings.reasoning_effort
                != canter_protocol::ReasoningEffort::Unknown)
                .then_some(settings.reasoning_effort),
            input: Some(vec![UserInput::Text {
                text: format!("Implement this plan and verify the result.{checklist}\n\n{plan}"),
            }]),
            name: None,
            client_name: self.client_name.clone(),
        };
        let failed = "Could not start the plan in a new session";
        let mut notices = Vec::new();
        let receiver = match create_with_inherited_directories(
            &self.client,
            &mut params,
            &mut notices,
        )
        .await
        {
            Ok(created) => self.show(ui, created.session, failed).await,
            Err(error) => {
                ui.app_mut().warning(&format!(
                    "{failed}: {error}. The complete plan is retained in this conversation."
                ));
                None
            }
        };
        for notice in notices {
            ui.app_mut().warning(&notice);
        }
        opening.report(ui.app_mut());
        ui.app_mut()
            .restore_plan_draft(draft, inputs, missing_images);
        receiver
    }

    async fn plan_withdrawn_inputs(
        &self,
        turn_id: &str,
        after: u64,
        mut drafts: crate::retract::Drafts,
    ) -> Result<(Vec<Vec<UserInput>>, bool), ClientError> {
        let mut stream = self.client.subscribe(&self.session, after).await?;
        while let Some(event) = stream.next().await {
            let event = event?;
            drafts.event(&event);
            if matches!(&event.payload, canter_protocol::EventPayload::TurnCompleted { turn } if turn.id == turn_id)
            {
                return Ok(drafts.take_restored().unwrap_or_default());
            }
        }
        Err(ClientError::Protocol(
            "original session event stream ended before the turn completed".into(),
        ))
    }
    /// `/new`: a session with the directory, model and permission mode of the
    /// one on screen, shown in its place. The one before stays open on the
    /// server. Returns where the new session's events come in.
    async fn new_session<B: Backend>(
        &mut self,
        ui: &mut Ui<B>,
        handoff: Option<String>,
        opening: trust::Opening,
    ) -> Option<mpsc::UnboundedReceiver<Message>> {
        let settings = &ui.app().snapshot().settings;
        let mut params = SessionCreateParams {
            sandbox_disabled: false,
            restricted_mode: opening.restricted,
            tags: settings.tags.clone(),
            additional_directories: settings.additional_directories.clone(),
            workspace: canter_protocol::CreateWorkspace::for_kind(
                ui.app().snapshot().kind(),
                settings.cwd.clone(),
                settings.approval_policy,
            ),
            env: Some(self.env.clone()),
            model: settings.model.clone(),
            reasoning_effort: (settings.reasoning_effort
                != canter_protocol::ReasoningEffort::Unknown)
                .then_some(settings.reasoning_effort),
            input: None,
            name: None,
            client_name: self.client_name.clone(),
        };
        let failed = "Could not start a new session";
        let mut notices = Vec::new();
        let mut response =
            create_with_inherited_directories(&self.client, &mut params, &mut notices).await;
        let mut previous_model = None;
        if handoff.is_none()
            && matches!(&response, Err(ClientError::Server { code: ErrorCode::InvalidRequest, message, .. })
            if message == "model is not in the configured model list")
        {
            previous_model = Some(std::mem::take(&mut params.model));
            response =
                create_with_inherited_directories(&self.client, &mut params, &mut notices).await;
        }
        match response {
            Ok(created) => {
                let notice = previous_model.map(|model| {
                    format!(
                        "Model {model} is no longer available; new session uses default model {}.",
                        created.session.settings.model
                    )
                });
                let source = self.session.clone();
                let receiver = self.show(ui, created.session, failed).await?;
                if let Some(note) = handoff {
                    ui.app_mut().handoff_draft(&source, &note);
                }
                if let Some(notice) = notice {
                    ui.app_mut().warning(&notice);
                }
                for notice in notices {
                    ui.app_mut().warning(&notice);
                }
                opening.report(ui.app_mut());
                Some(receiver)
            }
            Err(error) => {
                ui.app_mut().warning(&format!("{failed}: {error}"));
                None
            }
        }
    }

    /// `/fork`: switch only after both creation and subscription succeed.
    async fn fork_session<B: Backend>(
        &mut self,
        ui: &mut Ui<B>,
    ) -> Option<mpsc::UnboundedReceiver<Message>> {
        let failed = "Could not fork this session";
        let params = canter_protocol::SessionResumeParams {
            sandbox_disabled: false,
            env: Some(self.env.clone()),
            restricted_mode: ui.app().snapshot().settings.restricted_mode == Some(true),
        };
        let response = async {
            require_fork(&self.client).await?;
            self.client.fork_session(&self.session, &params).await
        }
        .await;
        match response {
            Ok(created) => {
                let receiver = self.show(ui, created.session, failed).await?;
                ui.app_mut()
                    .warning("Session forked. The original session is still available in /resume.");
                Some(receiver)
            }
            Err(error) => {
                ui.app_mut().warning(&format!("{failed}: {error}"));
                None
            }
        }
    }

    fn start_move<B: Backend>(
        &self,
        ui: &mut Ui<B>,
        target: String,
        model: Option<String>,
        stop_background: bool,
        existing_clone: Option<String>,
    ) {
        if ui.app().snapshot().parent.is_some() {
            ui.app_mut()
                .warning("Move the parent session instead of a sub-agent.");
            return;
        }
        let session_id = self.session.clone();
        let source = self.client.clone();
        let connector = self.connector.clone();
        let sender = self.sender.clone();
        ui.app_mut()
            .set_move_status(Some(format!("Connecting to {target}…")));
        tokio::spawn(async move {
            let connected = match connector.connect_target(&target).await {
                Ok(connected) => connected,
                Err(error) => {
                    let _ = sender.send(Message::MoveFinished {
                        existing_clone,
                        target,
                        model,
                        stop_background,
                        result: Box::new(Err(crate::session_move::MoveFailure {
                            step: crate::session_move::MoveStep::Connect,
                            message: error.to_string(),
                            reason: None,
                            available_models: Vec::new(),
                            background_commands: Vec::new(),
                            reclaimed: false,
                        })),
                    });
                    return;
                }
            };
            let (target_client, source_name, target_name) = connected;
            let request = crate::session_move::MoveRequest {
                session_id,
                source_name,
                target_name: target_name.clone(),
                existing_clone: existing_clone.clone(),
                model_override: model.clone(),
                stop_background_commands: stop_background,
            };
            let progress_sender = sender.clone();
            let choice_sender = sender.clone();
            let result = crate::session_move::move_session_with_prompt(
                &source,
                &target_client,
                request,
                move |progress| {
                    let _ = progress_sender.send(Message::MoveProgress(progress.to_string()));
                },
                move |path, prompt| {
                    let choice_sender = choice_sender.clone();
                    async move {
                        let (reply, answer) = tokio::sync::oneshot::channel();
                        let _ = choice_sender.send(Message::MoveChoice {
                            path,
                            prompt,
                            reply,
                        });
                        answer
                            .await
                            .unwrap_or(crate::session_move::MoveDecision::Cancel)
                    }
                },
            )
            .await;
            let _ = sender.send(Message::MoveFinished {
                existing_clone,
                target: target_name,
                model,
                stop_background,
                result: Box::new(result),
            });
        });
    }

    /// `/resume`: the session list in the screen's place; the session picked
    /// is shown instead of the one before, which stays open on the server.
    /// Esc goes back to the session on screen. Returns where the picked
    /// session's events come in.
    async fn pick_session<B>(
        &mut self,
        ui: &mut Ui<B>,
        input: &mut Input,
        shutdown: &mut Shutdown,
        tab: &mut TabTitle,
    ) -> Result<ControlFlow<(), Option<mpsc::UnboundedReceiver<Message>>>, RunError>
    where
        B: FrameSync,
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        let sessions = match self.client.list_sessions().await {
            Ok(sessions) => sessions,
            Err(error) => {
                ui.app_mut()
                    .warning(&format!("Could not list the sessions: {error}"));
                return Ok(ControlFlow::Continue(None));
            }
        };
        let cwd = if self.client.is_remote() {
            self.client.remote_cwd.clone().unwrap_or_default()
        } else {
            ui.app().snapshot().settings.cwd.clone()
        };
        let picker = Picker::for_kind(ui.app().snapshot().kind(), sessions, cwd, self.home.clone());
        let dir = ui.app().tab_dir();
        let tab = (tab, dir.as_str());
        let id = match pick(
            ui.terminal_mut(),
            input,
            picker,
            &self.client,
            shutdown,
            tab,
        )
        .await?
        {
            Pick::Open(id) if id != self.session => id,
            Pick::Exit => return Ok(ControlFlow::Break(())),
            _ => return Ok(ControlFlow::Continue(None)),
        };
        let (_, cwd) = resume_location(&self.client, &id).await?;
        let Some(opening) = trust::in_ui(&self.client, &cwd, ui, input, shutdown).await else {
            return Ok(ControlFlow::Continue(None));
        };
        let receiver = self
            .open(ui, &id, "Could not resume the session", opening.restricted)
            .await;
        opening.report(ui.app_mut());
        Ok(ControlFlow::Continue(receiver))
    }

    /// Esc twice after `/handoff`: back to `source`, the session the note
    /// came from, as if picked from `/resume`. When that fails, the new
    /// session and its note stay.
    async fn return_from_handoff<B: Backend>(
        &mut self,
        ui: &mut Ui<B>,
        source: &str,
    ) -> Option<mpsc::UnboundedReceiver<Message>> {
        self.open(
            ui,
            source,
            "Could not return to the original session",
            false,
        )
        .await
    }

    /// Shows session `id`, open on the server, in place of the one on
    /// screen. When that fails, the screen stays and says why after `failed`.
    async fn open<B: Backend>(
        &mut self,
        ui: &mut Ui<B>,
        id: &str,
        failed: &str,
        restricted: bool,
    ) -> Option<mpsc::UnboundedReceiver<Message>> {
        let update = SessionUpdateParams::default();
        match resume(&self.client, id, &self.env, &update, restricted).await {
            Ok(snapshot) => self.show(ui, snapshot, failed).await,
            Err(RunError::Client(error)) if error.is_session_moved() => {
                match self.client.read_session(id).await {
                    Ok(read) => self.show(ui, read.session, failed).await,
                    Err(read_error) => {
                        ui.app_mut().warning(&format!("{failed}: {read_error}"));
                        None
                    }
                }
            }
            Err(error) => {
                ui.app_mut().warning(&format!("{failed}: {error}"));
                None
            }
        }
    }

    /// Shows `snapshot`'s session in place of the one on screen, following
    /// its events from the snapshot on. When that fails, the screen stays
    /// and says why after `failed`.
    async fn show<B: Backend>(
        &mut self,
        ui: &mut Ui<B>,
        snapshot: SessionSnapshot,
        failed: &str,
    ) -> Option<mpsc::UnboundedReceiver<Message>> {
        let app = match app_for_client(&self.client, snapshot, self.home.clone(), &self.env).await {
            Ok(app) => app,
            Err(error) => {
                ui.app_mut().warning(&format!("{failed}: {error}"));
                return None;
            }
        };
        let snapshot = app.snapshot();
        let stream = match self
            .client
            .subscribe(&snapshot.id, snapshot.last_event_seq)
            .await
        {
            Ok(stream) => stream,
            Err(error) => {
                ui.app_mut().warning(&format!("{failed}: {error}"));
                return None;
            }
        };
        let (sender, messages) = mpsc::unbounded_channel();
        self.pump.abort();
        self.cancel_btw();
        if let Some(task) = self.file_upload.take() {
            task.abort();
        }
        self.pump = tokio::spawn(pump(
            self.connector.clone(),
            stream,
            self.server.clone(),
            app.schedule_inbox_client(),
            snapshot.id.clone(),
            self.env.clone(),
            sender.clone(),
        ));
        self.sender = sender;
        self.session = snapshot.id.clone();
        self.naming = AutoName::new(snapshot, false, self.sender.clone());
        let viewing_child = snapshot
            .parent
            .as_ref()
            .is_some_and(|parent| parent.session_id == ui.app().main_session());
        let publication = match self.session_file.as_mut() {
            Some(file) if !viewing_child => {
                Some(publish_session(file, &self.client, snapshot).await)
            }
            _ => None,
        };
        let app = app
            .with_client_name(self.client_name.clone())
            .with_welcome(self.version.clone())
            .with_status_line(self.status_line.clone(), self.env.clone())
            .with_bar_from(ui.app())
            .with_tips_from(ui.app())
            .with_steering_from(ui.app())
            .with_input_history_from(ui.app_mut());
        *ui.app_mut() = app;
        if let Some(Err(error)) = publication {
            ui.app_mut().warning(&error.to_string());
        }
        if let Ok(models) = self.client.list_models().await {
            ui.app_mut().set_model_list(models);
        }
        match self.client.list_skills(&self.session).await {
            Ok(skills) => ui.app_mut().set_skills(skills),
            Err(error) => ui
                .app_mut()
                .warning(&format!("Could not load skill commands: {error}")),
        }
        self.follow_main(ui).await;
        Some(messages)
    }

    /// The main session's sub-agents, for the row above the input box. On
    /// a sub-agent's screen, also the main session, whose events then come
    /// in alongside this one's, for its approvals and the list. A server
    /// without sub-agents leaves the row out.
    async fn follow_main<B: Backend>(&mut self, ui: &mut Ui<B>) {
        if let Some(pump) = self.main_pump.take() {
            pump.abort();
        }
        let main = ui.app().main_session().to_owned();
        if main != self.session {
            let followed = async {
                let snapshot = self.client.read_session(&main).await?.session;
                let stream = self
                    .client
                    .subscribe(&main, snapshot.last_event_seq)
                    .await?;
                Ok::<_, ClientError>((snapshot, stream))
            }
            .await;
            match followed {
                Ok((snapshot, stream)) => {
                    self.main_pump = Some(tokio::spawn(main_pump(
                        self.connector.clone(),
                        stream,
                        main.clone(),
                        self.sender.clone(),
                    )));
                    ui.app_mut().set_main(snapshot);
                }
                Err(error) => ui
                    .app_mut()
                    .warning(&format!("Could not follow the main session: {error}")),
            }
        }
        if let Ok(list) = self.client.agents(&main).await {
            ui.app_mut().set_agents(list.data);
        }
    }

    fn message<B: Backend>(&mut self, ui: &mut Ui<B>, message: Message) -> bool {
        let app = ui.app_mut();
        match message {
            Message::ScheduleEvent(event) => app.schedule_event(&event),
            Message::Doctor(result) => app.show_doctor(result),
            Message::Goal {
                response,
                show,
                starting,
            } => {
                if starting && app.goal_sent() {
                    self.act(app, Action::Goal(crate::GoalCommand::Pause));
                }
                if show {
                    app.show_goal(response.goal.as_ref());
                }
            }
            Message::GoalFailed { error, starting } => {
                if starting {
                    app.goal_sent();
                }
                app.warning(&format!("Could not change the goal: {error}"));
            }
            Message::LanguageServers(Ok(Some(servers))) => app.show_language_servers(servers),
            Message::LanguageServers(Ok(None)) => app.language_servers_unsupported(),
            Message::LanguageServers(Err(error)) => {
                app.warning(&format!("Could not list language servers: {error}"))
            }
            Message::LanguageServerChanged(result) => app.language_server_result(result),
            Message::ShellSent => app.shell_sent(),
            Message::ShellFailed { error, draft } => app.shell_failed(&error, draft),
            Message::Btw { id, event } => {
                if matches!(
                    event,
                    canter_protocol::BtwEvent::Completed
                        | canter_protocol::BtwEvent::Cancelled
                        | canter_protocol::BtwEvent::Error { .. }
                ) && self.btw.as_ref().is_some_and(|(active, _)| *active == id)
                {
                    self.btw.take();
                }
                app.btw_event(id, event);
            }
            Message::Sent {
                event_seq,
                turn_id,
                title,
                input,
                steer,
            } => {
                self.file_upload = None;
                if steer {
                    app.steer_sent(event_seq, turn_id.is_some());
                }
                self.naming
                    .sent(app.snapshot(), &self.client, event_seq, turn_id, title);
                app.input_sent(event_seq, input);
            }
            Message::ImageSendFailed(error) => app.image_send_failed(&error),
            Message::FileUploadProgress { sent, total } => app.file_upload_progress(sent, total),
            Message::FileUploadFailed { name, error } => {
                self.file_upload = None;
                app.file_upload_failed(&name, &error);
            }
            Message::FileSendFailed(error) => {
                self.file_upload = None;
                app.file_send_failed(&error);
            }
            Message::ServerInfo(info) => app.set_server_info(&info),
            Message::Models(models) => app.set_model_list(models),
            Message::Skills(skills) => app.set_skills(skills),
            Message::Server(event) => {
                if let canter_protocol::EventPayload::TurnRetracted { turn_id } = &event.payload {
                    self.naming.retracted(turn_id, app.snapshot(), &self.client);
                }
                app.apply_event(&event, now_ms());
                if matches!(
                    event.payload,
                    canter_protocol::EventPayload::SessionSandboxUpdated { .. }
                        | canter_protocol::EventPayload::SessionUpdated { .. }
                ) && let Some(chooser) = app.sandbox_popup()
                {
                    let client = self.client.clone();
                    let session = self.session.clone();
                    let sender = self.sender.clone();
                    tokio::spawn(async move {
                        if let Ok(report) = client.sandbox(&session).await {
                            let _ = sender.send(Message::SandboxRefreshed { chooser, report });
                        }
                    });
                }
            }
            Message::SendFailed { error, draft } => app.text_send_failed(&error, draft),
            Message::NameFailed(error) => {
                app.warning(&format!("Could not name the session: {error}"))
            }
            Message::MoveChoice {
                path,
                prompt,
                reply,
            } => {
                self.move_reply = Some(reply);
                use crate::commands::{CHOOSE, Choice, Chooser};
                use crate::session_move::{MoveDecision, MovePrompt};
                let (title, no, yes) = match prompt {
                    MovePrompt::Directory => (
                        "Confirm target directory",
                        "Stay on the source server",
                        "Move to this directory",
                    ),
                    MovePrompt::NewWorktree => (
                        "The original workspace changed",
                        "Stay on the source server",
                        "Move into a new worktree",
                    ),
                    MovePrompt::WorkConflict(text) => (text.title, text.keep, text.apply),
                };
                let mut choices = vec![
                    Choice {
                        label: no.into(),
                        about: String::new(),
                        action: Action::MoveDecision(MoveDecision::Keep),
                    },
                    Choice {
                        label: yes.into(),
                        about: String::new(),
                        action: Action::MoveDecision(MoveDecision::Apply),
                    },
                ];
                if matches!(prompt, MovePrompt::WorkConflict(_)) {
                    choices.push(Choice {
                        label: "Keep the target state for all remaining paths".into(),
                        about: String::new(),
                        action: Action::MoveDecision(MoveDecision::KeepRemaining),
                    });
                }
                app.choose(Chooser {
                    title,
                    detail: path,
                    back: Some(Action::MoveDecision(MoveDecision::Cancel)),
                    keys: CHOOSE,
                    selected: 0,
                    choices,
                });
            }
            Message::MoveProgress(text) => app.set_move_status(Some(text)),
            Message::MoveFinished {
                existing_clone,
                target,
                model,
                stop_background,
                result,
            } => {
                app.set_move_status(None);
                match *result {
                    Ok(outcome) => {
                        let cmd = crate::session_move::continue_command(
                            &outcome.session_id,
                            &outcome.target_name,
                        );
                        let verb = if outcome.move_back {
                            "Moved session back to"
                        } else {
                            "Moved session to"
                        };
                        app.information(&format!(
                            "{verb} {}. Continue with: {cmd}",
                            outcome.target_name
                        ));
                        for warning in outcome.warnings {
                            app.warning(&warning);
                        }
                    }
                    Err(failure) => {
                        if failure.reason == Some(canter_protocol::MoveReason::ModelUnavailable)
                            && !failure.available_models.is_empty()
                        {
                            app.choose_move_model(
                                existing_clone,
                                target,
                                stop_background,
                                failure.message,
                                failure.available_models,
                            );
                        } else if failure.reason
                            == Some(canter_protocol::MoveReason::BackgroundCommands)
                            && !failure.background_commands.is_empty()
                            && !stop_background
                        {
                            app.choose_move_stop_background(
                                existing_clone,
                                target,
                                model,
                                failure.background_commands,
                            );
                        } else {
                            app.warning(&failure.to_string());
                        }
                    }
                }
            }
            Message::Warning(message) => app.warning(&message),
            Message::Information(message) => app.information(&message),
            Message::Diff(changes) => app.show_diff(changes),
            Message::Files(status) => app.show_files(status),
            Message::SandboxRefreshed { chooser, report } => app.refresh_sandbox(chooser, report),
            Message::AnswerFailed { request_id, error } => app.answer_failed(&request_id, &error),
            Message::AnswerLate => app.answer_late(),
            Message::InterruptFailed {
                turn_id,
                connection_error,
                message,
            } => app.interrupt_failed(&turn_id, connection_error, &message),
            Message::Interrupted { turn_id, stopped } => app.interrupt_finished(&turn_id, stopped),
            Message::Reconnecting(reason) => app.reconnecting(&reason),
            Message::Reconnected(connected) => {
                self.client = connected.client;
                app.reconnect_workspace(self.client.clone());
                self.server = connected.server;
                app.reconnected();
                if let Some(file) = &self.session_file
                    && let Err(error) = file.rewrite()
                {
                    app.warning(&error);
                }
                if let Some(warning) = connected.warning {
                    app.warning(&warning);
                }
                // Agents and server capabilities may have changed while the stream was down.
                let (client, sender) = (self.client.clone(), self.sender.clone());
                let main = app.main_session().to_owned();
                tokio::spawn(async move {
                    if client.is_remote()
                        && let Ok(info) = client.info().await
                    {
                        let _ = sender.send(Message::ServerInfo(info));
                    }
                    if let Ok(list) = client.agents(&main).await {
                        let _ = sender.send(Message::Agents(list.data));
                    }
                });
            }
            Message::Main(event) => app.apply_main_event(&event),
            Message::Agents(list) => app.set_agents(list),
            Message::AgentUpdated(agent) => app.agent_updated(agent),
            Message::AgentList(list) => app.show_agents(list),
        }
        false
    }

    fn cancel_btw(&mut self) {
        if let Some((_, task)) = self.btw.take() {
            task.abort();
        }
    }

    fn act(&mut self, app: &mut App, action: Action) {
        let client = self.client.clone();
        let session = self.session.clone();
        let sender = self.sender.clone();
        let lsp_retry = matches!(action, Action::LanguageServerRetry(_));
        match action {
            Action::Doctor => {
                app.start_doctor();
                let version = self.version.clone();
                tokio::spawn(async move {
                    let result = client
                        .doctor(&version)
                        .await
                        .map_err(|error| error.to_string());
                    let _ = sender.send(Message::Doctor(result));
                });
            }
            Action::Goal(command) => {
                let starting = matches!(
                    command,
                    crate::GoalCommand::Set(_) | crate::GoalCommand::Resume
                );
                if starting {
                    app.goal_sending();
                }
                tokio::spawn(async move {
                    let result = async {
                        let info = client.info().await?;
                        if !info.features.unwrap_or_default().iter().any(|feature| feature == "goals") {
                            return Err(ClientError::Protocol(client.upgrade_hint("This server does not support /goal; run canter serve --replace and retry")));
                        }
                        client.goal(&session, &command).await
                    }.await;
                    let message = match result {
                        Ok(response) => Message::Goal {
                            response,
                            show: command == crate::GoalCommand::Read,
                            starting,
                        },
                        Err(error) => Message::GoalFailed {
                            error: error.to_string(),
                            starting,
                        },
                    };
                    let _ = sender.send(message);
                });
            }
            Action::LanguageServers => {
                tokio::spawn(async move {
                    let result = async {
                        let info = client.info().await?;
                        if !info
                            .features
                            .unwrap_or_default()
                            .iter()
                            .any(|feature| feature == "lsp")
                        {
                            return Ok(None);
                        }
                        Ok(Some(client.language_servers(&session).await?.data))
                    }
                    .await
                    .map_err(|error: ClientError| error.to_string());
                    let _ = sender.send(Message::LanguageServers(result));
                });
            }
            Action::LanguageServerStop(server) | Action::LanguageServerRetry(server) => {
                tokio::spawn(async move {
                    let result = client
                        .language_server_control(&session, &server, lsp_retry)
                        .await
                        .map(|list| list.data)
                        .map_err(|error| error.to_string());
                    let _ = sender.send(Message::LanguageServerChanged(result));
                });
            }
            Action::Export(to) => app.export(to, crate::now_ms()),
            Action::Diff => {
                tokio::spawn(async move {
                    let changes = crate::uncommitted::collect(&client, &session).await;
                    let _ = sender.send(Message::Diff(changes));
                });
            }
            Action::Files => {
                tokio::spawn(async move {
                    let status = client
                        .workspace_status(&session)
                        .await
                        .unwrap_or_else(|error| canter_protocol::WorkspaceStatus::Unavailable {
                            reason: error.to_string(),
                        });
                    let _ = sender.send(Message::Files(status));
                });
            }
            Action::Review(target) => {
                let client_name = self.client_name.clone();
                tokio::spawn(async move {
                    let result = async {
                        let info = client.info().await.map_err(|e| e.to_string())?;
                        if !info.features.as_ref().is_some_and(|features| features.iter().any(|feature| feature == "review")) {
                            return Err(client.upgrade_hint("The running server cannot enforce read-only review; run canter serve --replace and try again"));
                        }
                        let params =
                            crate::review::prepare(&client, &session, &target, &client_name).await?;
                        client
                            .send_input(&session, &params)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok::<_, String>(())
                    }
                    .await;
                    if let Err(error) = result {
                        let _ = sender.send(Message::Warning(error));
                    }
                });
            }
            action @ (Action::Btw { .. } | Action::Handoff { .. }) => {
                let (id, question, handoff) = match action {
                    Action::Btw { id, question } => (id, question, false),
                    Action::Handoff { id, direction } => (id, direction, true),
                    _ => unreachable!(),
                };
                let task = tokio::spawn(async move {
                    use canter_protocol::BtwEvent;
                    let result: Result<(), ClientError> = async {
                        let mut stream = if handoff {
                            client.handoff(&session, question).await?
                        } else {
                            client.btw(&session, question).await?
                        };
                        while let Some(event) = stream.next().await {
                            let event = event?;
                            let done = matches!(
                                event,
                                BtwEvent::Completed | BtwEvent::Cancelled | BtwEvent::Error { .. }
                            );
                            if sender.send(Message::Btw { id, event }).is_err() || done {
                                return Ok(());
                            }
                        }
                        Err(ClientError::Protocol(
                            if handoff {
                                "handoff connection ended before the note finished"
                            } else {
                                "btw connection ended before the answer finished"
                            }
                            .into(),
                        ))
                    }
                    .await;
                    if let Err(error) = result {
                        let _ = sender.send(Message::Btw {
                            id,
                            event: BtwEvent::Error {
                                message: error.to_string(),
                            },
                        });
                    }
                });
                self.btw = Some((id, task));
            }
            Action::CancelBtw { id } => {
                if self.btw.as_ref().is_some_and(|(active, _)| *active == id) {
                    self.cancel_btw();
                }
            }
            Action::ShellCommand(command) => {
                let draft = app.take_text_draft();
                tokio::spawn(async move {
                    let params = canter_protocol::SessionShellCommandParams {
                        command,
                        timeout_ms: None,
                    };
                    let message = match client.shell_command(&session, &params).await {
                        Ok(_) => Message::ShellSent,
                        Err(error) => Message::ShellFailed {
                            error: error.to_string(),
                            draft,
                        },
                    };
                    let _ = sender.send(message);
                });
            }
            Action::SendFiles {
                text,
                mut input,
                files,
                steer,
            } => {
                let title = session_title(&text);
                let from_suggestion = app.take_suggestion_origin();
                let client_name = self.client_name.clone();
                app.input_sending();
                if let Some(task) = self.file_upload.take() {
                    task.abort();
                }
                self.file_upload = Some(tokio::spawn(async move {
                    use std::sync::atomic::{AtomicU64, Ordering};

                    let total: u64 = files.iter().map(|file| file.size).sum();
                    let uploaded_so_far = Arc::new(AtomicU64::new(0));
                    let mut paths = Vec::with_capacity(files.len());
                    for file in &files {
                        let base = uploaded_so_far.load(Ordering::Relaxed);
                        let progress_sent = uploaded_so_far.clone();
                        let progress_sender = sender.clone();
                        let last_reported = Arc::new(AtomicU64::new(base));
                        let uploaded = client
                            .upload_session_file(&session, &file.path, &file.name, move |delta| {
                                let now = progress_sent.fetch_add(delta, Ordering::Relaxed) + delta;
                                let prev = last_reported.load(Ordering::Relaxed);
                                if now.saturating_sub(prev) >= 64 * 1024 || now >= total {
                                    last_reported.store(now, Ordering::Relaxed);
                                    let _ = progress_sender.send(Message::FileUploadProgress {
                                        sent: now.min(total),
                                        total,
                                    });
                                }
                            })
                            .await;
                        match uploaded {
                            Ok(uploaded) => {
                                let finished = base.saturating_add(uploaded.size_bytes);
                                uploaded_so_far.store(finished, Ordering::Relaxed);
                                let shown_total = total.max(finished);
                                let _ = sender.send(Message::FileUploadProgress {
                                    sent: finished.min(shown_total),
                                    total: shown_total,
                                });
                                paths.push(uploaded.path);
                            }
                            Err(error) => {
                                let _ = sender.send(Message::FileUploadFailed {
                                    name: file.name.clone(),
                                    error: crate::attachments::upload_error_reason(&error),
                                });
                                return;
                            }
                        }
                    }
                    crate::attachments::append_attached_files(&mut input, &paths);
                    let params = SessionInputParams {
                        from_suggestion,
                        non_interactive: false,
                        approval_policy: None,
                        review: None,
                        input,
                        mode: if steer {
                            InputMode::Steer
                        } else {
                            InputMode::Queue
                        },
                        client_name,
                    };
                    match client.send_input(&session, &params).await {
                        Ok(response) => {
                            let _ = sender.send(Message::Sent {
                                event_seq: response.event_seq,
                                turn_id: response.turn_id,
                                title,
                                input: params.input,
                                steer,
                            });
                        }
                        Err(error) => {
                            let _ = sender.send(Message::FileSendFailed(error.to_string()));
                        }
                    }
                }));
            }
            action @ (Action::Send(_)
            | Action::SendInput { .. }
            | Action::SendImages { .. }
            | Action::Steer { .. }) => {
                let steer = matches!(&action, Action::Steer { .. });
                let has_images = match &action {
                    Action::SendImages { .. } => true,
                    Action::SendInput { input, .. } | Action::Steer { input, .. } => input
                        .iter()
                        .any(|part| matches!(part, UserInput::LocalImage { .. })),
                    _ => false,
                };
                let draft = if has_images {
                    None
                } else {
                    app.take_text_draft()
                };
                let (text, input) = match action {
                    Action::Send(text) => (text.clone(), vec![UserInput::Text { text }]),
                    Action::SendInput { text, input }
                    | Action::SendImages { text, input }
                    | Action::Steer { text, input } => (text, input),
                    _ => unreachable!(),
                };
                let title = session_title(&text);
                let params = SessionInputParams {
                    from_suggestion: app.take_suggestion_origin(),
                    non_interactive: false,
                    approval_policy: None,
                    review: None,
                    input,
                    mode: if steer {
                        InputMode::Steer
                    } else {
                        InputMode::Queue
                    },
                    client_name: self.client_name.clone(),
                };
                app.input_sending();
                tokio::spawn(async move {
                    let response = match client.send_input(&session, &params).await {
                        Ok(response) => response,
                        Err(error) => {
                            let error = if has_images {
                                Message::ImageSendFailed(error.to_string())
                            } else {
                                Message::SendFailed {
                                    error: error.to_string(),
                                    draft,
                                }
                            };
                            let _ = sender.send(error);
                            return;
                        }
                    };
                    let _ = sender.send(Message::Sent {
                        event_seq: response.event_seq,
                        turn_id: response.turn_id,
                        title,
                        input: params.input,
                        steer,
                    });
                });
            }
            action @ (Action::Resolve { .. } | Action::ResolveUserInput { .. }) => {
                let (request_id, decision, feedback, answer) = match action {
                    Action::Resolve {
                        request_id,
                        decision,
                        feedback,
                    } => (request_id, Some(decision), feedback, None),
                    Action::ResolveUserInput { request_id, answer } => {
                        (request_id, None, None, Some(answer))
                    }
                    _ => unreachable!(),
                };
                let execpolicy_amendment = if decision
                    == Some(canter_protocol::ApprovalDecision::AcceptWithExecpolicyAmendment)
                {
                    app.snapshot()
                        .requests()
                        .find(|request| request.id == request_id)
                        .and_then(|request| match &request.kind {
                            canter_protocol::RequestKind::Approval(approval)
                            | canter_protocol::RequestKind::SandboxApproval(approval) => {
                                approval.proposed_execpolicy_amendment.clone()
                            }
                            _ => None,
                        })
                } else {
                    None
                };
                let params = RequestResolveParams {
                    execpolicy_amendment,
                    plan: None,
                    feedback,
                    decision,
                    answer,
                    client_name: self.client_name.clone(),
                };
                let session = app.snapshot().request_session(&request_id).to_owned();
                tokio::spawn(async move {
                    let message = match client.resolve(&session, &request_id, &params).await {
                        Ok(response) if response.already_resolved => Message::AnswerLate,
                        Ok(_) => return,
                        Err(error) => Message::AnswerFailed {
                            request_id,
                            error: error.to_string(),
                        },
                    };
                    let _ = sender.send(message);
                });
            }
            // Esc on a running sub-agent's screen stops it as `s` in
            // `/agents` does: the main agent is not woken.
            Action::Interrupt { turn_id }
                if app
                    .snapshot()
                    .agent
                    .as_ref()
                    .is_some_and(|agent| agent.status == canter_protocol::AgentStatus::Running) =>
            {
                let main = app.main_session().to_owned();
                tokio::spawn(async move {
                    match client.stop_agent(&main, &session).await {
                        Ok(agent) => {
                            let _ = sender.send(Message::AgentUpdated(agent));
                            let _ = sender.send(Message::Interrupted {
                                turn_id,
                                stopped: true,
                            });
                        }
                        Err(error) => {
                            let _ = sender.send(Message::InterruptFailed {
                                turn_id,
                                connection_error: matches!(error, ClientError::Http(_)),
                                message: error.to_string(),
                            });
                        }
                    }
                });
            }
            Action::AgentList => {
                let main = app.main_session().to_owned();
                tokio::spawn(async move {
                    let message = match client.agents(&main).await {
                        Ok(list) => Message::AgentList(list.data),
                        Err(error) => {
                            Message::Warning(format!("Could not list sub-agents: {error}"))
                        }
                    };
                    let _ = sender.send(message);
                });
            }
            Action::StopAgent(agent) => {
                let main = app.main_session().to_owned();
                tokio::spawn(async move {
                    let message = match client.stop_agent(&main, &agent).await {
                        Ok(agent) => Message::AgentUpdated(agent),
                        Err(error) => {
                            Message::Warning(format!("Could not stop the sub-agent: {error}"))
                        }
                    };
                    let _ = sender.send(message);
                });
            }
            Action::Interrupt { turn_id } => {
                let pause_goal = app
                    .snapshot()
                    .goal
                    .as_ref()
                    .is_some_and(|goal| goal.status == canter_protocol::GoalStatus::Active);
                let retract = app
                    .snapshot()
                    .turns
                    .iter()
                    .any(|turn| turn.id == turn_id && turn.review.is_none());
                tokio::spawn(async move {
                    match client.interrupt(&session, &turn_id, retract).await {
                        Ok(_) => {
                            let _ = sender.send(Message::Interrupted {
                                turn_id,
                                stopped: true,
                            });
                        }
                        // The turn ended on its own or another terminal
                        // stopped it meanwhile.
                        Err(ClientError::Server {
                            code: ErrorCode::TurnMismatch,
                            ..
                        }) => {
                            if pause_goal
                                && let Err(error) =
                                    client.goal(&session, &crate::GoalCommand::Pause).await
                            {
                                let _ = sender.send(Message::InterruptFailed {
                                    turn_id,
                                    connection_error: matches!(error, ClientError::Http(_)),
                                    message: error.to_string(),
                                });
                                return;
                            }
                            let _ = sender.send(Message::Interrupted {
                                turn_id,
                                stopped: false,
                            });
                        }
                        Err(error) => {
                            let _ = sender.send(Message::InterruptFailed {
                                turn_id,
                                connection_error: matches!(error, ClientError::Http(_)),
                                message: error.to_string(),
                            });
                        }
                    }
                });
            }
            Action::Compact => {
                tokio::spawn(async move {
                    if let Err(error) = client.compact(&session).await {
                        let _ =
                            sender.send(Message::Warning(format!("Could not compact: {error}")));
                    }
                });
            }
            Action::Update(params) => {
                if let Some(model) = params.model.as_deref()
                    && model != app.snapshot().settings.model
                    && let Some(warning) = app.unverified_warning(model)
                {
                    app.warning(&warning);
                }
                if params.name.is_some() {
                    self.naming.eligible = false;
                    self.naming.turn = None;
                    self.naming.clearing = None;
                }
                tokio::spawn(async move {
                    match update_settings(&client, &session, &params).await {
                        Ok(notices) => {
                            for notice in notices {
                                let _ = sender.send(Message::Information(notice));
                            }
                        }
                        Err(error) => {
                            let _ = sender.send(Message::Warning(format!(
                                "Could not change the session: {error}"
                            )));
                        }
                    }
                });
            }
            Action::MoveDecision(accept) => {
                if let Some(reply) = self.move_reply.take() {
                    let _ = reply.send(accept);
                }
            }
            // The main loop handles these itself.
            Action::Quit
            | Action::RewindList
            | Action::RewindMode(_)
            | Action::RewindPreview(_)
            | Action::Rewind(_)
            | Action::NewSession
            | Action::ForkSession
            | Action::MoveSession { .. }
            | Action::PickSession
            | Action::ReturnFromHandoff(_)
            | Action::PickModel
            | Action::ModelProviders(_)
            | Action::ProviderModels(_)
            | Action::Usage
            | Action::BackgroundList
            | Action::BackgroundOutput(_)
            | Action::BackgroundStop(_)
            | Action::OpenAgent(_)
            | Action::ShellBackground(_)
            | Action::Context
            | Action::Sandbox
            | Action::SetSandbox { .. }
            | Action::Mcp
            | Action::CommandRules
            | Action::Memory
            | Action::EditMemory(_)
            | Action::DeleteMemory(_)
            | Action::OpenScheduleForm(_)
            | Action::CreateSchedule(_)
            | Action::UpdateSchedule { .. }
            | Action::Schedules
            | Action::ToggleSchedulePause { .. }
            | Action::RunSchedule(_)
            | Action::DeleteSchedule(_)
            | Action::OpenScheduledSession(_)
            | Action::DeleteCommandRule(_)
            | Action::DeleteFileRule(_)
            | Action::ListSkills
            | Action::ListRoles
            | Action::ExternalEditor
            | Action::ResolvePlan { .. } => {}
        }
    }
}

/// Forwards events to the screen. When the stream drops, keeps trying to
/// reach the server again, then subscribes from the last event delivered, so
/// nothing is lost or repeated. `server` is the server process the stream
/// came from.
async fn pump<C: Connector>(
    connector: Arc<C>,
    mut stream: EventStream,
    mut server: Option<String>,
    mut inbox_client: Option<Client>,
    session: String,
    env: BTreeMap<String, String>,
    sender: mpsc::UnboundedSender<Message>,
) {
    loop {
        let reason = {
            let inbox = follow_schedule_inbox(inbox_client.as_ref(), &sender);
            tokio::pin!(inbox);
            loop {
                let event = tokio::select! {
                    _ = &mut inbox => return,
                    event = stream.next() => event,
                };
                match event {
                    Some(Ok(event)) => {
                        if sender.send(Message::Server(Box::new(event))).is_err() {
                            return;
                        }
                    }
                    Some(Err(_)) => break "connection lost".to_owned(),
                    None => break "server ended the event stream".to_owned(),
                }
            }
        };
        if sender.send(Message::Reconnecting(reason)).is_err() {
            return;
        }
        let cursor = stream.last_seq();
        stream = loop {
            tokio::time::sleep(RETRY).await;
            match reconnect(&*connector, server.as_deref(), &session, &env, cursor).await {
                Ok((connected, stream)) => {
                    if let Ok(models) = connected.client.list_models().await {
                        let _ = sender.send(Message::Models(models));
                    }
                    if let Ok(skills) = connected.client.list_skills(&session).await {
                        let _ = sender.send(Message::Skills(skills));
                    }
                    server.clone_from(&connected.server);
                    inbox_client = connected
                        .client
                        .supports_schedule_inbox()
                        .await
                        .unwrap_or(false)
                        .then(|| connected.client.clone());
                    if sender.send(Message::Reconnected(connected)).is_err() {
                        return;
                    }
                    break stream;
                }
                Err(reason) => {
                    if sender
                        .send(Message::Reconnecting(reason.to_string()))
                        .is_err()
                    {
                        return;
                    }
                }
            }
        };
    }
}

/// Scoped to the displayed session's pump. Switching sessions or reconnecting
/// starts from fresh counts, including results produced during the gap.
async fn follow_schedule_inbox(client: Option<&Client>, sender: &mpsc::UnboundedSender<Message>) {
    let Some(client) = client else {
        sender.closed().await;
        return;
    };
    loop {
        if let Ok(mut stream) = client.schedule_events().await {
            while let Some(Ok(event)) = stream.next().await {
                if sender.send(Message::ScheduleEvent(event)).is_err() {
                    return;
                }
            }
        }
        tokio::select! {
            _ = sender.closed() => return,
            _ = tokio::time::sleep(RETRY) => {}
        }
    }
}

/// On a sub-agent's screen: forwards the main session's events. When the
/// stream drops, subscribes again from the last event delivered; the
/// sub-agent's own stream says the server is down meanwhile.
async fn main_pump<C: Connector>(
    connector: Arc<C>,
    mut stream: EventStream,
    session: String,
    sender: mpsc::UnboundedSender<Message>,
) {
    loop {
        while let Some(Ok(event)) = stream.next().await {
            if sender.send(Message::Main(Box::new(event))).is_err() {
                return;
            }
        }
        let cursor = stream.last_seq();
        stream = loop {
            tokio::time::sleep(RETRY).await;
            if sender.is_closed() {
                return;
            }
            if let Ok(connected) = connector.connect().await
                && let Ok(stream) = connected.client.subscribe(&session, cursor).await
            {
                break stream;
            }
        };
    }
}

/// Connects again; `previous` is the server process the last stream came from.
pub async fn reconnect<C: Connector>(
    connector: &C,
    previous: Option<&str>,
    session: &str,
    env: &BTreeMap<String, String>,
    cursor: u64,
) -> Result<(Connected, EventStream), ConnectError> {
    let connected = connector.connect().await?;
    let client = &connected.client;
    // Resuming on the same server would open a session someone closed.
    let same_server = connected.server.is_some() && connected.server.as_deref() == previous;
    if !same_server {
        let snapshot = client.read_session(session).await?.session;
        // Old data has no reason. Keep its restart behavior, and also recover
        // non-closed sessions left behind by a crashed server.
        if snapshot.status != SessionStatus::Closed
            || matches!(
                snapshot.close_reason,
                None | Some(SessionCloseReason::ServerShutdown)
            )
        {
            client.resume(session, env).await?;
        }
    }
    let stream = client.subscribe(session, cursor).await?;
    Ok((connected, stream))
}

/// One signal listener for both the conversation and the nested session list.
/// The flag stays set, so returning from a list cannot consume the shutdown.
struct Shutdown {
    requested: watch::Receiver<bool>,
    listener: tokio::task::JoinHandle<()>,
}

impl Shutdown {
    fn listen() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let mut hangup = signal(SignalKind::hangup())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let (sender, requested) = watch::channel(false);
        let listener = tokio::spawn(async move {
            tokio::select! {
                _ = hangup.recv() => {}
                _ = terminate.recv() => {}
            }
            sender.send_replace(true);
        });
        Ok(Self {
            requested,
            listener,
        })
    }

    fn requested(&self) -> bool {
        *self.requested.borrow()
    }

    async fn wait(&mut self) {
        let _ = self.requested.wait_for(|requested| *requested).await;
    }
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

/// Set while [`TerminalSession`] has the terminal; the first restore clears it.
static TAKEN_OVER: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

/// Raw mode, the alternate screen, mouse reporting (for the wheel and for
/// selecting), bracketed paste, focus reporting (for notifications) and
/// (when the terminal has it) the keyboard protocol that tells Shift+Enter
/// from Enter. Undone on drop, and on a panic before its message is
/// printed, so the message shows on the normal screen.
struct TerminalSession;

impl TerminalSession {
    fn start() -> io::Result<Self> {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
        TAKEN_OVER.store(true, Ordering::SeqCst);
        // Dropped, and so undone, if a step below fails.
        let session = Self;
        enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        )?;
        // The alternate screen keeps its own keyboard modes, so this comes after entering it.
        if supports_keyboard_enhancement().unwrap_or(false) {
            execute!(
                io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
            KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
        }
        Ok(session)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Puts the terminal back as it was before [`TerminalSession::start`], once.
fn restore_terminal() {
    if !TAKEN_OVER.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut stdout = io::stdout();
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        stdout,
        DisableBracketedPaste,
        DisableFocusChange,
        DisableMouseCapture,
        LeaveAlternateScreen,
        cursor::Show
    );
    let _ = disable_raw_mode();
}

/// Reads terminal input on its own thread; crossterm's reader blocks.
struct TerminalReader {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl TerminalReader {
    fn spawn(
        sender: InputSender,
        reading: Arc<tokio::sync::Mutex<()>>,
    ) -> io::Result<(Self, OwnedFd)> {
        // Match crossterm's input source, including redirected stdin.
        let tty = if io::stdin().is_terminal() {
            io::stdin().as_fd().try_clone_to_owned()?
        } else {
            std::fs::File::open("/dev/tty")?.into()
        };
        let monitor = tty.try_clone()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut wait_ms = 0;
            while !flag.load(Ordering::Relaxed) {
                // crossterm 0.29's mio reader loops on EOF/EIO. Wait outside
                // it so a hangup closes the input channel instead of spinning.
                if !terminal_input_open(tty.as_fd(), wait_ms).unwrap_or(false) {
                    return;
                }
                wait_ms = 0;
                // Not while the external editor has the terminal.
                let _reading = reading.blocking_lock();
                match crossterm::event::poll(Duration::ZERO) {
                    Ok(true) => match crossterm::event::read() {
                        // Only the wheel and the left button are used (scrolling,
                        // selecting); moving the mouse alone would just redraw.
                        Ok(TermEvent::Mouse(mouse))
                            if !matches!(
                                mouse.kind,
                                MouseEventKind::ScrollUp
                                    | MouseEventKind::ScrollDown
                                    | MouseEventKind::Down(MouseButton::Left)
                                    | MouseEventKind::Drag(MouseButton::Left)
                                    | MouseEventKind::Up(MouseButton::Left)
                            ) => {}
                        Ok(event) => {
                            if !sender.send(event) {
                                return;
                            }
                        }
                        Err(_) => return,
                    },
                    // Drain crossterm's buffered events before waiting again;
                    // polling it even on a timeout also delivers SIGWINCH.
                    Ok(false) => wait_ms = 50,
                    Err(_) => return,
                }
            }
        });
        Ok((Self { stop, thread }, monitor))
    }

    async fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        // Normally the 50 ms native poll returns and the thread stops. Keep
        // the bound for a hangup racing crossterm's nonblocking event read;
        // command cleanup must not be held open by the dependency's reader.
        let _ = tokio::time::timeout(Duration::from_millis(100), async {
            while !self.thread.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        if self.thread.is_finished() {
            let _ = self.thread.join();
        }
    }
}

/// A tty's EOF is reported as POLLHUP (on Linux it can also report POLLERR).
fn terminal_input_open(tty: BorrowedFd<'_>, wait_ms: i32) -> io::Result<bool> {
    let mut poll = nix::libc::pollfd {
        fd: tty.as_raw_fd(),
        events: nix::libc::POLLIN,
        revents: 0,
    };
    // the caller keeps tty open for the duration of this call.
    if unsafe { nix::libc::poll(&mut poll, 1, wait_ms) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(poll.revents & (nix::libc::POLLHUP | nix::libc::POLLERR | nix::libc::POLLNVAL) == 0)
}

fn schedule_error_message(error: &ClientError) -> String {
    match error {
        ClientError::Server { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

async fn load_schedules(
    client: &Client,
) -> Result<
    (
        canter_protocol::ScheduleListResponse,
        canter_protocol::ScheduleRunListResponse,
    ),
    String,
> {
    let schedules = client
        .list_schedules()
        .await
        .map_err(|error| error.to_string())?;
    let runs = recent_schedule_runs(client)
        .await
        .map_err(|error| error.to_string())?;
    Ok((schedules, runs))
}

async fn recent_schedule_runs(
    client: &Client,
) -> Result<canter_protocol::ScheduleRunListResponse, ClientError> {
    client.schedule_runs(None, Some(20)).await
}

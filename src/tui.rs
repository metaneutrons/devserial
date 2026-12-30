// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Terminal monitor built on ratatui and crossterm.
//!
//! The terminal is restored by a guard and by a panic hook, so a crash cannot
//! leave the user with an unusable shell.

use std::io::{self, Stdout};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::ExecutableCommand;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::prelude::*;
use ratatui::widgets::{
    Block, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};

use crate::cli::CliError;
use crate::cli::output::authors;
use crate::color::{self, Tone};
use crate::config::PortConfig;
use crate::modem::FileTransferProtocol;
use crate::serial_params::{
    BAUD_PRESETS, DEFAULT_BREAK_MS, DataBits, FlowControl, Parity, StopBits,
};
use crate::storage::SqliteStorage;

/// Lines kept in the visible buffer. Older lines stay in the database.
const MAX_VISIBLE_LINES: usize = 50_000;
/// Lines fetched from storage per refresh.
const FETCH_BATCH: u32 = 500;
/// Status messages disappear after this long.
const STATUS_TTL: Duration = Duration::from_secs(5);

/// Restores the terminal when it goes out of scope.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self, CliError> {
        enable_raw_mode()?;
        io::stdout().execute(EnterAlternateScreen)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = io::stdout().execute(LeaveAlternateScreen);
    }
}

/// Leave the alternate screen before a panic message is printed.
fn install_panic_hook() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = io::stdout().execute(LeaveAlternateScreen);
            previous(info);
        }));
    });
}

/// What the surrounding process hands the terminal beyond the port itself.
///
/// Bundled rather than passed one by one: the list grows every time the two
/// surfaces are brought closer together, and a function with eight parameters
/// invites the next one to be forgotten.
#[derive(Default)]
pub struct TuiContext {
    /// Watch on what the reader says about the hardware.
    pub link: Option<tokio::sync::watch::Receiver<crate::reader::ConnectionState>>,
    /// Watch on the text received since the last delimiter, such as a prompt.
    pub open_line: Option<tokio::sync::watch::Receiver<Option<crate::reader::OpenLine>>>,
    /// Carries out Break, DTR, RTS and macros on the port.
    pub action: Option<crate::standalone::DirectActionFn>,
    /// Macro names offered in the picker, in the order they are numbered.
    pub macros: Vec<String>,
    /// Releases the port and takes it back.
    pub toggle: Option<crate::standalone::ToggleConnectFn>,
    /// Lines sent in earlier sessions on this port.
    pub history: Vec<String>,
    /// Where a typed line goes. `None` in a build with no session behind it.
    pub write: Option<Box<dyn std::io::Write + Send>>,
    /// Changes the line settings of the open port.
    pub reconfigure: Option<crate::standalone::ReconfigureFn>,
    /// Sends and receives files over a modem protocol.
    pub transfer: Option<crate::standalone::TransferFn>,
    /// Shows and changes the HTTP interface.
    #[cfg(feature = "rest")]
    pub rest: Option<crate::standalone::RestControlFn>,
    /// Shows and changes when the daemon stops by itself, and stops it (#114).
    pub daemon: Option<crate::standalone::DaemonControlFn>,
    /// Looks at the capture of this port and empties it.
    pub capture: Option<crate::standalone::CaptureControlFn>,
    /// What quitting does to the daemon.
    pub on_quit: crate::config::OnQuit,
    /// Where a setting saved from here is written.
    pub config_file: Option<std::path::PathBuf>,
    /// The agent skill to offer at start, if any place is undecided (#124).
    pub skill_offer: Option<crate::agent_skill::Offer>,
    /// Set when the daemon is another build than this TUI (#115).
    pub build_warning: Option<String>,
    /// The terminal view of the port, kept by the daemon.
    pub terminal: Option<Arc<crate::term_link::TermLink>>,
    /// `ssh host` when the port belongs to the daemon of another machine.
    pub remote: Option<String>,
}

/// Run the TUI monitor.
///
/// # Errors
/// Returns an error on terminal or I/O failure.
pub fn run_tui(
    port_name: &str,
    config: &PortConfig,
    storage: &Arc<std::sync::Mutex<SqliteStorage>>,
    runtime: &tokio::runtime::Handle,
    context: TuiContext,
) -> Result<(), CliError> {
    install_panic_hook();
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    run_app(context, &mut terminal, port_name, config, storage, runtime)
}

#[derive(PartialEq, Eq)]
enum InputMode {
    Normal,
    SendFile,
    RecvFile,
    About,
    Configure,
    /// Typing a pattern that narrows the view.
    Filter,
    /// Setting the control lines by hand.
    Signals,
    /// Picking a macro from the configured list.
    Macros,
    /// Showing and changing the HTTP interface.
    #[cfg(feature = "rest")]
    Rest,
    /// Naming a file to write the buffer to.
    Export,
    /// Naming a firmware image and watching espflash run.
    #[cfg(feature = "esp")]
    Flash,
    /// Showing and changing when the daemon stops by itself.
    Daemon,
    /// Asking, on quit, whether the daemon should stop too.
    QuitDaemon,
    /// Offering the agent skill to AI tools found on this computer (#124).
    SkillOffer,
    /// Asking before the stored capture of the port is emptied.
    ClearCapture,
    /// A line is marked, so the lines above or below it can be deleted.
    Lines,
    /// The terminal view: every key goes to the device, as in picocom.
    Terminal,
    /// Asking before the lines on one side of the marked line are deleted.
    DeleteLines,
}

/// A line on screen, with its place in the capture when it has one.
///
/// A line the terminal wrote itself, such as a marker, has no id until the
/// capture is read again, and cannot be marked.
#[derive(Debug)]
struct TuiLine {
    id: Option<i64>,
    timestamp: String,
    payload: String,
}

/// The question before the lines on one side of a line are deleted.
struct DeleteQuestion {
    side: crate::standalone::LineSide,
    /// The last id this screen had seen, which ends a deletion below the line.
    through: i64,
    /// The text of the line pointed at, so the question can show it.
    line: String,
    /// How many lines would go, or why that could not be told.
    count: Result<u64, String>,
}

// DTR and RTS join the view toggles here. They are separate switches with
// separate meanings, so folding them into one type would obscure rather than
// simplify.
#[allow(clippy::struct_excessive_bools)]
struct AppState {
    lines: std::collections::VecDeque<TuiLine>,
    last_id: i64,
    /// The capture id of the marked line while lines are being picked.
    mark: Option<i64>,
    /// What is asked before lines are deleted around the marked one.
    delete_question: Option<DeleteQuestion>,
    scroll_offset: usize,
    auto_follow: bool,
    input: String,
    input_mode: InputMode,
    status_msg: Option<(String, Instant)>,
    port_name: String,
    /// Live port configuration; the single place the TUI keeps line settings.
    config: PortConfig,
    baud_index: usize,
    /// Show the capture time in front of every line.
    show_timestamps: bool,
    /// Pattern the view is narrowed to; empty means everything is shown.
    filter: String,
    /// Which modem protocol a transfer uses.
    transfer_proto: FileTransferProtocol,
    /// Lines espflash has written so far, oldest first.
    #[cfg(feature = "esp")]
    flash_log: Vec<String>,
    /// The channels of a run that is still going.
    #[cfg(feature = "esp")]
    flash_running: Option<RunningFlash>,
    /// How the ESP ROM loader is entered before a flash.
    #[cfg(feature = "esp")]
    flash_reset: crate::protocol::EspResetBefore,
    /// The layout fields of the firmware prompt, and which one is being typed.
    #[cfg(feature = "esp")]
    flash_form: FlashForm,
    /// The format an export is written in.
    export_format: crate::export::ExportFormat,
    /// Whether an export covers the whole capture or only what is on screen.
    export_all: bool,
    /// What is appended to a typed line before sending.
    line_ending: crate::serial_params::LineEnding,
    /// Lines sent earlier, oldest first.
    history: Vec<String>,
    /// Position in the history while walking it; `None` means not walking.
    history_idx: Option<usize>,
    /// What was typed before the walk started, to come back to.
    history_draft: String,
    /// Whether the port is held; only meaningful with a toggle available.
    connected: bool,
    /// Releases and retakes the port, when this process holds it.
    toggle: Option<crate::standalone::ToggleConnectFn>,
    /// Where DTR and RTS were last put from here.
    ///
    /// The hardware cannot be asked, so this records what was set rather than
    /// claiming to read the lines back.
    dtr_state: crate::standalone::SignalLine,
    rts_state: crate::standalone::SignalLine,
    /// Macros offered in the picker, in the order they are numbered.
    macro_names: Vec<String>,
    /// Carries out hardware actions on the port.
    action: Option<crate::standalone::DirectActionFn>,
    /// Where a typed line goes.
    write: Option<Box<dyn std::io::Write + Send>>,
    /// Changes the line settings of the open port.
    reconfigure: Option<crate::standalone::ReconfigureFn>,
    /// Sends and receives files over a modem protocol.
    transfer: Option<crate::standalone::TransferFn>,
    /// The transfer running on a worker thread, if any.
    transfer_running: Option<RunningTransfer>,
    /// Shows and changes the HTTP interface.
    #[cfg(feature = "rest")]
    rest: Option<crate::standalone::RestControlFn>,
    /// What the daemon last said about the HTTP interface.
    #[cfg(feature = "rest")]
    rest_state: Option<crate::protocol::RestState>,
    /// What is being typed on the HTTP screen.
    #[cfg(feature = "rest")]
    rest_form: RestForm,
    /// What the reader reports about the hardware.
    ///
    /// Without it the bar could only show what the user had asked for, and an
    /// unplugged device left it claiming a connection that was long gone.
    link: Option<tokio::sync::watch::Receiver<crate::reader::ConnectionState>>,
    /// Watch on the text received since the last delimiter.
    open_watch: Option<tokio::sync::watch::Receiver<Option<crate::reader::OpenLine>>>,
    /// The text received since the last delimiter, shown after the last line
    /// until its delimiter arrives and it comes back as a stored line.
    open_line: Option<TuiLine>,
    /// Render payloads as a hex dump instead of text.
    hex_view: bool,
    /// Interpret terminal control codes (cursor moves, screen clears,
    /// backspace) instead of showing them as received.
    control_codes: bool,
    /// Semantic colours in the capture buffer, independent of stored payloads.
    color_enabled: bool,
    /// Shows and changes the daemon's lifecycle, and stops it.
    daemon: Option<crate::standalone::DaemonControlFn>,
    /// What quitting does to the daemon.
    on_quit: crate::config::OnQuit,
    /// Where a setting saved from here is written.
    config_file: Option<std::path::PathBuf>,
    /// What the daemon last said about itself.
    daemon_view: Option<crate::standalone::DaemonView>,
    /// Looks at the capture of this port and empties it.
    capture: Option<crate::standalone::CaptureControlFn>,
    /// What the capture holds, as the question before emptying it shows.
    capture_summary: Option<Result<(u64, u64), String>>,
    /// The agent skill offered at start, until it is answered.
    skill_offer: Option<crate::agent_skill::Offer>,
    /// Set when the daemon is another build than this TUI (#115).
    build_warning: Option<String>,
    /// The terminal view of the port, kept by the daemon.
    terminal: Option<Arc<crate::term_link::TermLink>>,
    /// Ctrl+] was pressed in the terminal view; the next key is a command.
    term_prefix: bool,
    /// `ssh host` when the port belongs to the daemon of another machine.
    remote: Option<String>,
}

/// Which field of the HTTP screen takes the keys.
#[cfg(feature = "rest")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum RestField {
    Address,
    #[default]
    Port,
    Token,
}

#[cfg(feature = "rest")]
impl RestField {
    const fn next(self) -> Self {
        match self {
            Self::Address => Self::Port,
            Self::Port => Self::Token,
            Self::Token => Self::Address,
        }
    }

    const fn previous(self) -> Self {
        match self {
            Self::Address => Self::Token,
            Self::Port => Self::Address,
            Self::Token => Self::Port,
        }
    }
}

/// The three fields of the HTTP screen, the same three the window has.
///
/// Its own fields rather than the shared input line, because the screen edits
/// three values and only one of them may be shown as typed. A blank field
/// means the configured value. The token is never filled from the daemon and
/// is cleared once a start succeeds or the screen closes.
/// The fields of the firmware prompt. The image path itself is the prompt's
/// own line, `AppState::input`, so the layout lines come after it.
#[cfg(feature = "esp")]
#[derive(Default)]
struct FlashForm {
    /// 0 is the image path, the others are the layout lines.
    field: usize,
    lines: [String; 7],
}

#[cfg(feature = "esp")]
impl FlashForm {
    /// How many lines Tab visits: the image path and the layout lines.
    const FIELDS: usize = 1 + crate::protocol::EspFlashLayout::FORM.len();

    /// The label of the line being typed.
    fn label(&self) -> String {
        match self.field {
            0 => "Firmware: ".to_owned(),
            n => format!(
                "{} (empty: default): ",
                crate::protocol::EspFlashLayout::FORM[n - 1].0
            ),
        }
    }

    const fn next(&mut self) {
        self.field = (self.field + 1) % Self::FIELDS;
    }

    const fn previous(&mut self) {
        self.field = (self.field + Self::FIELDS - 1) % Self::FIELDS;
    }

    /// The layout the lines describe.
    fn layout(&self) -> crate::protocol::EspFlashLayout {
        crate::protocol::EspFlashLayout::from_text(&std::array::from_fn(|index| {
            self.lines[index].as_str()
        }))
    }
}

#[cfg(feature = "rest")]
#[derive(Default)]
struct RestForm {
    field: RestField,
    bind: String,
    port: String,
    token: String,
}

#[cfg(feature = "rest")]
impl RestForm {
    const fn active(&mut self) -> &mut String {
        match self.field {
            RestField::Address => &mut self.bind,
            RestField::Port => &mut self.port,
            RestField::Token => &mut self.token,
        }
    }

    /// The request the fields describe, or why they do not describe one.
    fn request(&self) -> Result<crate::standalone::RestRequest, &'static str> {
        let bind = crate::standalone::parse_rest_bind(&self.bind)?;
        let port = crate::standalone::parse_rest_port(&self.port)?;
        let token = self.token.trim();
        Ok(crate::standalone::RestRequest::Enable {
            bind: bind.map(|ip| ip.to_string()),
            port,
            token: (!token.is_empty()).then(|| token.to_string()),
        })
    }
}

impl AppState {
    /// The line of the firmware prompt that is being typed.
    #[cfg(feature = "esp")]
    const fn flash_text(&mut self) -> &mut String {
        match self.flash_form.field {
            0 => &mut self.input,
            n => &mut self.flash_form.lines[n - 1],
        }
    }

    /// What the line being typed says, for the prompt to show.
    #[cfg(feature = "esp")]
    fn flash_shown(&self) -> &str {
        match self.flash_form.field {
            0 => &self.input,
            n => &self.flash_form.lines[n - 1],
        }
    }

    /// Put the agent skill offer up, when there is one (#124).
    fn offer_skill(&mut self, offer: Option<crate::agent_skill::Offer>) {
        if offer.is_some() {
            self.skill_offer = offer;
            self.input_mode = InputMode::SkillOffer;
        }
    }

    /// Answer the agent skill offer: install, or never offer these places
    /// again.
    fn answer_skill_offer(&mut self, install: bool) {
        self.input_mode = InputMode::Normal;
        let Some(offer) = self.skill_offer.take() else {
            return;
        };
        if install {
            self.set_status(offer.accept().join("; "));
        } else {
            match offer.decline() {
                Ok(()) => self
                    .set_status("Not offered again; `devserial skill --install` installs it later"),
                Err(e) => self.set_status(format!("Could not save the answer: {e}")),
            }
        }
    }

    /// Ask the daemon about itself (#114). Never starts one.
    fn refresh_daemon(&mut self) {
        let Some(daemon) = self.daemon.clone() else {
            self.daemon_view = None;
            return;
        };
        match daemon(crate::standalone::DaemonRequest::Status) {
            Ok(view) => self.daemon_view = Some(view),
            Err(e) => {
                self.daemon_view = None;
                self.set_status(format!("daemon not reachable: {e}"));
            }
        }
    }

    /// The idle period typed on the daemon screen, or why it is not one.
    fn typed_idle(&self) -> Result<crate::lifecycle::IdleTimeout, String> {
        self.input.trim().parse::<crate::lifecycle::IdleTimeout>()
    }

    /// Apply the typed idle period to the running daemon.
    fn apply_idle(&mut self) {
        let Some(daemon) = self.daemon.clone() else {
            self.set_status("no daemon connection");
            return;
        };
        match self.typed_idle() {
            Ok(timeout) => match daemon(crate::standalone::DaemonRequest::SetIdle(
                timeout.0.as_secs(),
            )) {
                Ok(view) => {
                    self.daemon_view = Some(view);
                    self.set_status(format!("idle period {timeout} for the running daemon"));
                }
                Err(e) => self.set_status(format!("could not change the idle period: {e}")),
            },
            Err(e) => self.set_status(e),
        }
    }

    /// Apply the typed idle period and save it as the default.
    fn save_idle_default(&mut self) {
        let Ok(timeout) = self.typed_idle().map_err(|e| self.set_status(e)) else {
            return;
        };
        self.apply_idle();
        let Some(path) = self.config_file.clone() else {
            self.set_status("no configuration file to save to");
            return;
        };
        match crate::config::save_daemon_settings(&path, Some(timeout), None) {
            Ok(()) => self.set_status(format!("idle period {timeout} saved to {}", path.display())),
            Err(e) => self.set_status(e.to_string()),
        }
    }

    /// Step through ask, stop and keep, and save the choice.
    fn cycle_on_quit(&mut self) {
        use crate::config::OnQuit;
        self.on_quit = match self.on_quit {
            OnQuit::Ask => OnQuit::Stop,
            OnQuit::Stop => OnQuit::Keep,
            OnQuit::Keep => OnQuit::Ask,
        };
        self.save_on_quit();
    }

    fn save_on_quit(&mut self) {
        let Some(path) = self.config_file.clone() else {
            return;
        };
        if let Err(e) = crate::config::save_daemon_settings(&path, None, Some(self.on_quit)) {
            self.set_status(e.to_string());
        }
    }

    /// Ask what the capture holds and show the question before it is emptied.
    fn begin_clear_capture(&mut self) {
        use crate::standalone::{CaptureAnswer, CaptureRequest};
        let Some(control) = self.capture.clone() else {
            self.set_status("No daemon behind this screen, so the capture cannot be cleared here");
            return;
        };
        self.capture_summary = Some(match control(CaptureRequest::Summary) {
            Ok(CaptureAnswer::Summary { lines, bytes }) => Ok((lines, bytes)),
            Ok(_) => Err("unexpected answer from the daemon".into()),
            Err(e) => Err(e),
        });
        self.input_mode = InputMode::ClearCapture;
    }

    /// Leave the question without deleting anything.
    fn cancel_clear_capture(&mut self) {
        self.capture_summary = None;
        self.input_mode = InputMode::Normal;
    }

    /// Empty the capture, with or without a copy first, and say what happened.
    fn answer_clear_capture(
        &mut self,
        storage: &Arc<std::sync::Mutex<SqliteStorage>>,
        archive: bool,
    ) {
        use crate::standalone::{CaptureAnswer, CaptureRequest};
        let deletable = matches!(self.capture_summary, Some(Ok((lines, _))) if lines > 0);
        let Some(control) = self.capture.clone().filter(|_| deletable) else {
            return;
        };
        self.cancel_clear_capture();
        match control(CaptureRequest::Clear { archive }) {
            Ok(CaptureAnswer::Cleared { lines, archive }) => {
                self.lines.clear();
                self.scroll_offset = 0;
                self.auto_follow = true;
                let copy = archive
                    .as_ref()
                    .map_or_else(String::new, |path| format!(", copy in {path}"));
                self.note(
                    storage,
                    &format!("━━━ CAPTURE CLEARED ({lines} lines{copy}) ━━━"),
                );
                self.set_status(format!("Cleared {lines} lines{copy}"));
            }
            Ok(_) => {
                self.set_status("Clearing the capture: unexpected answer from the daemon");
            }
            Err(e) => self.set_status(format!("Clearing the capture failed: {e}")),
        }
    }

    /// Start picking a line. The mark begins on the last line of the view that
    /// is in the capture, and the view stops following the end.
    fn begin_lines(&mut self, visible: usize) {
        if self.capture.is_none() {
            self.set_status("No daemon behind this screen, so lines cannot be deleted here");
            return;
        }
        let Some(last) = self.shown().iter().rev().find_map(|line| line.id) else {
            self.set_status("No line of the capture is on screen to point at");
            return;
        };
        self.mark = Some(last);
        self.auto_follow = false;
        self.input_mode = InputMode::Lines;
        self.keep_mark_in_view(visible);
        self.set_status("Up/Down moves the mark, a deletes above it, b below it, Esc leaves");
    }

    /// Stop picking a line.
    fn end_lines(&mut self) {
        self.mark = None;
        self.delete_question = None;
        self.input_mode = InputMode::Normal;
    }

    /// Where the marked line is among the lines shown, as an index into them.
    fn mark_position(&self, shown: &[&TuiLine]) -> Option<usize> {
        let mark = self.mark?;
        shown
            .iter()
            .position(|line| line.id == Some(mark))
            .or_else(|| {
                // A filter can hide the marked line. The nearest line that is
                // shown stands in for it, so the keys still lead somewhere.
                shown
                    .iter()
                    .enumerate()
                    .filter_map(|(index, line)| Some((index, line.id?)))
                    .min_by_key(|(_, id)| id.abs_diff(mark))
                    .map(|(index, _)| index)
            })
    }

    /// Move the mark over the lines that are shown and have an id. `steps` is
    /// how many such lines to move by, negative towards older lines.
    fn move_mark(&mut self, steps: isize, visible: usize) {
        let shown = self.shown();
        let stored: Vec<(usize, i64)> = shown
            .iter()
            .enumerate()
            .filter_map(|(index, line)| Some((index, line.id?)))
            .collect();
        let Some(current) = self.mark_position(&shown) else {
            return;
        };
        let at = stored
            .iter()
            .position(|(index, _)| *index == current)
            .unwrap_or(0);
        let target = at
            .saturating_add_signed(steps)
            .min(stored.len().saturating_sub(1));
        let Some((_, id)) = stored.get(target).copied() else {
            return;
        };
        drop(shown);
        self.mark = Some(id);
        self.keep_mark_in_view(visible);
    }

    /// Scroll just far enough that the marked line is on screen.
    fn keep_mark_in_view(&mut self, visible: usize) {
        let shown = self.shown();
        let Some(position) = self.mark_position(&shown) else {
            return;
        };
        let height = shown.len();
        drop(shown);
        if position < self.scroll_offset {
            self.scroll_offset = position;
        } else if position >= self.scroll_offset + visible.max(1) {
            self.scroll_offset = position + 1 - visible.max(1);
        }
        self.scroll_offset = self.scroll_offset.min(height.saturating_sub(1));
    }

    /// Count the lines on one side of the marked line and show the question.
    fn begin_delete_lines(&mut self, above: bool) {
        use crate::standalone::{CaptureAnswer, CaptureRequest, LineSide};
        let (Some(control), Some(mark)) = (self.capture.clone(), self.mark) else {
            return;
        };
        let side = if above {
            LineSide::Above(mark)
        } else {
            LineSide::Below(mark)
        };
        // A deletion below the line stops at the last line seen now, so lines
        // that arrive while the question is open are not taken.
        let through = self.last_id;
        let count = match control(CaptureRequest::Delete {
            side,
            through: (!above).then_some(through),
            archive: false,
            dry_run: true,
        }) {
            Ok(CaptureAnswer::Deleted { lines, .. }) => Ok(lines),
            Ok(_) => Err("unexpected answer from the daemon".to_string()),
            Err(e) => Err(e),
        };
        let line = self
            .lines
            .iter()
            .find(|line| line.id == Some(mark))
            .map_or_default(|line| line.payload.clone());
        self.delete_question = Some(DeleteQuestion {
            side,
            through,
            line,
            count,
        });
        self.input_mode = InputMode::DeleteLines;
    }

    /// Leave the question without deleting anything. The mark stays.
    fn cancel_delete_lines(&mut self) {
        self.delete_question = None;
        self.input_mode = InputMode::Lines;
    }

    /// Delete the lines, with or without a copy first, and say what happened.
    fn answer_delete_lines(&mut self, archive: bool) {
        use crate::standalone::{CaptureAnswer, CaptureRequest, LineSide};
        let deletable = matches!(
            self.delete_question,
            Some(DeleteQuestion { count: Ok(lines), .. }) if lines > 0
        );
        let Some(control) = self.capture.clone().filter(|_| deletable) else {
            return;
        };
        let Some(question) = self.delete_question.take() else {
            return;
        };
        let below = matches!(question.side, LineSide::Below(_));
        match control(CaptureRequest::Delete {
            side: question.side,
            through: below.then_some(question.through),
            archive,
            dry_run: false,
        }) {
            Ok(CaptureAnswer::Deleted {
                lines: deleted,
                archive: copy,
                ..
            }) => {
                match question.side {
                    LineSide::Above(id) => self
                        .lines
                        .retain(|line| line.id.is_none_or(|own| own >= id)),
                    LineSide::Below(id) => self.lines.retain(|line| {
                        line.id
                            .is_none_or(|own| own <= id || own > question.through)
                    }),
                }
                self.scroll_offset = self.scroll_offset.min(self.shown().len().saturating_sub(1));
                let copy = copy.map_or_else(String::new, |path| format!(", copy in {path}"));
                self.end_lines();
                self.set_status(format!("Deleted {deleted} lines{copy}"));
            }
            Ok(_) => {
                self.input_mode = InputMode::Lines;
                self.set_status("Deleting lines: unexpected answer from the daemon");
            }
            Err(e) => {
                self.input_mode = InputMode::Lines;
                self.set_status(format!("Deleting lines failed: {e}"));
            }
        }
    }

    /// Switch to the terminal view, where every key goes to the device.
    fn enter_terminal(&mut self) {
        let Some(link) = &self.terminal else {
            self.set_status("This session has no terminal view");
            return;
        };
        link.set_active(true);
        self.term_prefix = false;
        self.input_mode = InputMode::Terminal;
        self.set_status("Terminal view: Ctrl+] then q goes back");
    }

    /// Back to the line view. The keyboard is let go.
    fn leave_terminal(&mut self) {
        if let Some(link) = &self.terminal {
            link.set_active(false);
        }
        self.term_prefix = false;
        self.input_mode = InputMode::Normal;
        self.set_status("Line view");
    }

    /// A key pressed in the terminal view.
    fn terminal_key(&mut self, key: event::KeyEvent) {
        let Some(link) = self.terminal.clone() else {
            self.leave_terminal();
            return;
        };
        if self.term_prefix {
            self.term_prefix = false;
            match key.code {
                KeyCode::Char('t') => {
                    link.take();
                    self.set_status("Keyboard taken over");
                }
                KeyCode::Char('r') => {
                    link.release();
                    self.set_status("Keyboard let go");
                }
                // Twice sends the key itself, for a program that wants it.
                _ if is_escape_key(key) => {
                    link.send(vec![crate::terminal::TermInput::Text("\u{1d}".to_string())]);
                }
                _ => self.leave_terminal(),
            }
            return;
        }
        if is_escape_key(key) {
            self.term_prefix = true;
            return;
        }
        if let Some(input) = term_input(key) {
            link.send(vec![input]);
        }
    }

    /// The user asked to quit. Returns whether to leave now, or `false` when
    /// the question about the daemon is shown first (#114).
    fn request_quit(&mut self) -> bool {
        use crate::config::OnQuit;
        if self.daemon.is_none() {
            return true;
        }
        match self.on_quit {
            OnQuit::Keep => true,
            OnQuit::Stop => {
                self.stop_daemon();
                true
            }
            OnQuit::Ask => {
                self.refresh_daemon();
                if self.daemon_view.is_none() {
                    // Nothing answering, nothing to stop.
                    return true;
                }
                self.input_mode = InputMode::QuitDaemon;
                false
            }
        }
    }

    /// The answer to the question on quit. Always leaves.
    fn answer_quit(&mut self, stop: bool, remember: bool) -> bool {
        if remember {
            self.on_quit = if stop {
                crate::config::OnQuit::Stop
            } else {
                crate::config::OnQuit::Keep
            };
            self.save_on_quit();
        }
        if stop {
            self.stop_daemon();
        }
        true
    }

    fn stop_daemon(&self) {
        if let Some(daemon) = &self.daemon
            && let Err(e) = daemon(crate::standalone::DaemonRequest::Stop)
        {
            tracing::warn!(error = %e, "could not stop the daemon on quit");
        }
    }

    /// Ask the daemon what it says about the HTTP interface.
    ///
    /// A failure leaves the last answer in place rather than claiming the
    /// interface is off: a daemon that did not answer has not told us that.
    #[cfg(feature = "rest")]
    fn refresh_rest(&mut self) {
        if let Some(rest) = self.rest.as_ref() {
            match rest(&crate::standalone::RestRequest::Status) {
                Ok(state) => self.rest_state = Some(state),
                Err(e) => self.set_status(format!("REST state unavailable: {e}")),
            }
        }
    }

    /// Stop the HTTP interface.
    #[cfg(feature = "rest")]
    fn stop_rest(&mut self) {
        let outcome = self.rest.as_ref().map_or_else(
            || Err("no daemon connection".to_string()),
            |rest| rest(&crate::standalone::RestRequest::Disable),
        );
        match outcome {
            Ok(state) => {
                self.rest_state = Some(state);
                self.set_status("REST stopped");
            }
            Err(e) => self.set_status(format!("REST did not stop: {e}")),
        }
    }

    /// True while the reader says the hardware is not there.
    fn link_is_down(&self) -> bool {
        !matches!(
            self.link.as_ref().map(|rx| rx.borrow().clone()),
            Some(crate::reader::ConnectionState::Connected) | None
        )
    }

    fn new(port_name: &str, config: &PortConfig) -> Self {
        let baud_index = BAUD_PRESETS
            .iter()
            .position(|&b| b == config.baudrate)
            .unwrap_or(4);
        Self {
            filter: String::new(),
            transfer_proto: FileTransferProtocol::Zmodem,
            #[cfg(feature = "esp")]
            flash_log: Vec::new(),
            #[cfg(feature = "esp")]
            flash_running: None,
            #[cfg(feature = "esp")]
            flash_reset: crate::protocol::EspResetBefore::Auto,
            #[cfg(feature = "esp")]
            flash_form: FlashForm::default(),
            export_format: crate::export::ExportFormat::default(),
            export_all: true,
            line_ending: crate::serial_params::LineEnding::default(),
            history: Vec::new(),
            history_idx: None,
            history_draft: String::new(),
            connected: true,
            toggle: None,
            dtr_state: crate::standalone::SignalLine::Unknown,
            rts_state: crate::standalone::SignalLine::Unknown,
            macro_names: Vec::new(),
            action: None,
            write: None,
            reconfigure: None,
            transfer: None,
            transfer_running: None,
            #[cfg(feature = "rest")]
            rest: None,
            #[cfg(feature = "rest")]
            rest_state: None,
            #[cfg(feature = "rest")]
            rest_form: RestForm::default(),
            link: None,
            lines: std::collections::VecDeque::new(),
            last_id: 0,
            mark: None,
            delete_question: None,
            scroll_offset: 0,
            auto_follow: true,
            input: String::new(),
            input_mode: InputMode::Normal,
            status_msg: None,
            port_name: port_name.to_string(),
            config: config.clone(),
            baud_index,
            show_timestamps: true,
            open_watch: None,
            open_line: None,
            hex_view: false,
            control_codes: true,
            color_enabled: color::ui_enabled(),
            daemon: None,
            on_quit: crate::config::OnQuit::Ask,
            config_file: None,
            daemon_view: None,
            capture: None,
            capture_summary: None,
            skill_offer: None,
            build_warning: None,
            terminal: None,
            term_prefix: false,
            remote: None,
        }
    }

    /// The lines the view currently shows.
    ///
    /// The buffer itself is never filtered. A filter narrows what is on screen
    /// and is taken back by clearing it, so nothing captured is lost.
    fn shown(&self) -> Vec<&TuiLine> {
        self.lines
            .iter()
            .chain(self.open_line.as_ref())
            .filter(|line| self.filter.is_empty() || line.payload.contains(&self.filter))
            .collect()
    }

    /// Take over what the daemon last said about the open line.
    fn refresh_open_line(&mut self) {
        let Some(watch) = &self.open_watch else {
            return;
        };
        self.open_line = watch.borrow().as_ref().map(|open| TuiLine {
            id: None,
            timestamp: crate::export::format_time_of_day(open.timestamp_ns),
            payload: open.payload.clone(),
        });
    }

    /// A destination filename nobody has to invent.
    ///
    /// Same shape as the window's suggestion, so an export made in one is
    /// recognisable next to one made in the other.
    fn suggested_export_path(&self) -> String {
        let port = crate::paths::sanitize_port_name(&self.port_name);
        let now = crate::export::now_for_filename();
        // The extension is appended, not applied through
        // `with_format_extension`. That function replaces everything after the
        // last dot, and a sanitised port name carries one: `/dev/cu.usbmodem1`
        // becomes `_dev_cu.usbmodem1`, so the timestamp would be taken for an
        // extension and thrown away. On a name that already ends in one, which
        // this does, the function then behaves.
        format!(
            "devserial_export_{port}_{now}.{}",
            self.export_format.extension()
        )
    }

    /// Put the line that was just sent into the history.
    ///
    /// A repeat of the previous line is not recorded, so holding Enter does
    /// not fill the history with one entry many times over.
    ///
    /// The line is also written to the capture database, so the history
    /// survives the session as it does in the window. Storage is optional
    /// purely so the tests can exercise the recall without one.
    fn remember_sent(&mut self, storage: Option<&Arc<std::sync::Mutex<SqliteStorage>>>) {
        let line = self.input.clone();
        // The answer to a password prompt, in the open line or the last one,
        // is sent but not remembered.
        let secret = self
            .open_line
            .as_ref()
            .or_else(|| self.lines.back())
            .is_some_and(|prompt| crate::send_history::asks_for_secret(&prompt.payload));
        if !secret && self.history.last().is_none_or(|last| *last != line) {
            if let Some(storage) = storage {
                storage
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .append_send_history(&line)
                    .ok();
            }
            self.history.push(line);
        }
        self.history_idx = None;
        self.history_draft.clear();
    }

    /// Step back through the history, keeping what was typed.
    fn history_back(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_idx {
            // The first step remembers the draft, so coming forward again
            // returns what was being written rather than losing it.
            None => {
                self.history_draft = self.input.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(index) => index - 1,
        };
        self.history_idx = Some(next);
        self.input = self.history[next].clone();
    }

    /// Step forward, and past the newest entry back to the draft.
    fn history_forward(&mut self) {
        let Some(index) = self.history_idx else {
            return;
        };
        if index + 1 < self.history.len() {
            self.history_idx = Some(index + 1);
            self.input = self.history[index + 1].clone();
        } else {
            self.history_idx = None;
            self.input = std::mem::take(&mut self.history_draft);
        }
    }

    /// Release the port or take it back.
    fn toggle_connection(&mut self, config: &PortConfig) {
        let Some(toggle) = self.toggle.clone() else {
            self.set_status("This terminal does not own the port");
            return;
        };
        let wanted = !self.connected;
        match toggle(wanted, config) {
            Ok(()) => {
                self.connected = wanted;
                // A port taken back is opened as the system sets its lines.
                self.forget_signal_lines();
                self.set_status(if wanted {
                    "Port reconnected"
                } else {
                    "Port released"
                });
            }
            // The flag is not moved on failure: the port did not change hands.
            Err(e) => self.set_status(format!("Failed: {e}")),
        }
    }

    /// The lines are no longer known to be what this screen set: a macro ran,
    /// or the port was taken back, which sets them as the system does.
    const fn forget_signal_lines(&mut self) {
        self.dtr_state = crate::standalone::SignalLine::Unknown;
        self.rts_state = crate::standalone::SignalLine::Unknown;
    }

    /// Carry out a hardware action, or say why it cannot happen here.
    fn act(&self, event: &crate::standalone::PortAction) -> Result<(), String> {
        self.action.as_ref().map_or_else(
            || Err("this window does not own the port".to_string()),
            |action| action(event),
        )
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    fn push_line(&mut self, timestamp: String, payload: String) {
        self.push_stored(None, timestamp, payload);
    }

    fn push_stored(&mut self, id: Option<i64>, timestamp: String, payload: String) {
        self.lines.push_back(TuiLine {
            id,
            timestamp,
            payload,
        });
        while self.lines.len() > MAX_VISIBLE_LINES {
            self.lines.pop_front();
            self.scroll_offset = self.scroll_offset.saturating_sub(1);
        }
    }

    fn note(&mut self, storage: &Arc<std::sync::Mutex<SqliteStorage>>, text: &str) {
        let ts = crate::export::now_time_of_day();
        self.push_line(ts, text.to_string());
        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let guard = storage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = guard.insert_lines(&[(now, text)]);
    }
}

#[allow(clippy::too_many_lines)]
fn run_app(
    context: TuiContext,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    port_name: &str,
    config: &PortConfig,
    storage: &Arc<std::sync::Mutex<SqliteStorage>>,
    runtime: &tokio::runtime::Handle,
) -> Result<(), CliError> {
    let mut state = AppState::new(port_name, config);
    state.link = context.link;
    state.open_watch = context.open_line;
    state.action = context.action;
    state.macro_names = context.macros;
    state.toggle = context.toggle;
    state.history = context.history;
    state.write = context.write;
    state.reconfigure = context.reconfigure;
    state.transfer = context.transfer;
    #[cfg(feature = "rest")]
    {
        state.rest = context.rest;
    }
    state.daemon = context.daemon;
    state.capture = context.capture;
    state.on_quit = context.on_quit;
    state.config_file = context.config_file;
    state.terminal = context.terminal;
    state.remote = context.remote;
    if let Some(warning) = context.build_warning {
        state.set_status(warning.clone());
        state.build_warning = Some(warning);
    }
    state.offer_skill(context.skill_offer);
    state.last_id = replay_start(storage);

    loop {
        // Poll new lines from storage.
        let fetched = {
            let guard = storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.read_lines(state.last_id + 1, FETCH_BATCH).ok()
        };
        for line in fetched.into_iter().flatten() {
            let ts = crate::export::format_time_of_day(line.timestamp_ns);
            state.last_id = line.id;
            state.push_stored(Some(line.id), ts, line.payload);
        }
        state.refresh_open_line();

        if state.auto_follow && !state.shown().is_empty() {
            let visible = terminal.size()?.height.saturating_sub(6) as usize;
            state.scroll_offset = state.shown().len().saturating_sub(visible);
        }

        // A running flash reports between key presses, not because of them.
        #[cfg(feature = "esp")]
        poll_flash(&mut state);
        poll_transfer(&mut state);

        if let Some(error) = state.terminal.as_ref().and_then(|link| link.take_error()) {
            state.set_status(error);
        }

        terminal.draw(|frame| render(frame, &state))?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == event::KeyEventKind::Release {
            continue;
        }

        if state.input_mode == InputMode::Terminal {
            state.terminal_key(key);
            continue;
        }
        if state.input_mode == InputMode::Normal && is_escape_key(key) {
            state.enter_terminal();
            continue;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => {
                    // A second Ctrl+C while the question is up leaves the
                    // daemon alone: quitting must never stop it by accident.
                    if state.input_mode == InputMode::QuitDaemon || state.request_quit() {
                        break;
                    }
                    continue;
                }
                KeyCode::Char('d') if state.input_mode == InputMode::Daemon => {
                    state.save_idle_default();
                    continue;
                }
                KeyCode::Char('b') => {
                    match send_break(&state) {
                        Ok(()) => state.note(
                            storage,
                            &format!("━━━ SERIAL BREAK ({DEFAULT_BREAK_MS}ms) SENT ━━━"),
                        ),
                        Err(e) => state.set_status(format!("BREAK failed: {e}")),
                    }
                    continue;
                }
                KeyCode::Char('s') if state.input_mode == InputMode::Normal => {
                    state.input_mode = InputMode::SendFile;
                    state.input.clear();
                    state.set_status("Enter a file path to send (ZMODEM)");
                    continue;
                }
                KeyCode::Char('r') if state.input_mode == InputMode::Normal => {
                    state.input_mode = InputMode::RecvFile;
                    state.input.clear();
                    state.set_status("Enter a directory to receive into (ZMODEM)");
                    continue;
                }
                KeyCode::Char('p') if state.input_mode == InputMode::Normal => {
                    // Readline's keys, for the audience that lives in a
                    // terminal. Up and Down scroll the log here, so the
                    // history needs its own pair. Ctrl+P used to open the
                    // settings, which F2 already does.
                    state.history_back();
                    continue;
                }
                KeyCode::Char('n') if state.input_mode == InputMode::Normal => {
                    state.history_forward();
                    continue;
                }
                KeyCode::Char('k') => {
                    // On the HTTP screen the same key means the same thing it
                    // means everywhere: let go of what is held.
                    #[cfg(feature = "rest")]
                    if state.input_mode == InputMode::Rest {
                        state.stop_rest();
                        continue;
                    }
                    let config = state.config.clone();
                    state.toggle_connection(&config);
                    continue;
                }
                KeyCode::Char('t') => {
                    state.show_timestamps = !state.show_timestamps;
                    state.set_status(if state.show_timestamps {
                        "Timestamps on"
                    } else {
                        "Timestamps off"
                    });
                    continue;
                }
                KeyCode::Char('x') if state.input_mode == InputMode::Normal => {
                    state.begin_clear_capture();
                    continue;
                }
                KeyCode::Char('g') if state.input_mode == InputMode::Normal => {
                    let visible = terminal.size()?.height.saturating_sub(6) as usize;
                    state.begin_lines(visible);
                    continue;
                }
                KeyCode::Char('g') if state.input_mode == InputMode::Lines => {
                    state.end_lines();
                    continue;
                }
                KeyCode::Char('l') => {
                    // Only the view, exactly as the button in the window does.
                    // The buffer on disk is the record and is left alone.
                    state.lines.clear();
                    state.scroll_offset = 0;
                    state.auto_follow = true;
                    state.set_status("Display cleared");
                    continue;
                }
                KeyCode::Char('e') if state.input_mode == InputMode::Normal => {
                    state.input_mode = InputMode::Export;
                    state.input = state.suggested_export_path();
                    state.set_status("Up/Down picks the format, Tab the scope");
                    continue;
                }
                KeyCode::Char('f') if state.input_mode == InputMode::Normal => {
                    state.input_mode = InputMode::Filter;
                    state.input = state.filter.clone();
                    state.set_status("Type a pattern, Enter to apply");
                    continue;
                }
                KeyCode::Char('o') => {
                    state.control_codes = !state.control_codes;
                    state.set_status(if state.control_codes {
                        "Control codes interpreted"
                    } else {
                        "Control codes shown as received"
                    });
                    continue;
                }
                KeyCode::Char('h') => {
                    state.hex_view = !state.hex_view;
                    state.set_status(if state.hex_view {
                        "Hex view on"
                    } else {
                        "Text view on"
                    });
                    continue;
                }
                // A Ctrl chord nobody binds is not text. AltGr arrives as
                // Ctrl+Alt on Windows and does type characters, so it passes.
                KeyCode::Char(_) if !key.modifiers.contains(KeyModifiers::ALT) => continue,
                _ => {}
            }
        }

        match key.code {
            KeyCode::F(1) => {
                state.input_mode = toggle(&state.input_mode, InputMode::About);
                continue;
            }
            KeyCode::F(2) => {
                state.input_mode = toggle(&state.input_mode, InputMode::Configure);
                continue;
            }
            KeyCode::F(3) => {
                state.input_mode = toggle(&state.input_mode, InputMode::Signals);
                continue;
            }
            #[cfg(feature = "esp")]
            KeyCode::F(6) => {
                state.input_mode = toggle(&state.input_mode, InputMode::Flash);
                continue;
            }
            KeyCode::F(9) => {
                state.input_mode = toggle(&state.input_mode, InputMode::Daemon);
                state.input.clear();
                if state.input_mode == InputMode::Daemon {
                    state.refresh_daemon();
                    if let Some(view) = &state.daemon_view {
                        state.input = crate::lifecycle::IdleTimeout(Duration::from_secs(
                            view.lifecycle.idle_seconds,
                        ))
                        .to_string();
                    }
                }
                continue;
            }
            #[cfg(feature = "rest")]
            KeyCode::F(7) => {
                state.input_mode = toggle(&state.input_mode, InputMode::Rest);
                if state.input_mode == InputMode::Rest {
                    // The state is fetched on open rather than kept, because
                    // the command line and the window can change it too.
                    state.refresh_rest();
                    state.rest_form = RestForm::default();
                    if let Some(rest) = state.rest_state.as_ref() {
                        state.rest_form.bind.clone_from(&rest.bind);
                        state.rest_form.port = rest.port.to_string();
                    }
                } else {
                    state.rest_form.token.clear();
                }
                continue;
            }
            KeyCode::F(5) => {
                if state.macro_names.is_empty() {
                    state.set_status("No macros are configured");
                } else {
                    state.input_mode = toggle(&state.input_mode, InputMode::Macros);
                }
                continue;
            }
            KeyCode::F(4) => {
                match send_break(&state) {
                    Ok(()) => state.note(
                        storage,
                        &format!("━━━ SERIAL BREAK ({DEFAULT_BREAK_MS}ms) SENT ━━━"),
                    ),
                    Err(e) => state.set_status(format!("BREAK failed: {e}")),
                }
                continue;
            }
            KeyCode::F(8) => {
                if color::ui_is_locked() {
                    state.set_status("Colour is controlled by --color or NO_COLOR");
                } else {
                    state.color_enabled = !state.color_enabled;
                    match color::save_preference(state.color_enabled) {
                        Ok(()) => state.set_status(if state.color_enabled {
                            "Capture colours on"
                        } else {
                            "Capture colours off"
                        }),
                        Err(error) => {
                            state.set_status(format!("Could not save colour preference: {error}"));
                        }
                    }
                }
                continue;
            }
            // The modes with a mark or a question of their own end it in their
            // own branch below; going straight to Normal would leave it set.
            KeyCode::Esc
                if !matches!(
                    state.input_mode,
                    InputMode::Lines | InputMode::ClearCapture | InputMode::DeleteLines
                ) =>
            {
                if state.input_mode == InputMode::Filter {
                    state.filter.clear();
                    state.set_status("Filter cleared");
                } else {
                    state.set_status("Ready");
                }
                state.input_mode = InputMode::Normal;
                state.input.clear();
                #[cfg(feature = "rest")]
                state.rest_form.token.clear();
                continue;
            }
            _ => {}
        }

        if state.input_mode == InputMode::SkillOffer {
            match key.code {
                KeyCode::Char('y') => state.answer_skill_offer(true),
                KeyCode::Char('n') => state.answer_skill_offer(false),
                _ => {}
            }
            continue;
        }

        if state.input_mode == InputMode::QuitDaemon {
            let quit = match key.code {
                KeyCode::Char('y') => state.answer_quit(true, false),
                KeyCode::Char('n') => state.answer_quit(false, false),
                KeyCode::Char('Y') => state.answer_quit(true, true),
                KeyCode::Char('N') => state.answer_quit(false, true),
                _ => false,
            };
            if quit {
                break;
            }
            continue;
        }

        if state.input_mode == InputMode::ClearCapture {
            // Deleting takes a letter of its own: Enter does nothing here, and
            // so does any other key.
            match key.code {
                KeyCode::Char('a') => state.answer_clear_capture(storage, true),
                KeyCode::Char('d') => state.answer_clear_capture(storage, false),
                KeyCode::Esc => state.cancel_clear_capture(),
                _ => {}
            }
            continue;
        }

        if state.input_mode == InputMode::DeleteLines {
            // As with the whole capture: deleting takes a letter of its own,
            // Enter and every other key do nothing.
            match key.code {
                KeyCode::Char('a') => state.answer_delete_lines(true),
                KeyCode::Char('d') => state.answer_delete_lines(false),
                KeyCode::Esc => state.cancel_delete_lines(),
                _ => {}
            }
            continue;
        }

        if state.input_mode == InputMode::Lines {
            let visible = terminal.size()?.height.saturating_sub(6) as usize;
            let page = isize::try_from(visible.max(2) - 1).unwrap_or(1);
            match key.code {
                KeyCode::Up => state.move_mark(-1, visible),
                KeyCode::Down => state.move_mark(1, visible),
                KeyCode::PageUp => state.move_mark(-page, visible),
                KeyCode::PageDown => state.move_mark(page, visible),
                KeyCode::Home => state.move_mark(isize::MIN / 2, visible),
                KeyCode::End => state.move_mark(isize::MAX / 2, visible),
                KeyCode::Char('a') => state.begin_delete_lines(true),
                KeyCode::Char('b') => state.begin_delete_lines(false),
                KeyCode::Esc => state.end_lines(),
                _ => {}
            }
            continue;
        }

        if state.input_mode == InputMode::Daemon {
            match key.code {
                KeyCode::Enter => state.apply_idle(),
                KeyCode::Tab => state.cycle_on_quit(),
                KeyCode::Char(c) => state.input.push(c),
                KeyCode::Backspace => {
                    state.input.pop();
                }
                _ => {}
            }
            continue;
        }

        if state.input_mode == InputMode::Configure {
            handle_configure_key(&mut state, key.code, storage);
            continue;
        }

        if state.input_mode == InputMode::Signals {
            handle_signals_key(&mut state, key.code);
            continue;
        }

        if state.input_mode == InputMode::Macros {
            handle_macros_key(&mut state, key.code);
            continue;
        }

        // The file prompt appends and trims text, it has no cursor, so the
        // arrows are free there to pick the protocol.
        if matches!(state.input_mode, InputMode::SendFile | InputMode::RecvFile)
            && matches!(key.code, KeyCode::Up | KeyCode::Down)
        {
            state.transfer_proto = if key.code == KeyCode::Up {
                state.transfer_proto.previous()
            } else {
                state.transfer_proto.next()
            };
            continue;
        }

        #[cfg(feature = "rest")]
        if state.input_mode == InputMode::Rest {
            match key.code {
                KeyCode::Tab => state.rest_form.field = state.rest_form.field.next(),
                KeyCode::BackTab => state.rest_form.field = state.rest_form.field.previous(),
                KeyCode::Enter => start_rest(&mut state),
                KeyCode::Char(c) => state.rest_form.active().push(c),
                KeyCode::Backspace => {
                    state.rest_form.active().pop();
                }
                _ => {}
            }
            continue;
        }

        #[cfg(feature = "esp")]
        if state.input_mode == InputMode::Flash {
            // While espflash runs the panel only reports; Esc closes it and
            // leaves the run alone, because the reconnect still has to happen.
            if state.flash_running.is_none() {
                match key.code {
                    KeyCode::Enter => start_flash(&mut state, runtime),
                    KeyCode::Up => state.flash_reset = state.flash_reset.previous(),
                    KeyCode::Down => state.flash_reset = state.flash_reset.next(),
                    KeyCode::Tab => state.flash_form.next(),
                    KeyCode::BackTab => state.flash_form.previous(),
                    KeyCode::Char(c) => state.flash_text().push(c),
                    KeyCode::Backspace => {
                        state.flash_text().pop();
                    }
                    _ => {}
                }
            }
            continue;
        }

        if state.input_mode == InputMode::Export {
            match key.code {
                // The arrows pick the format, Tab the scope: the prompt has no
                // cursor, so both are free here.
                KeyCode::Up | KeyCode::Down => {
                    state.export_format = if key.code == KeyCode::Up {
                        previous_export_format(state.export_format)
                    } else {
                        next_export_format(state.export_format)
                    };
                    state.input = state.suggested_export_path();
                }
                KeyCode::Tab => {
                    state.export_all = !state.export_all;
                }
                KeyCode::Enter => run_export(&mut state, storage),
                KeyCode::Char(c) => state.input.push(c),
                KeyCode::Backspace => {
                    state.input.pop();
                }
                _ => {}
            }
            continue;
        }

        if state.input_mode == InputMode::Filter {
            match key.code {
                KeyCode::Enter => {
                    state.filter = state.input.trim().to_string();
                    let note = if state.filter.is_empty() {
                        "Filter cleared".to_string()
                    } else {
                        format!("Filtering on '{}'", state.filter)
                    };
                    state.input.clear();
                    state.input_mode = InputMode::Normal;
                    state.set_status(&note);
                }
                KeyCode::Char(c) => state.input.push(c),
                KeyCode::Backspace => {
                    state.input.pop();
                }
                _ => {}
            }
            continue;
        }

        // The About page only reads; Esc and F1 close it above.
        if state.input_mode == InputMode::About {
            continue;
        }

        match key.code {
            KeyCode::Char('q')
                if state.input_mode == InputMode::Normal && state.input.is_empty() =>
            {
                if state.request_quit() {
                    break;
                }
            }
            KeyCode::Char(c) => state.input.push(c),
            KeyCode::Backspace => {
                state.input.pop();
            }
            KeyCode::Enter => handle_enter(&mut state, runtime, storage),
            KeyCode::Up => {
                state.auto_follow = false;
                state.scroll_offset = state.scroll_offset.saturating_sub(1);
            }
            KeyCode::Down => {
                let visible = terminal.size()?.height.saturating_sub(6) as usize;
                let max = state.shown().len().saturating_sub(visible);
                state.scroll_offset = (state.scroll_offset + 1).min(max);
                state.auto_follow = state.scroll_offset >= max;
            }
            KeyCode::PageUp => {
                state.auto_follow = false;
                state.scroll_offset = state.scroll_offset.saturating_sub(20);
            }
            KeyCode::PageDown => {
                let visible = terminal.size()?.height.saturating_sub(6) as usize;
                let max = state.shown().len().saturating_sub(visible);
                state.scroll_offset = (state.scroll_offset + 20).min(max);
                state.auto_follow = state.scroll_offset >= max;
            }
            KeyCode::End => state.auto_follow = true,
            _ => {}
        }
    }

    if let Some(link) = &state.terminal {
        link.finish();
    }
    Ok(())
}

/// The id the first poll continues after: the screen keeps
/// `MAX_VISIBLE_LINES`, so reading a long capture from its first line would
/// only fetch what is dropped again.
fn replay_start(storage: &Arc<std::sync::Mutex<SqliteStorage>>) -> i64 {
    let last = storage
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .last_id()
        .unwrap_or(0);
    start_after(last, MAX_VISIBLE_LINES)
}

/// The id to continue after so that at most `keep` lines follow `last`.
fn start_after(last: i64, keep: usize) -> i64 {
    last.saturating_sub(i64::try_from(keep).unwrap_or(i64::MAX))
        .max(0)
}

fn toggle(current: &InputMode, target: InputMode) -> InputMode {
    if *current == target {
        InputMode::Normal
    } else {
        target
    }
}

/// Set DTR or RTS from the signals screen.
///
/// The lines cannot be read back from the hardware, so the screen shows what
/// was last set from here rather than claiming to know the pin.
fn handle_signals_key(state: &mut AppState, key: KeyCode) {
    let line = match key {
        KeyCode::Char('d' | 'D') => ControlLine::Dtr,
        KeyCode::Char('r' | 'R') => ControlLine::Rts,
        _ => return,
    };

    let level = line.level(state).after_click() == crate::standalone::SignalLine::High;
    let event = line.event(level);
    match state.act(&event) {
        Ok(()) => {
            line.record(state, level);
            let level = if level { "ASSERTED" } else { "RELEASED" };
            state.set_status(format!("{}={level}", line.label()));
        }
        // Nothing is recorded on failure: the line did not move.
        Err(e) => state.set_status(format!("{} failed: {e}", line.label())),
    }
}

/// Longest run of espflash output the panel keeps.
#[cfg(feature = "esp")]
const MAX_FLASH_LOG_LINES: usize = 500;

/// Start espflash with the port released, and remember how to get it back.
///
/// Same shape as the window: releasing is part of the operation rather than
/// something to remember, and reconnecting happens whatever the outcome.
#[cfg(feature = "esp")]
fn start_flash(state: &mut AppState, runtime: &tokio::runtime::Handle) {
    let path = state.input.trim().to_string();
    if path.is_empty() {
        state.set_status("Name a firmware image first");
        return;
    }
    if !std::path::Path::new(&path).is_file() {
        state.set_status(format!("No file at '{path}'"));
        return;
    }
    if state.toggle.is_none() {
        state.set_status("This terminal does not own the port, so it cannot release it");
        return;
    }
    if let Some(remote) = &state.remote {
        state.set_status(crate::standalone::remote_flash_refusal(remote));
        return;
    }

    // Release first: a failure here means espflash would have found the port
    // busy, so the operation stops before it starts.
    let config = state.config.clone();
    if state.connected {
        state.toggle_connection(&config);
        if state.connected {
            return; // toggle_connection has already said why
        }
    }

    let (line_tx, line_rx) = tokio::sync::mpsc::unbounded_channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let port = state.port_name.clone();
    let reset = state.flash_reset;
    let layout = state.flash_form.layout();
    runtime.spawn(async move {
        let result =
            crate::esp::flash_with_progress(&port, &path, None, reset, &layout, Some(&line_tx))
                .await;
        let _ = done_tx.send(result);
    });

    state.flash_log.clear();
    state.flash_running = Some(RunningFlash {
        lines: line_rx,
        result: done_rx,
    });
    state.set_status("Flashing...");
}

/// A file transfer the daemon is running for this window.
struct RunningTransfer {
    send: bool,
    label: &'static str,
    result: std::sync::mpsc::Receiver<Result<String, String>>,
}

/// Run a transfer on a worker thread.
///
/// A ZMODEM transfer takes minutes. Run in the event loop it froze the
/// screen: the "Sending..." status never showed and Ctrl+C did nothing until
/// it ended. The daemon runs the protocol either way, so leaving the window
/// while it runs does not stop it.
fn start_transfer(state: &mut AppState, send: bool, path: String) {
    let proto = state.transfer_proto;
    let label = proto.label();
    if state.transfer_running.is_some() {
        state.set_status("A transfer is still running");
        return;
    }
    let Some(transfer) = state.transfer.clone() else {
        state.set_status(format!(
            "{label} {} failed: no hardware connection",
            if send { "send" } else { "receive" }
        ));
        return;
    };
    let (tx, result) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("devserial-transfer".into())
        .spawn(move || {
            let _ = tx.send(transfer(send, &path, proto));
        });
    match spawned {
        Ok(_) => {
            state.transfer_running = Some(RunningTransfer {
                send,
                label,
                result,
            });
        }
        Err(e) => state.set_status(format!("could not start the transfer: {e}")),
    }
}

/// Report a transfer that has ended.
fn poll_transfer(state: &mut AppState) {
    let Some(running) = state.transfer_running.as_ref() else {
        return;
    };
    let outcome = match running.result.try_recv() {
        Ok(outcome) => outcome,
        Err(std::sync::mpsc::TryRecvError::Empty) => return,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            Err("the transfer ended without a result".to_string())
        }
    };
    let (send, label) = (running.send, running.label);
    state.transfer_running = None;
    state.set_status(match (send, outcome) {
        (true, Ok(summary)) => format!("Sent {summary} via {label}"),
        (false, Ok(summary)) => format!("Received {summary}"),
        (true, Err(e)) => format!("{label} send failed: {e}"),
        (false, Err(e)) => format!("{label} receive failed: {e}"),
    });
}

/// Move finished lines into the log and finish the run when it ends.
#[cfg(feature = "esp")]
fn poll_flash(state: &mut AppState) {
    let Some(running) = state.flash_running.as_mut() else {
        return;
    };

    let mut fresh = Vec::new();
    while let Ok(line) = running.lines.try_recv() {
        fresh.push(line.text);
    }
    let outcome = match running.result.try_recv() {
        Ok(result) => Some(result),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
            Some(Err("the operation ended without an answer".to_string()))
        }
    };
    // Drain again after the result: the last lines of a failure are the ones
    // that would otherwise never appear.
    if outcome.is_some() {
        while let Ok(line) = running.lines.try_recv() {
            fresh.push(line.text);
        }
    }

    state.flash_log.extend(fresh);
    // A long flash writes thousands of lines and the head is not read.
    if state.flash_log.len() > MAX_FLASH_LOG_LINES {
        let excess = state.flash_log.len() - MAX_FLASH_LOG_LINES;
        state.flash_log.drain(..excess);
    }

    let Some(outcome) = outcome else {
        return;
    };
    state.flash_running = None;

    match &outcome {
        Ok(_) => state.set_status("Flash finished"),
        Err(e) => {
            state.flash_log.push(String::new());
            state.flash_log.push(e.clone());
            state.set_status("Flash failed, see the panel");
        }
    }

    // Reconnect in both cases: the port is free either way, and a terminal
    // left disconnected after a failed flash looks broken.
    let config = state.config.clone();
    state.toggle_connection(&config);
}

/// The channels of an espflash run that has not finished.
#[cfg(feature = "esp")]
struct RunningFlash {
    lines: tokio::sync::mpsc::UnboundedReceiver<crate::esp::OutputLine>,
    result: tokio::sync::oneshot::Receiver<Result<String, String>>,
}

/// One of the two control lines a person can set by hand.
#[derive(Clone, Copy)]
enum ControlLine {
    Dtr,
    Rts,
}

impl ControlLine {
    const fn label(self) -> &'static str {
        match self {
            Self::Dtr => "DTR",
            Self::Rts => "RTS",
        }
    }

    const fn level(self, state: &AppState) -> crate::standalone::SignalLine {
        match self {
            Self::Dtr => state.dtr_state,
            Self::Rts => state.rts_state,
        }
    }

    const fn record(self, state: &mut AppState, level: bool) {
        let level = crate::standalone::SignalLine::set(level);
        match self {
            Self::Dtr => state.dtr_state = level,
            Self::Rts => state.rts_state = level,
        }
    }

    const fn event(self, level: bool) -> crate::standalone::PortAction {
        match self {
            Self::Dtr => crate::standalone::PortAction::Signal {
                dtr: Some(level),
                rts: None,
            },
            Self::Rts => crate::standalone::PortAction::Signal {
                dtr: None,
                rts: Some(level),
            },
        }
    }
}

/// Run the macro the pressed digit points at.
fn handle_macros_key(state: &mut AppState, key: KeyCode) {
    let KeyCode::Char(c @ '1'..='9') = key else {
        return;
    };
    let index = c as usize - '1' as usize;
    let Some(name) = state.macro_names.get(index).cloned() else {
        state.set_status("No macro under that number");
        return;
    };

    let event = crate::standalone::PortAction::Macro { name: name.clone() };
    match state.act(&event) {
        Ok(()) => {
            // A macro drives DTR and RTS itself, so what was set from here no
            // longer says what the lines are.
            state.forget_signal_lines();
            state.set_status(format!("Ran '{name}'"));
            state.input_mode = InputMode::Normal;
        }
        Err(e) => state.set_status(format!("'{name}' failed: {e}")),
    }
}

/// Ask for a BREAK the same way every other hardware action is asked for.
///
/// The terminal used to hold the line low itself. That was a second
/// implementation of what the daemon already does, and it needed a port handle
/// this process no longer has.
fn send_break(state: &AppState) -> Result<(), String> {
    state.action.as_ref().map_or_else(
        || Err("no hardware connection".to_string()),
        |action| action(&crate::standalone::PortAction::Break { duration_ms: None }),
    )
}

fn handle_enter(
    state: &mut AppState,
    runtime: &tokio::runtime::Handle,
    storage: &Arc<std::sync::Mutex<SqliteStorage>>,
) {
    let _ = runtime;
    match state.input_mode {
        // An empty line is sent too: Enter alone answers a prompt, wakes a
        // console or accepts a default, and sends just the line ending.
        InputMode::Normal => {
            let mut data = state.input.as_bytes().to_vec();
            data.extend_from_slice(state.line_ending.suffix());
            let outcome = state.write.as_mut().map_or_else(
                || Err("no hardware connection".to_string()),
                |write| write.write_all(&data).map_err(|e| e.to_string()),
            );
            match outcome {
                // The line is remembered only once it was accepted. A refused
                // write used to land in the history anyway, so walking back
                // offered lines the device never saw.
                Ok(()) => {
                    if !state.input.is_empty() {
                        state.remember_sent(Some(storage));
                    }
                    state.input.clear();
                }
                Err(e) => state.set_status(format!("Send failed: {e}")),
            }
        }
        InputMode::SendFile if !state.input.is_empty() => {
            let path = std::mem::take(&mut state.input);
            state.input_mode = InputMode::Normal;
            let label = state.transfer_proto.label();
            state.set_status(format!("Sending '{path}' via {label}..."));
            // The daemon reads the file and runs the protocol. Reading it here
            // and pushing the bytes needed a port handle to run the protocol
            // on, and a modem protocol needs to read the answers as well as
            // write, which a one-way writer cannot do.
            start_transfer(state, true, path);
        }
        #[cfg(feature = "rest")]
        InputMode::Rest => start_rest(state),
        InputMode::RecvFile => {
            let dir = if state.input.is_empty() {
                ".".to_string()
            } else {
                std::mem::take(&mut state.input)
            };
            state.input_mode = InputMode::Normal;
            let label = state.transfer_proto.label();
            state.set_status(format!("Receiving into '{dir}' via {label}..."));
            start_transfer(state, false, dir);
        }
        _ => {}
    }
}

fn handle_configure_key(
    state: &mut AppState,
    code: KeyCode,
    storage: &Arc<std::sync::Mutex<SqliteStorage>>,
) {
    match code {
        KeyCode::Up => state.baud_index = state.baud_index.saturating_sub(1),
        KeyCode::Down => state.baud_index = (state.baud_index + 1).min(BAUD_PRESETS.len() - 1),
        KeyCode::Char(c @ '1'..='8') => {
            let index = (c as usize - '1' as usize).min(BAUD_PRESETS.len() - 1);
            state.baud_index = index;
        }
        KeyCode::Char('p' | 'P') => {
            state.config.parity = next_parity(state.config.parity);
        }
        KeyCode::Char('d' | 'D') => {
            state.config.data_bits = next_data_bits(state.config.data_bits);
        }
        KeyCode::Char('s' | 'S') => {
            state.config.stop_bits = if state.config.stop_bits == StopBits::ONE {
                StopBits::TWO
            } else {
                StopBits::ONE
            };
        }
        KeyCode::Char('f' | 'F') => {
            state.config.flow_control = next_flow_control(state.config.flow_control);
        }
        KeyCode::Char('e' | 'E') => {
            // Not part of the port settings the hardware is told about, so it
            // takes effect at once and needs no Enter.
            state.line_ending = state.line_ending.next();
            let label = state.line_ending.label();
            state.set_status(format!("Line ending: {label}"));
        }
        KeyCode::Enter => {
            state.config.baudrate = BAUD_PRESETS[state.baud_index];
            let config = state.config.clone();
            let result = state.reconfigure.as_ref().map_or_else(
                || Err("no hardware connection".to_string()),
                |reconfigure| reconfigure(&config),
            );

            match result {
                Ok(()) => {
                    let summary = state.config.framing_summary();
                    state.note(storage, &format!("━━━ RECONFIGURED: {summary} ━━━"));
                    state.set_status(format!("Port reconfigured to {summary}"));
                }
                Err(e) => state.set_status(format!("Reconfigure failed: {e}")),
            }
            state.input_mode = InputMode::Normal;
        }
        _ => {}
    }
}

const fn next_parity(current: Parity) -> Parity {
    match current {
        Parity::None => Parity::Even,
        Parity::Even => Parity::Odd,
        Parity::Odd => Parity::None,
    }
}

const fn next_data_bits(current: DataBits) -> DataBits {
    match current.get() {
        8 => DataBits::SEVEN,
        7 => DataBits::SIX,
        6 => DataBits::FIVE,
        _ => DataBits::EIGHT,
    }
}

const fn next_flow_control(current: FlowControl) -> FlowControl {
    match current {
        FlowControl::None => FlowControl::Software,
        FlowControl::Software => FlowControl::Hardware,
        FlowControl::Hardware => FlowControl::None,
    }
}

/// The input line and the title that says what the current mode expects.
fn render_prompt(frame: &mut Frame, state: &AppState, area: ratatui::layout::Rect) {
    #[cfg(feature = "esp")]
    let flash_label = state.flash_form.label();
    // Every title is owned: two of them carry the chosen protocol.
    let (prompt, title): (&str, String) = match state.input_mode {
        InputMode::Normal => (
            "> ",
            format!(
                " Enter send | Ctrl+P/N history | F2 config | F3 signals | F5 macros | F6 flash | F8 color | Ctrl+F filter | Ctrl+E export | Ctrl+L clear | Ctrl+G lines | Ctrl+K connect | Ctrl+B break | Ctrl+S/R file | Ctrl+T time ({}) | Ctrl+H hex | Ctrl+O codes | Ctrl+] terminal | F7 rest | F9 daemon | F1 about | Ctrl+C quit ",
                crate::export::DISPLAY_ZONE_NOTE
            ),
        ),
        InputMode::SendFile => ("Send File Path: ", transfer_title(state, "transmit")),
        InputMode::RecvFile => ("Recv Output Dir: ", transfer_title(state, "receive into")),
        InputMode::About => ("", " About devserial (Esc or F1 to close) ".to_string()),
        InputMode::Configure => (
            "",
            " Port settings: Enter applies, e cycles the line ending, Esc cancels ".to_string(),
        ),
        InputMode::Filter => (
            "Filter: ",
            " Show only lines containing this text (Enter to apply, Esc to clear) ".to_string(),
        ),
        InputMode::Signals => (
            "",
            " d toggles DTR, r toggles RTS (Esc to close) ".to_string(),
        ),
        InputMode::Macros => (
            "",
            " Press a number to run that macro (Esc to close) ".to_string(),
        ),
        InputMode::Export => ("Export to: ", export_title(state)),
        #[cfg(feature = "rest")]
        InputMode::Rest => ("", rest_title(state)),
        InputMode::Daemon => ("Idle period: ", daemon_title(state)),
        InputMode::QuitDaemon => ("", " Quit ".to_string()),
        InputMode::ClearCapture => ("", " Clear capture ".to_string()),
        InputMode::Lines => (
            "",
            " Up/Down/PgUp/PgDn/Home/End move the mark | a delete the lines above | b delete the lines below | Esc leave "
                .to_string(),
        ),
        InputMode::DeleteLines => ("", " Delete lines ".to_string()),
        InputMode::SkillOffer => ("", " AI tools ".to_string()),
        InputMode::Terminal => (
            "",
            if state.term_prefix {
                " Ctrl+] pressed: q back to lines | t take keyboard | r let go | Ctrl+] send it ".to_string()
            } else {
                " Terminal: every key goes to the device | Ctrl+] then q back to lines, t take keyboard, r let go ".to_string()
            },
        ),
        #[cfg(feature = "esp")]
        InputMode::Flash => (flash_label.as_str(), flash_title(state)),
    };

    #[cfg(feature = "rest")]
    if state.input_mode == InputMode::Rest {
        frame.render_widget(
            Paragraph::new(rest_form_line(&state.rest_form))
                .block(Block::default().borders(Borders::TOP).title(title)),
            area,
        );
        return;
    }

    #[cfg(feature = "esp")]
    let typed = if state.input_mode == InputMode::Flash {
        state.flash_shown()
    } else {
        state.input.as_str()
    };
    #[cfg(not(feature = "esp"))]
    let typed = state.input.as_str();
    frame.render_widget(
        Paragraph::new(format!("{prompt}{typed}"))
            .block(Block::default().borders(Borders::TOP).title(title)),
        area,
    );
}

/// The title of the firmware prompt.
#[cfg(feature = "esp")]
fn flash_title(state: &AppState) -> String {
    if state.flash_running.is_some() {
        " espflash is running \u{2014} the port comes back when it ends ".to_string()
    } else {
        format!(
            " Firmware image — reset: {} (Tab next field, Up/Down reset, Enter flashes, Esc cancels) ",
            state.flash_reset
        )
    }
}

/// What espflash has said so far.
#[cfg(feature = "esp")]
fn render_flash_popup(frame: &mut Frame, state: &AppState) {
    let area = centered_rect(75, 60, frame.area());
    frame.render_widget(ratatui::widgets::Clear, area);

    let mut lines = vec![
        Line::from(Span::styled(
            if state.flash_running.is_some() {
                "\u{26a1} Flashing"
            } else {
                "\u{26a1} Flash Firmware"
            },
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "The port is released while espflash runs and reconnected afterwards,",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            "whether it worked or not.",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            format!("Reset before connect: {}", state.flash_reset),
            Style::default().fg(Color::DarkGray),
        )),
    ];
    let mut chosen = 0;
    for ((label, _), value) in crate::protocol::EspFlashLayout::FORM
        .iter()
        .zip(&state.flash_form.lines)
    {
        if !value.trim().is_empty() {
            chosen += 1;
            lines.push(Line::from(Span::styled(
                format!("{label}: {}", value.trim()),
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
    lines.push(Line::from(""));

    // The tail is what is being read; the head of a long flash is not.
    let visible = area.height.saturating_sub(9 + chosen) as usize;
    let skip = state.flash_log.len().saturating_sub(visible.max(1));
    for line in state.flash_log.iter().skip(skip) {
        lines.push(Line::from(Span::styled(
            line.clone(),
            Style::default().fg(Color::White),
        )));
    }

    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

/// The title of the export prompt, naming the format and the scope.
fn export_title(state: &AppState) -> String {
    let scope = if state.export_all {
        "everything captured"
    } else {
        "what is on screen"
    };
    format!(
        " Write {scope} as {} (Up/Down format, Tab scope, Esc cancels) ",
        export_format_label(state.export_format)
    )
}

/// Start the HTTP interface with what the screen's fields say.
#[cfg(feature = "rest")]
fn start_rest(state: &mut AppState) {
    let request = match state.rest_form.request() {
        Ok(request) => request,
        Err(reason) => {
            state.set_status(reason);
            return;
        }
    };
    let outcome = state.rest.as_ref().map_or_else(
        || Err("no daemon connection".to_string()),
        |rest| rest(&request),
    );
    match outcome {
        Ok(rest) => {
            state.set_status(format!("REST listening on {}", rest.url()));
            state.rest_form.token.clear();
            state.rest_state = Some(rest);
        }
        Err(e) => {
            state.set_status(format!("REST did not start: {e}"));
            state.refresh_rest();
        }
    }
}

/// The HTTP screen's input line: three fields, the active one highlighted.
///
/// The token shows as one dot per character, so it does not land on screen,
/// in a screenshot or in a recording of the terminal.
#[cfg(feature = "rest")]
fn rest_form_line(form: &RestForm) -> Line<'static> {
    let field = |label: &str, value: String, active: bool| {
        let style = if active {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        let shown = if value.is_empty() && !active {
            "(configured)".to_string()
        } else {
            value
        };
        vec![
            Span::styled(
                format!("{label}: "),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(shown, style),
            Span::raw("   "),
        ]
    };
    let mut spans = field(
        "Address",
        form.bind.clone(),
        form.field == RestField::Address,
    );
    spans.extend(field(
        "Port",
        form.port.clone(),
        form.field == RestField::Port,
    ));
    spans.extend(field(
        "Token",
        "\u{2022}".repeat(form.token.chars().count()),
        form.field == RestField::Token,
    ));
    Line::from(spans)
}

/// What the HTTP interface screen says above the input line.
///
/// The state comes from the daemon, so another surface or the command line
/// changing it shows up here on the next open rather than being contradicted.
#[cfg(feature = "rest")]
fn rest_title(state: &AppState) -> String {
    let Some(rest) = state.rest_state.as_ref() else {
        return " REST: the daemon did not answer (Esc closes) ".to_string();
    };
    let head = if rest.listening {
        format!("listening on {}", rest.url())
    } else {
        format!("off, configured for {}", rest.url())
    };
    let token = if rest.token_required {
        ", token required"
    } else {
        ""
    };
    // A network bind needs TLS, and this screen has no field for a
    // certificate, so the title says where the daemon takes it from.
    let token = if rest.tls {
        format!("{token}, TLS")
    } else if rest
        .bind
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| !ip.is_loopback())
    {
        format!("{token}, needs tls_cert/tls_key under [rest]")
    } else {
        token.to_string()
    };
    rest.reason.as_deref().map_or_else(
        || format!(" REST {head}{token} | Tab next field, Enter starts, Ctrl+K stops, Esc closes "),
        |reason| {
            format!(
                " REST {head}{token} | last attempt: {reason} | Tab next field, Enter starts, Ctrl+K stops, Esc closes "
            )
        },
    )
}

/// How a format is written in the prompt.
const fn export_format_label(format: crate::export::ExportFormat) -> &'static str {
    use crate::export::ExportFormat;
    match format {
        ExportFormat::Txt => "TXT",
        ExportFormat::Csv => "CSV",
        ExportFormat::Jsonl => "JSONL",
    }
}

/// The next format, for a surface that cycles rather than lists.
const fn next_export_format(format: crate::export::ExportFormat) -> crate::export::ExportFormat {
    use crate::export::ExportFormat;
    match format {
        ExportFormat::Txt => ExportFormat::Csv,
        ExportFormat::Csv => ExportFormat::Jsonl,
        ExportFormat::Jsonl => ExportFormat::Txt,
    }
}

/// The previous format.
const fn previous_export_format(
    format: crate::export::ExportFormat,
) -> crate::export::ExportFormat {
    use crate::export::ExportFormat;
    match format {
        ExportFormat::Txt => ExportFormat::Jsonl,
        ExportFormat::Csv => ExportFormat::Txt,
        ExportFormat::Jsonl => ExportFormat::Csv,
    }
}

/// Write the export the prompt describes.
///
/// The scope is either the whole capture or exactly what the view shows, so an
/// export can be narrowed with the filter first.
fn run_export(state: &mut AppState, storage: &Arc<std::sync::Mutex<SqliteStorage>>) {
    let path = state.input.trim().to_string();
    if path.is_empty() {
        state.set_status("Name a destination file first");
        return;
    }

    let lines = match gather_export_lines(state, storage) {
        Ok(lines) => lines,
        Err(e) => {
            state.set_status(e);
            return;
        }
    };

    let count = lines.len();
    let path = crate::export::with_format_extension(&path, state.export_format);
    match crate::export::to_string(&lines, state.export_format)
        .map_err(|e| e.to_string())
        .and_then(|data| std::fs::write(&path, data).map_err(|e| e.to_string()))
    {
        Ok(()) => {
            state.input.clear();
            state.input_mode = InputMode::Normal;
            state.set_status(format!("Wrote {count} lines to {path}"));
        }
        Err(e) => state.set_status(format!("Export failed: {e}")),
    }
}

/// The lines an export covers.
fn gather_export_lines(
    state: &AppState,
    storage: &Arc<std::sync::Mutex<SqliteStorage>>,
) -> Result<Vec<crate::storage::StoredLine>, String> {
    if !state.export_all {
        // The view keeps formatted timestamps rather than the original
        // nanoseconds, so a screen export carries no usable time.
        return Ok(state
            .shown()
            .iter()
            .enumerate()
            .map(|(index, line)| crate::storage::StoredLine {
                id: i64::try_from(index + 1).unwrap_or(i64::MAX),
                timestamp_ns: 0,
                payload: line.payload.clone(),
            })
            .collect());
    }

    let guard = storage
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let total = guard
        .line_count()
        .map_err(|e| format!("Database error: {e}"))?;
    let count = u32::try_from(total.min(u64::from(crate::export::MAX_EXPORT_LINES))).unwrap_or(1);
    guard
        .read_lines(1, count.max(1))
        .map_err(|e| format!("Database read error: {e}"))
}

/// The title of the file prompt, naming the protocol and how to change it.
///
/// The only place the choice is advertised. Without it the arrows would be a
/// key nobody presses.
fn transfer_title(state: &AppState, verb: &'static str) -> String {
    // The daemon reads and writes the file, so on another machine the path
    // is one of that machine's.
    let whose = state
        .remote
        .as_ref()
        .map_or_else(String::new, |remote| format!(" on {remote}"));
    format!(
        " Path{whose} to {verb} \u{2014} {} (Up/Down changes it, Esc cancels) ",
        state.transfer_proto.label()
    )
}

/// The port as the status bar names it, with the machine when it is another.
fn port_label(state: &AppState) -> String {
    state.remote.as_ref().map_or_else(
        || state.port_name.clone(),
        |remote| format!("{} on {remote}", state.port_name),
    )
}

/// How the link reads in the status bar.
///
/// The same three states the graphical window shows, in the same words, so a
/// report from one is understood by someone looking at the other.
fn link_label(state: &AppState) -> String {
    match state.link.as_ref().map(|rx| rx.borrow().clone()) {
        Some(crate::reader::ConnectionState::Disconnected { attempts, .. }) => {
            format!("Link lost, retrying ({attempts})")
        }
        Some(crate::reader::ConnectionState::Reconnecting) => "Reconnecting".to_string(),
        // No reader means this window does not own the port; whoever does
        // answers the question.
        Some(crate::reader::ConnectionState::Connected) | None => "Connected".to_string(),
    }
}

/// The one-line bar above the buffer.
///
/// The link state sits right behind the port name, and the whole bar turns red
/// while the link is gone, so a device that vanished is noticed without
/// reading the text.
fn render_status_bar(
    frame: &mut Frame,
    state: &AppState,
    area: ratatui::layout::Rect,
    view: &str,
    status_text: &str,
    follow: &str,
) {
    let status = format!(
        " {} | {} | {} | {} | Lines: {} | View: {view} | {status_text}{follow}",
        port_label(state),
        link_label(state),
        state.config.framing_summary(),
        state.line_ending.label(),
        state.shown().len(),
    );
    render_bar(frame, state, area, status);
}

/// The bar above the terminal screen.
///
/// Who holds the keyboard decides whether a key reaches the device, so it
/// comes right after the link state, where a narrow window still shows it.
/// The line count and the line ending say nothing about the screen and are
/// left out.
fn render_terminal_status_bar(
    frame: &mut Frame,
    state: &AppState,
    area: ratatui::layout::Rect,
    status_text: &str,
    keyboard: &str,
) {
    let status = terminal_status_text(state, status_text, keyboard);
    render_bar(frame, state, area, status);
}

fn terminal_status_text(state: &AppState, status_text: &str, keyboard: &str) -> String {
    // `status_text` is either empty or " [message] | ", made for the end of
    // the line bar; here it is the last field.
    let message = status_text
        .strip_suffix(" | ")
        .map_or_else(String::new, |msg| format!(" |{msg}"));
    format!(
        " {} | {} | {keyboard} | {} | View: terminal{message}",
        state.port_name,
        link_label(state),
        state.config.framing_summary(),
    )
}

fn render_bar(frame: &mut Frame, state: &AppState, area: ratatui::layout::Rect, status: String) {
    let bar = if state.link_is_down() {
        Style::default().bg(Color::Red)
    } else {
        Style::default().bg(Color::DarkGray)
    };
    frame.render_widget(Paragraph::new(status).style(bar), area);
}

fn render(frame: &mut Frame, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // status bar
            Constraint::Min(5),    // buffer
            Constraint::Length(3), // input
        ])
        .split(frame.area());

    let follow = if state.auto_follow {
        "AUTO-FOLLOW"
    } else {
        "PAUSED"
    };
    let status_text = state
        .status_msg
        .as_ref()
        .filter(|(_, created)| created.elapsed() < STATUS_TTL)
        .map_or_else(String::new, |(msg, _)| format!(" [{msg}] | "));

    let view = match (state.show_timestamps, state.hex_view) {
        _ if state.input_mode == InputMode::Terminal => "terminal",
        (true, true) => "time+hex",
        (true, false) => "time",
        (false, true) => "hex",
        (false, false) => "raw",
    };
    if state.input_mode == InputMode::Terminal {
        let keyboard = state
            .terminal
            .as_ref()
            .map_or_else(String::new, |link| link.keyboard_label());
        render_terminal_status_bar(frame, state, chunks[0], &status_text, &keyboard);
        render_terminal_screen(frame, state, chunks[1]);
        render_prompt(frame, state, chunks[2]);
        return;
    }
    render_status_bar(frame, state, chunks[0], view, &status_text, follow);

    let visible_height = chunks[1].height as usize;
    let shown = state.shown();
    let end = (state.scroll_offset + visible_height).min(shown.len());
    let visible: Vec<Line> = shown
        .iter()
        .skip(state.scroll_offset)
        .take(end.saturating_sub(state.scroll_offset))
        .map(|line| {
            let (timestamp, payload) = (&line.timestamp, &line.payload);
            let body = payload_text(payload, state.hex_view, state.control_codes);
            let tone = if state.hex_view {
                Tone::Plain
            } else {
                color::classify(payload)
            };
            let mut spans = Vec::with_capacity(2);
            if state.show_timestamps {
                spans.push(Span::styled(
                    format!("{timestamp} "),
                    if state.color_enabled {
                        Style::default().fg(Color::DarkGray)
                    } else {
                        Style::default()
                    },
                ));
            }
            spans.extend(body_spans(state, payload, body, tone));
            let marked =
                state.input_mode != InputMode::Normal && line.id.is_some() && line.id == state.mark;
            if marked {
                // The arrow is for a terminal without colour, which would show
                // no difference between this line and the others.
                spans.insert(0, Span::raw("▶ "));
                return Line::from(spans).style(Style::default().add_modifier(Modifier::REVERSED));
            }
            Line::from(spans)
        })
        .collect();

    frame.render_widget(
        Paragraph::new(visible).block(Block::default().borders(Borders::NONE)),
        chunks[1],
    );

    let mut scrollbar_state = ScrollbarState::new(shown.len())
        .position(state.scroll_offset)
        .viewport_content_length(visible_height);
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight),
        chunks[1],
        &mut scrollbar_state,
    );

    render_prompt(frame, state, chunks[2]);

    match state.input_mode {
        InputMode::About => render_about_popup(frame),
        InputMode::Configure => render_configure_popup(frame, state),
        InputMode::Signals => render_signals_popup(frame, state),
        InputMode::Macros => render_macros_popup(frame, state),
        #[cfg(feature = "esp")]
        InputMode::Flash => render_flash_popup(frame, state),
        InputMode::QuitDaemon => render_quit_daemon_popup(frame, state),
        InputMode::ClearCapture => render_clear_capture_popup(frame, state),
        InputMode::DeleteLines => render_delete_lines_popup(frame, state),
        InputMode::SkillOffer => render_skill_offer_popup(frame, state),
        _ => {}
    }
}

/// The question on quit: stop the daemon too, and what that would end.
fn render_quit_daemon_popup(frame: &mut Frame, state: &AppState) {
    let area = centered_rect(60, 45, frame.area());
    frame.render_widget(ratatui::widgets::Clear, area);
    let mut lines = vec![
        Line::from(Span::styled(
            "Stop the daemon too?",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    if let Some(view) = &state.daemon_view {
        for line in view.what_stopping_ends(crate::protocol::LeaseKind::Tui) {
            lines.push(Line::from(line));
        }
    }
    lines.extend([
        Line::from(""),
        Line::from("y  stop it        n  leave it running"),
        Line::from("Y  always stop    N  always leave it running"),
        Line::from("Esc  do not quit"),
    ]);
    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" Quit ")),
        area,
    );
}

/// The question before the capture is emptied, and the letters that answer it.
/// The question before the lines on one side of a line are deleted: how many
/// go, which line is pointed at, and the three answers.
fn render_delete_lines_popup(frame: &mut Frame, state: &AppState) {
    use crate::standalone::LineSide;
    let area = centered_rect(66, 50, frame.area());
    frame.render_widget(ratatui::widgets::Clear, area);
    let mut lines = Vec::new();
    let mut deletable = false;
    if let Some(question) = &state.delete_question {
        let (word, id) = match question.side {
            LineSide::Above(id) => ("above", id),
            LineSide::Below(id) => ("below", id),
        };
        match &question.count {
            Ok(0) => lines.push(Line::from(format!("There is no line {word} this one."))),
            Ok(count) => {
                deletable = true;
                lines.push(Line::from(Span::styled(
                    format!(
                        "Delete the {count} lines {word} line {id} of {}?",
                        state.port_name
                    ),
                    Style::default().add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(""));
                lines.push(Line::from("It is the record of what the device sent. Once"));
                lines.push(Line::from("deleted it can only come back from the copy."));
            }
            Err(e) => lines.push(Line::from(format!("The lines could not be counted: {e}"))),
        }
        lines.push(Line::from(""));
        lines.push(Line::from(format!(
            "The line itself stays: {}",
            question.line
        )));
    }
    lines.push(Line::from(""));
    if deletable {
        lines.push(Line::from(
            "a  copy the capture to the archive folder, then delete",
        ));
        lines.push(Line::from("d  delete without a copy"));
    }
    lines.push(Line::from("Esc  keep them"));
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Delete lines "),
        ),
        area,
    );
}

fn render_clear_capture_popup(frame: &mut Frame, state: &AppState) {
    let area = centered_rect(66, 45, frame.area());
    frame.render_widget(ratatui::widgets::Clear, area);
    let mut lines = Vec::new();
    match &state.capture_summary {
        Some(Ok((0, _))) => lines.push(Line::from("The capture of this port is empty.")),
        Some(Ok((count, bytes))) => {
            lines.push(Line::from(Span::styled(
                format!(
                    "Delete all {count} lines ({} KiB) from the capture of {}?",
                    bytes.div_ceil(1024),
                    state.port_name
                ),
                Style::default().add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from("It is the record of what the device sent. Once"));
            lines.push(Line::from("deleted it can only come back from the copy."));
        }
        Some(Err(e)) => lines.push(Line::from(format!("The capture could not be read: {e}"))),
        None => {}
    }
    lines.push(Line::from(""));
    if matches!(state.capture_summary, Some(Ok((count, _))) if count > 0) {
        lines.push(Line::from(
            "a  copy it to the archive folder, then clear it",
        ));
        lines.push(Line::from("d  clear it without a copy"));
    }
    lines.push(Line::from("Esc  keep it"));
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Clear capture "),
        ),
        area,
    );
}

/// The agent skill offer: where it would go, and the three answers.
fn render_skill_offer_popup(frame: &mut Frame, state: &AppState) {
    let Some(offer) = &state.skill_offer else {
        return;
    };
    let area = centered_rect(70, 50, frame.area());
    frame.render_widget(ratatui::widgets::Clear, area);
    let mut lines = vec![
        Line::from(Span::styled(
            crate::agent_skill::Offer::QUESTION,
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    lines.extend(
        offer
            .lines()
            .iter()
            .map(|line| Line::from(format!("  {line}"))),
    );
    lines.extend([
        Line::from(""),
        Line::from("y  install        n  not here, do not ask again"),
        Line::from("Esc  ask next time"),
    ]);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title(" AI tools ")),
        area,
    );
}

/// What the daemon screen says above its input line.
fn daemon_title(state: &AppState) -> String {
    let on_quit = match state.on_quit {
        crate::config::OnQuit::Ask => "ask",
        crate::config::OnQuit::Stop => "stop",
        crate::config::OnQuit::Keep => "keep",
    };
    let Some(view) = &state.daemon_view else {
        return format!(" Daemon not reachable | on quit: {on_quit} (Tab) | Esc closes ");
    };
    let life = &view.lifecycle;
    let period = if life.idle_seconds == 0 {
        "never stops by itself".to_string()
    } else {
        format!(
            "idle {} ({})",
            crate::lifecycle::IdleTimeout(Duration::from_secs(life.idle_seconds)),
            life.source
        )
    };
    let holds = if life.leases.is_empty() {
        life.stops_in_seconds.map_or_else(String::new, |seconds| {
            format!(", stops in {}", crate::lifecycle::format_remaining(seconds))
        })
    } else {
        let names: Vec<String> = life.leases.iter().map(ToString::to_string).collect();
        format!(", held by {}", names.join(", "))
    };
    let save = state.config_file.as_ref().map_or_else(String::new, |path| {
        format!(" | Ctrl+D save as default to {}", path.display())
    });
    let build = if state.build_warning.is_some() {
        " | other build, see devserial daemon --status"
    } else {
        ""
    };
    format!(
        " Daemon: {period}{holds}{build} | on quit: {on_quit} (Tab) | Enter apply now{save} | Esc closes "
    )
}

/// Render a payload for the active view.
///
/// The hex dump uses the same grouping as the GUI, so both monitors show one
/// byte stream in one form.
fn payload_text(payload: &str, hex_view: bool, control_codes: bool) -> String {
    if hex_view {
        crate::hex::format_dump(payload.as_bytes())
    } else if control_codes {
        crate::control::interpret(payload).into_owned()
    } else {
        // Shown as received, but escaped: an ESC written to this terminal
        // would act on the TUI's own screen.
        crate::control::visible(payload).into_owned()
    }
}

/// The payload of one line as spans: in the device's own colours when it
/// sent any and they are shown, otherwise in the colour of what it says.
fn body_spans(state: &AppState, payload: &str, body: String, tone: Tone) -> Vec<Span<'static>> {
    if state.color_enabled
        && state.control_codes
        && !state.hex_view
        && crate::control::is_styled(payload)
    {
        // The device coloured the line itself; its colours win over the
        // guess from what the line says.
        return crate::control::segments(payload)
            .into_iter()
            .map(|segment| Span::styled(segment.text, sgr_style(segment.style)))
            .collect();
    }
    let style = if state.color_enabled {
        tone_color(tone).map_or_else(Style::default, |color| Style::default().fg(color))
    } else {
        Style::default()
    };
    vec![Span::styled(body, style)]
}

/// A device's SGR style as the terminal draws it.
///
/// Indexed colours stay indexed, so the user's terminal shows them in its own
/// palette, as it would show the device directly.
/// Ctrl+], the key that leaves the terminal view, as telnet uses it.
///
/// A terminal without the kitty protocol reports it as Ctrl+5, since both
/// send the byte 0x1d.
const fn is_escape_key(key: event::KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char(']' | '5'))
}

/// What a key pressed in the terminal view sends to the device.
fn term_input(key: event::KeyEvent) -> Option<crate::terminal::TermInput> {
    use crate::terminal::{KeyCode as Code, TermInput, TermKey};
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let code = match key.code {
        KeyCode::Char(c) if !ctrl && !alt => return Some(TermInput::Text(c.to_string())),
        KeyCode::Char(c) => Code::Char(c),
        KeyCode::Enter => Code::Enter,
        KeyCode::Tab => Code::Tab,
        KeyCode::BackTab => {
            return Some(TermInput::Key {
                key: TermKey {
                    shift: true,
                    ..TermKey::plain(Code::Tab)
                },
                repeat: None,
            });
        }
        KeyCode::Backspace => Code::Backspace,
        KeyCode::Esc => Code::Escape,
        KeyCode::Up => Code::Up,
        KeyCode::Down => Code::Down,
        KeyCode::Left => Code::Left,
        KeyCode::Right => Code::Right,
        KeyCode::Home => Code::Home,
        KeyCode::End => Code::End,
        KeyCode::PageUp => Code::PageUp,
        KeyCode::PageDown => Code::PageDown,
        KeyCode::Insert => Code::Insert,
        KeyCode::Delete => Code::Delete,
        KeyCode::F(n @ 1..=12) => Code::F(n),
        _ => return None,
    };
    Some(TermInput::Key {
        key: TermKey {
            code,
            ctrl,
            alt,
            shift,
        },
        repeat: None,
    })
}

/// The screen the daemon keeps for the port, cell for cell.
///
/// A screen taller than the area shows the rows around the cursor, which is
/// where a person types.
fn render_terminal_screen(frame: &mut Frame, state: &AppState, area: Rect) {
    let screen = state.terminal.as_ref().and_then(|link| link.screen());
    let Some(screen) = screen else {
        frame.render_widget(
            Paragraph::new("Waiting for the screen from the daemon…")
                .style(Style::default().fg(Color::DarkGray)),
            area,
        );
        return;
    };
    let height = usize::from(area.height);
    let first = (usize::from(screen.cursor.row) + 1).saturating_sub(height);
    let lines: Vec<Line> = screen
        .styles
        .as_ref()
        .map_or_else(
            || {
                screen
                    .lines
                    .iter()
                    .map(|text| Line::raw(text.clone()))
                    .collect::<Vec<_>>()
            },
            |rows| rows.iter().map(|spans| terminal_row(spans)).collect(),
        )
        .into_iter()
        .skip(first)
        .take(height)
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
    let row = usize::from(screen.cursor.row).saturating_sub(first);
    if screen.cursor.visible && row < height && screen.cursor.col < area.width {
        frame.set_cursor_position((
            area.x + screen.cursor.col,
            area.y + u16::try_from(row).unwrap_or(0),
        ));
    }
}

/// One row of the screen, its spans placed at their columns.
fn terminal_row(spans: &[crate::terminal::TermSpan]) -> Line<'static> {
    let mut out = Vec::with_capacity(spans.len() * 2);
    let mut col = 0usize;
    for span in spans {
        let at = usize::from(span.col);
        if at > col {
            out.push(Span::raw(" ".repeat(at - col)));
            col = at;
        }
        let piece = Span::styled(span.text.clone(), sgr_style(span.style.into()));
        col += piece.width();
        out.push(piece);
    }
    Line::from(out)
}

fn sgr_style(style: crate::control::Style) -> Style {
    let color = |c: crate::control::Color| match c {
        crate::control::Color::Indexed(i) => Color::Indexed(i),
        crate::control::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    };
    let mut out = Style::default();
    if let Some(fg) = style.fg {
        out = out.fg(color(fg));
    }
    if let Some(bg) = style.bg {
        out = out.bg(color(bg));
    }
    for (on, modifier) in [
        (style.bold, Modifier::BOLD),
        (style.dim, Modifier::DIM),
        (style.italic, Modifier::ITALIC),
        (style.underline, Modifier::UNDERLINED),
        (style.reverse, Modifier::REVERSED),
    ] {
        if on {
            out = out.add_modifier(modifier);
        }
    }
    out
}

const fn tone_color(tone: Tone) -> Option<Color> {
    match tone {
        Tone::Plain => None,
        Tone::Muted => Some(Color::DarkGray),
        Tone::Sent | Tone::Event => Some(Color::Cyan),
        Tone::Warning => Some(Color::Yellow),
        Tone::Error => Some(Color::Red),
    }
}

/// The control lines, with the levels last set from here.
fn render_signals_popup(frame: &mut Frame, state: &AppState) {
    let area = centered_rect(50, 35, frame.area());
    frame.render_widget(ratatui::widgets::Clear, area);

    let row = |label: &str, level: crate::standalone::SignalLine, key: char| {
        use crate::standalone::SignalLine;
        let (text, colour) = match level {
            SignalLine::High => ("ASSERTED", Color::Green),
            SignalLine::Low => ("RELEASED", Color::DarkGray),
            SignalLine::Unknown => ("unknown", Color::Yellow),
        };
        Line::from(vec![
            Span::styled(format!("  {key}  "), Style::default().fg(Color::Cyan)),
            Span::styled(
                format!("{label}  "),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(text, Style::default().fg(colour)),
        ])
    };

    let lines = vec![
        Line::from(Span::styled(
            "⇅ Control Lines",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        row("DTR", state.dtr_state, 'd'),
        row("RTS", state.rts_state, 'r'),
        Line::from(""),
        Line::from(Span::styled(
            "The levels shown are the ones last set from here; after a macro, or when",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            "the port was taken back, a line is unknown. The hardware cannot be read back.",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

/// The configured macros, numbered so a digit runs one.
fn render_macros_popup(frame: &mut Frame, state: &AppState) {
    let area = centered_rect(55, 45, frame.area());
    frame.render_widget(ratatui::widgets::Clear, area);

    let mut lines = vec![
        Line::from(Span::styled(
            "▷ Macros",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];

    // Nine at most: the picker is driven by the digits 1 to 9, and an entry
    // with no key would be an entry nobody can reach.
    for (index, name) in state.macro_names.iter().take(9).enumerate() {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {}  ", index + 1),
                Style::default().fg(Color::Cyan),
            ),
            Span::raw(name.clone()),
        ]));
    }
    if state.macro_names.len() > 9 {
        lines.push(Line::from(Span::styled(
            format!(
                "  … {} more, reachable from the command line",
                state.macro_names.len() - 9
            ),
            Style::default().fg(Color::DarkGray),
        )));
    }

    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn render_configure_popup(frame: &mut Frame, state: &AppState) {
    let area = centered_rect(65, 65, frame.area());
    frame.render_widget(ratatui::widgets::Clear, area);

    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                "⚙ Port Settings — ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(&state.port_name, Style::default().fg(Color::Yellow)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Baud Rate (Up/Down or 1-8):",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
    ];

    for (index, baud) in BAUD_PRESETS.iter().enumerate() {
        let selected = index == state.baud_index;
        let prefix = if selected { " ▶ " } else { "   " };
        let style = if selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        lines.push(Line::from(vec![
            Span::raw(format!("{prefix}[{}] ", index + 1)),
            Span::styled(format!("{baud:>7} baud"), style),
        ]));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            "Framing & Control:  ",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("[D]ata: {}  ", state.config.data_bits),
            Style::default().fg(Color::Green),
        ),
        Span::styled(
            format!("[P]arity: {}  ", state.config.parity),
            Style::default().fg(Color::Green),
        ),
        Span::styled(
            format!("[S]top: {}  ", state.config.stop_bits),
            Style::default().fg(Color::Green),
        ),
        Span::styled(
            format!("[F]low: {}", state.config.flow_control),
            Style::default().fg(Color::Green),
        ),
    ]));
    lines.push(Line::from(""));
    // Cyan rather than green: the four above are told to the hardware when
    // Enter is pressed, this one takes effect at once.
    lines.push(Line::from(Span::styled(
        format!("[E]nding: {}", state.line_ending.label()),
        Style::default().fg(Color::Cyan),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Press [Enter] to apply the port settings, [Esc] to cancel",
        Style::default().fg(Color::DarkGray),
    )));

    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" ⚙ Configure Serial Port ")
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .alignment(Alignment::Left),
        area,
    );
}

fn render_about_popup(frame: &mut Frame) {
    let area = centered_rect(65, 55, frame.area());
    frame.render_widget(ratatui::widgets::Clear, area);

    let bold = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);
    let text = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "devserial ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("v{}", env!("CARGO_PKG_VERSION")),
                Style::default().fg(Color::Yellow),
            ),
        ]),
        Line::from(""),
        Line::from(env!("CARGO_PKG_DESCRIPTION")),
        Line::from(""),
        Line::from(vec![
            Span::styled("Author:     ", bold),
            Span::raw(authors()),
        ]),
        Line::from(vec![
            Span::styled("License:    ", bold),
            Span::raw(env!("CARGO_PKG_LICENSE")),
        ]),
        Line::from(vec![
            Span::styled("Repository: ", bold),
            Span::styled(
                env!("CARGO_PKG_REPOSITORY"),
                Style::default().fg(Color::Blue),
            ),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Press Esc or F1 to close",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    frame.render_widget(
        Paragraph::new(text)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" ℹ About devserial ")
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .alignment(Alignment::Center),
        area,
    );
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_buffer_is_capped() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        for i in 0..(MAX_VISIBLE_LINES + 100) {
            state.push_line("00:00:00".into(), format!("line {i}"));
        }
        assert_eq!(state.lines.len(), MAX_VISIBLE_LINES);
        assert_eq!(
            state.lines.back().unwrap().payload,
            format!("line {}", MAX_VISIBLE_LINES + 99)
        );
    }

    #[test]
    fn framing_cycles_through_every_value() {
        let mut parity = Parity::None;
        for _ in 0..3 {
            parity = next_parity(parity);
        }
        assert_eq!(parity, Parity::None);

        let mut bits = DataBits::EIGHT;
        for _ in 0..4 {
            bits = next_data_bits(bits);
        }
        assert_eq!(bits, DataBits::EIGHT);

        let mut flow = FlowControl::None;
        for _ in 0..3 {
            flow = next_flow_control(flow);
        }
        assert_eq!(flow, FlowControl::None);
    }

    #[test]
    fn baud_index_follows_the_configuration() {
        let config = PortConfig {
            baudrate: 9600,
            ..PortConfig::default()
        };
        let state = AppState::new("/dev/x", &config);
        assert_eq!(BAUD_PRESETS[state.baud_index], 9600);
    }

    #[test]
    fn the_hex_view_shows_the_bytes_of_the_payload() {
        assert_eq!(payload_text("AB", false, true), "AB");
        assert_eq!(payload_text("AB", true, true), "41 42");
        assert_eq!(payload_text("", true, true), "");
        assert_eq!(payload_text("\x1b[JOK", false, true), "OK");
        assert_eq!(payload_text("\x1b[JOK", false, false), "\\x1b[JOK");
    }

    #[test]
    fn view_toggles_start_at_text_with_timestamps() {
        let state = AppState::new("/dev/x", &PortConfig::default());
        assert!(state.show_timestamps);
        assert!(!state.hex_view);
    }

    #[test]
    fn severity_colours_are_distinct() {
        assert_eq!(
            tone_color(color::classify("[ERROR] boom")),
            Some(Color::Red)
        );
        assert_eq!(
            tone_color(color::classify("[WARN] hmm")),
            Some(Color::Yellow)
        );
        assert_eq!(tone_color(color::classify("plain")), None);
    }

    #[test]
    fn mode_toggle_returns_to_normal() {
        assert!(matches!(
            toggle(&InputMode::About, InputMode::About),
            InputMode::Normal
        ));
        assert!(matches!(
            toggle(&InputMode::Normal, InputMode::About),
            InputMode::About
        ));
    }

    fn with_lines(payloads: &[&str]) -> AppState {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        for (index, payload) in payloads.iter().enumerate() {
            state.push_line(format!("00:00:{index:02}"), (*payload).to_string());
        }
        state
    }

    #[test]
    fn without_a_filter_everything_is_shown() {
        let state = with_lines(&["boot", "ready", "error 7"]);
        assert_eq!(state.shown().len(), 3);
    }

    #[test]
    fn a_filter_narrows_the_view_without_touching_the_buffer() {
        let mut state = with_lines(&["boot", "ready", "error 7", "error 9"]);
        state.filter = "error".to_string();
        let shown: Vec<&str> = state
            .shown()
            .iter()
            .map(|line| line.payload.as_str())
            .collect();
        assert_eq!(shown, ["error 7", "error 9"]);
        // The record is untouched, so clearing the filter brings it all back.
        assert_eq!(state.lines.len(), 4);
        state.filter.clear();
        assert_eq!(state.shown().len(), 4);
    }

    #[test]
    fn a_filter_that_matches_nothing_shows_nothing() {
        let mut state = with_lines(&["boot", "ready"]);
        state.filter = "nowhere".to_string();
        assert!(state.shown().is_empty(), "{:?}", state.shown());
    }

    #[test]
    fn the_filter_is_case_sensitive_like_the_window() {
        let mut state = with_lines(&["ERROR", "error"]);
        state.filter = "error".to_string();
        assert_eq!(state.shown().len(), 1);
    }

    #[test]
    fn clearing_the_view_keeps_nothing_and_follows_again() {
        let mut state = with_lines(&["one", "two"]);
        state.auto_follow = false;
        state.scroll_offset = 1;
        // The same three effects the key has.
        state.lines.clear();
        state.scroll_offset = 0;
        state.auto_follow = true;
        assert!(state.shown().is_empty(), "{:?}", state.shown());
        assert_eq!(state.scroll_offset, 0);
        assert!(state.auto_follow);
    }

    #[test]
    fn a_control_line_toggles_and_reports_its_level() {
        use crate::standalone::SignalLine;
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        assert_eq!(ControlLine::Dtr.level(&state), SignalLine::Unknown);
        ControlLine::Dtr.record(&mut state, true);
        assert_eq!(ControlLine::Dtr.level(&state), SignalLine::High);
        ControlLine::Dtr.record(&mut state, false);
        assert_eq!(ControlLine::Dtr.level(&state), SignalLine::Low);
        // The two lines are independent.
        assert_eq!(ControlLine::Rts.level(&state), SignalLine::Unknown);
    }

    #[test]
    fn a_control_line_event_names_only_its_own_line() {
        match ControlLine::Dtr.event(true) {
            crate::standalone::PortAction::Signal { dtr, rts } => {
                assert_eq!(dtr, Some(true));
                assert_eq!(rts, None);
            }
            other => panic!("expected a signal, got {other:?}"),
        }
        match ControlLine::Rts.event(false) {
            crate::standalone::PortAction::Signal { dtr, rts } => {
                assert_eq!(dtr, None);
                assert_eq!(rts, Some(false));
            }
            other => panic!("expected a signal, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_signal_leaves_the_recorded_level_alone() {
        // No action, so every attempt fails. The screen must not claim a level
        // the hardware never took.
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        handle_signals_key(&mut state, KeyCode::Char('d'));
        assert_eq!(
            state.dtr_state,
            crate::standalone::SignalLine::Unknown,
            "a refused action must not be recorded"
        );
    }

    /// A macro drives DTR and RTS itself, so the screen stops claiming a level
    /// after one that ran. A macro that failed changed nothing, so it keeps
    /// what was known.
    #[test]
    fn a_macro_makes_the_lines_unknown_and_a_failed_one_does_not() {
        use crate::standalone::SignalLine;
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.macro_names = vec!["reset".to_string()];
        state.action = Some(Arc::new(|_| Ok(())));
        ControlLine::Dtr.record(&mut state, true);
        ControlLine::Rts.record(&mut state, false);
        handle_macros_key(&mut state, KeyCode::Char('1'));
        assert_eq!(state.dtr_state, SignalLine::Unknown);
        assert_eq!(state.rts_state, SignalLine::Unknown);

        // Counter-probe: a macro the daemon refused leaves the lines as known.
        state.action = Some(Arc::new(|_| Err("refused".to_string())));
        ControlLine::Dtr.record(&mut state, true);
        handle_macros_key(&mut state, KeyCode::Char('1'));
        assert_eq!(state.dtr_state, SignalLine::High);
    }

    /// A transfer runs beside the screen, and one at a time.
    #[test]
    fn a_transfer_does_not_hold_the_screen() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        state.transfer = Some(Arc::new(move |_, path: &str, _| {
            let _ = gate.lock().unwrap().recv();
            Ok(format!("'{path}'"))
        }));

        start_transfer(&mut state, true, "a.bin".to_string());
        // Returned while the transfer waits: the screen can draw.
        assert!(state.transfer_running.is_some());
        start_transfer(&mut state, true, "b.bin".to_string());
        let (status, _) = state.status_msg.clone().expect("a status");
        assert_eq!(status, "A transfer is still running");

        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.transfer_running.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            poll_transfer(&mut state);
        }
        let (status, _) = state.status_msg.clone().expect("a status");
        assert!(status.starts_with("Sent 'a.bin' via"), "{status}");
    }

    /// A port taken back is opened as the system sets its lines.
    #[test]
    fn taking_the_port_back_makes_the_lines_unknown() {
        use crate::standalone::SignalLine;
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.toggle = Some(Arc::new(|_, _| Ok(())));
        ControlLine::Dtr.record(&mut state, true);
        state.toggle_connection(&PortConfig::default());
        assert_eq!(state.dtr_state, SignalLine::Unknown);

        // Counter-probe: a switch that failed did not change hands.
        state.toggle = Some(Arc::new(|_, _| Err("busy".to_string())));
        ControlLine::Dtr.record(&mut state, true);
        state.toggle_connection(&PortConfig::default());
        assert_eq!(state.dtr_state, SignalLine::High);
    }

    /// The screen says what it does not know.
    #[test]
    fn the_signals_screen_says_unknown_until_a_line_is_set() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        let draw = |state: &AppState| {
            let backend = ratatui::backend::TestBackend::new(110, 30);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| render_signals_popup(frame, state))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
        };
        let text = draw(&state);
        assert!(text.contains("DTR  unknown"), "{text}");
        assert!(text.contains("RTS  unknown"), "{text}");
        ControlLine::Dtr.record(&mut state, true);
        let text = draw(&state);
        assert!(text.contains("DTR  ASSERTED"), "{text}");
        assert!(text.contains("RTS  unknown"), "{text}");
    }

    #[test]
    fn a_macro_digit_beyond_the_list_says_so() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.macro_names = vec!["reset".to_string()];
        handle_macros_key(&mut state, KeyCode::Char('9'));
        let (message, _) = state.status_msg.clone().expect("a status was set");
        assert!(message.contains("No macro"), "got: {message}");
    }

    #[test]
    fn a_macro_without_an_owned_port_reports_why() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.macro_names = vec!["reset".to_string()];
        handle_macros_key(&mut state, KeyCode::Char('1'));
        let (message, _) = state.status_msg.clone().expect("a status was set");
        assert!(message.contains("does not own the port"), "got: {message}");
    }

    #[test]
    fn the_history_remembers_what_was_sent_once_each() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        for line in ["a", "b", "b", "c"] {
            state.input = line.to_string();
            state.remember_sent(None);
        }
        // The repeat is not recorded: holding Enter must not fill the history.
        assert_eq!(state.history, ["a", "b", "c"]);
    }

    #[test]
    fn the_answer_to_a_password_prompt_is_not_remembered() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        let prompt = |payload: &str| TuiLine {
            id: None,
            timestamp: String::new(),
            payload: payload.to_string(),
        };
        state.open_line = Some(prompt("Password: "));
        state.input = "hunter2".to_string();
        state.remember_sent(None);
        assert!(state.history.is_empty(), "{:?}", state.history);
        state.open_line = Some(prompt("root@board:~# "));
        state.input = "uptime".to_string();
        state.remember_sent(None);
        assert_eq!(state.history, ["uptime"]);
    }

    #[test]
    fn walking_back_and_forward_returns_the_draft() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.history = vec!["first".into(), "second".into()];
        state.input = "half typed".to_string();

        state.history_back();
        assert_eq!(state.input, "second");
        state.history_back();
        assert_eq!(state.input, "first");
        // Already at the oldest entry, so it stays there.
        state.history_back();
        assert_eq!(state.input, "first");

        state.history_forward();
        assert_eq!(state.input, "second");
        state.history_forward();
        assert_eq!(state.input, "half typed", "the draft has to come back");
        // Past the draft there is nothing to step to.
        state.history_forward();
        assert_eq!(state.input, "half typed");
    }

    #[test]
    fn an_empty_history_leaves_the_input_alone() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.input = "typing".to_string();
        state.history_back();
        assert_eq!(state.input, "typing");
    }

    #[test]
    fn the_line_ending_cycles_through_all_four() {
        use crate::serial_params::LineEnding;
        let mut ending = LineEnding::default();
        assert_eq!(ending, LineEnding::Cr, "Enter on a terminal is CR");
        let mut seen = vec![ending];
        for _ in 0..3 {
            ending = ending.next();
            seen.push(ending);
        }
        assert_eq!(
            seen,
            [
                LineEnding::Cr,
                LineEnding::CrLf,
                LineEnding::Lf,
                LineEnding::None
            ]
        );
        assert_eq!(ending.next(), LineEnding::Cr, "and round again");
    }

    /// A writer whose bytes the test can look at afterwards.
    #[derive(Clone, Default)]
    struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Recorder {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn enter_on_an_empty_line_sends_the_line_ending_alone() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let storage = Arc::new(std::sync::Mutex::new(SqliteStorage::open_memory().unwrap()));
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        let sent = Recorder::default();
        state.write = Some(Box::new(sent.clone()));
        state.line_ending = crate::serial_params::LineEnding::Cr;

        handle_enter(&mut state, runtime.handle(), &storage);
        assert_eq!(*sent.0.lock().unwrap(), b"\r");
        assert!(state.history.is_empty(), "an empty line is not history");

        state.input = "admin".into();
        handle_enter(&mut state, runtime.handle(), &storage);
        assert_eq!(*sent.0.lock().unwrap(), b"\radmin\r");
        assert_eq!(state.history, ["admin"]);
    }

    #[test]
    fn the_open_line_follows_the_stored_lines_until_it_ends() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.push_stored(Some(1), "t".into(), "MikroTik".into());
        let (tx, rx) = tokio::sync::watch::channel(Some(crate::reader::OpenLine {
            timestamp_ns: 0,
            payload: "Login: ".into(),
        }));
        state.open_watch = Some(rx);
        state.refresh_open_line();
        let shown: Vec<&str> = state.shown().iter().map(|l| l.payload.as_str()).collect();
        assert_eq!(shown, ["MikroTik", "Login: "]);

        tx.send_replace(None);
        state.push_stored(Some(2), "t".into(), "Login: admin".into());
        state.refresh_open_line();
        let shown: Vec<&str> = state.shown().iter().map(|l| l.payload.as_str()).collect();
        assert_eq!(shown, ["MikroTik", "Login: admin"]);
    }

    #[test]
    fn every_line_ending_sends_the_bytes_it_names() {
        use crate::serial_params::LineEnding;
        assert_eq!(LineEnding::CrLf.suffix(), b"\r\n");
        assert_eq!(LineEnding::Lf.suffix(), b"\n");
        assert_eq!(LineEnding::Cr.suffix(), b"\r");
        assert_eq!(LineEnding::None.suffix(), b"");
    }

    #[test]
    fn releasing_the_port_without_a_toggle_says_so() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        let config = state.config.clone();
        state.toggle_connection(&config);
        let (message, _) = state.status_msg.clone().expect("a status was set");
        assert!(message.contains("does not own the port"), "got: {message}");
        assert!(state.connected, "a refused toggle must not change the flag");
    }

    #[test]
    fn a_failed_toggle_leaves_the_flag_alone() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.toggle = Some(std::sync::Arc::new(|_, _| Err("no".to_string())));
        let config = state.config.clone();
        state.toggle_connection(&config);
        assert!(state.connected, "the port did not change hands");
    }

    #[test]
    fn a_successful_toggle_flips_the_flag_both_ways() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.toggle = Some(std::sync::Arc::new(|_, _| Ok(())));
        let config = state.config.clone();
        state.toggle_connection(&config);
        assert!(!state.connected);
        state.toggle_connection(&config);
        assert!(state.connected);
    }

    #[test]
    fn the_footer_names_every_key_it_binds() {
        // The footer is the only place the keys are advertised. A binding that
        // is not named there is a binding nobody finds.
        let source = include_str!("tui.rs");
        for key in [
            "Ctrl+P/N history",
            "F2 config",
            "F3 signals",
            "F5 macros",
            "Ctrl+F filter",
            "Ctrl+L clear",
            "Ctrl+G lines",
            "Ctrl+K connect",
            "Ctrl+B break",
            "Ctrl+T time",
            "Ctrl+H hex",
            "Ctrl+O codes",
            "Ctrl+] terminal",
            "F1 about",
        ] {
            assert!(source.contains(key), "the footer does not name {key}");
        }
    }

    #[test]
    fn the_export_format_cycles_through_all_three() {
        use crate::export::ExportFormat;
        let mut format = ExportFormat::default();
        assert_eq!(format, ExportFormat::Txt);
        let mut seen = vec![format];
        for _ in 0..2 {
            format = next_export_format(format);
            seen.push(format);
        }
        assert_eq!(
            seen,
            [ExportFormat::Txt, ExportFormat::Csv, ExportFormat::Jsonl]
        );
        assert_eq!(next_export_format(format), ExportFormat::Txt);
        // And the other way round, so Up and Down agree.
        assert_eq!(
            previous_export_format(ExportFormat::Txt),
            ExportFormat::Jsonl
        );
        assert_eq!(previous_export_format(ExportFormat::Csv), ExportFormat::Txt);
    }

    #[test]
    fn the_suggested_path_carries_the_port_and_the_format() {
        let mut state = AppState::new("/dev/cu.usbmodem1", &PortConfig::default());
        state.export_format = crate::export::ExportFormat::Csv;
        let path = state.suggested_export_path();
        // The suggestion is built here, so the case is known; comparing the
        // extension as a path component keeps clippy from reading this as a
        // user-supplied name.
        assert_eq!(
            std::path::Path::new(&path)
                .extension()
                .and_then(|e| e.to_str()),
            Some("csv"),
            "got: {path}"
        );
        assert!(path.contains("usbmodem1"), "got: {path}");
        assert!(
            !path.contains('/'),
            "a suggestion must not be a device path: {path}"
        );
        // The timestamp survives. A sanitised port name carries a dot, and
        // applying the extension through `with_format_extension` would take
        // everything after it for an extension and throw the timestamp away.
        assert!(
            path.matches('_').count() >= 4,
            "the timestamp was eaten: {path}"
        );
    }

    #[test]
    fn a_screen_export_follows_the_filter() {
        let mut state = with_lines(&["boot", "error 7", "ready", "error 9"]);
        state.export_all = false;
        state.filter = "error".to_string();
        let storage = std::sync::Arc::new(std::sync::Mutex::new(
            SqliteStorage::open_memory().expect("in-memory database"),
        ));
        let lines = gather_export_lines(&state, &storage).expect("the screen is always readable");
        let payloads: Vec<&str> = lines.iter().map(|l| l.payload.as_str()).collect();
        assert_eq!(payloads, ["error 7", "error 9"]);
    }

    #[test]
    fn a_full_export_ignores_the_filter_and_reads_the_capture() {
        let state = {
            let mut state = with_lines(&["only on screen"]);
            state.filter = "nothing matches".to_string();
            state.export_all = true;
            state
        };
        let storage = std::sync::Arc::new(std::sync::Mutex::new(
            SqliteStorage::open_memory().expect("in-memory database"),
        ));
        let lines = gather_export_lines(&state, &storage).expect("an empty capture is readable");
        // The capture is empty here, and the screen contents must not leak in.
        assert!(lines.is_empty(), "got: {lines:?}");
    }

    #[test]
    fn every_export_format_produces_something() {
        use crate::export::ExportFormat;
        let lines = vec![crate::storage::StoredLine {
            id: 1,
            timestamp_ns: 0,
            payload: "hello".to_string(),
        }];
        for format in [ExportFormat::Txt, ExportFormat::Csv, ExportFormat::Jsonl] {
            let text = crate::export::to_string(&lines, format).expect("the format writes");
            assert!(
                text.contains("hello"),
                "{} lost the payload",
                export_format_label(format)
            );
        }
    }

    fn with_daemon(
        on_quit: crate::config::OnQuit,
        reachable: bool,
    ) -> (
        AppState,
        Arc<std::sync::Mutex<Vec<crate::standalone::DaemonRequest>>>,
    ) {
        let (control, asked) = crate::standalone::fake_daemon_control(reachable);
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.daemon = Some(control);
        state.on_quit = on_quit;
        (state, asked)
    }

    /// #114: what quitting does follows the setting.
    #[test]
    fn quitting_follows_the_setting() {
        use crate::config::OnQuit;
        use crate::standalone::DaemonRequest;

        let (mut keep, asked) = with_daemon(OnQuit::Keep, true);
        assert!(keep.request_quit());
        assert_eq!(*asked.lock().unwrap(), Vec::<DaemonRequest>::new());

        let (mut stop, asked) = with_daemon(OnQuit::Stop, true);
        assert!(stop.request_quit());
        assert_eq!(*asked.lock().unwrap(), vec![DaemonRequest::Stop]);

        let (mut ask, asked) = with_daemon(OnQuit::Ask, true);
        assert!(!ask.request_quit(), "asking must keep the TUI open");
        assert!(ask.input_mode == InputMode::QuitDaemon);
        assert!(ask.answer_quit(false, false));
        assert_eq!(*asked.lock().unwrap(), vec![DaemonRequest::Status]);

        let (mut ask, asked) = with_daemon(OnQuit::Ask, true);
        assert!(!ask.request_quit());
        assert!(ask.answer_quit(true, false));
        assert_eq!(
            *asked.lock().unwrap(),
            vec![DaemonRequest::Status, DaemonRequest::Stop]
        );
    }

    /// Nothing answering means nothing to ask about.
    #[test]
    fn an_unreachable_daemon_is_not_asked_about() {
        let (mut state, _) = with_daemon(crate::config::OnQuit::Ask, false);
        assert!(state.request_quit());
        let mut none = AppState::new("/dev/x", &PortConfig::default());
        assert!(none.request_quit());
    }

    /// #114: the daemon screen changes the running daemon, and Ctrl+D also
    /// saves the period as the default. A period without a unit goes nowhere.
    #[test]
    fn the_daemon_screen_applies_and_saves_the_idle_period() {
        use crate::standalone::DaemonRequest;
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("devserial.toml");
        let (mut state, asked) = with_daemon(crate::config::OnQuit::Ask, true);
        state.config_file = Some(file.clone());

        state.input = "30".to_string();
        state.apply_idle();
        state.save_idle_default();
        assert_eq!(*asked.lock().unwrap(), Vec::<DaemonRequest>::new());
        assert!(!file.exists(), "a period without a unit was saved");

        state.input = "30m".to_string();
        state.apply_idle();
        assert_eq!(*asked.lock().unwrap(), vec![DaemonRequest::SetIdle(1800)]);
        assert!(!file.exists(), "applying alone must not save");

        state.save_idle_default();
        assert_eq!(
            *asked.lock().unwrap(),
            vec![DaemonRequest::SetIdle(1800), DaemonRequest::SetIdle(1800)]
        );
        assert_eq!(crate::config::saved_idle(&file).as_deref(), Some("30m"));
    }

    /// #124: the agent skill is offered at start when there is a place to
    /// offer, and answering installs it or remembers the no.
    #[test]
    fn the_skill_offer_installs_or_is_remembered() {
        let dir = tempfile::tempdir().expect("dir");
        let mut nothing = AppState::new("/dev/x", &PortConfig::default());
        nothing.offer_skill(None);
        assert!(nothing.input_mode == InputMode::Normal);

        let mut yes = AppState::new("/dev/x", &PortConfig::default());
        yes.offer_skill(crate::agent_skill::Offer::for_agent(
            crate::agent_skill::sandbox_agent(dir.path(), &[".claude"]),
        ));
        assert!(yes.input_mode == InputMode::SkillOffer);
        yes.answer_skill_offer(true);
        assert!(yes.input_mode == InputMode::Normal);
        assert!(
            dir.path()
                .join("home/.claude/skills/devserial/SKILL.md")
                .exists()
        );

        let mut no = AppState::new("/dev/x", &PortConfig::default());
        no.offer_skill(crate::agent_skill::Offer::for_agent(
            crate::agent_skill::sandbox_agent(dir.path(), &[".codex"]),
        ));
        assert!(no.input_mode == InputMode::SkillOffer);
        no.answer_skill_offer(false);
        assert!(
            crate::agent_skill::Offer::for_agent(crate::agent_skill::sandbox_agent(
                dir.path(),
                &[]
            ))
            .is_none(),
            "the no was not remembered"
        );
    }

    /// "Always" saves the answer, so the next quit does not ask.
    #[test]
    fn remembering_the_answer_saves_the_setting() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("devserial.toml");
        let (mut state, _) = with_daemon(crate::config::OnQuit::Ask, true);
        state.config_file = Some(file.clone());
        assert!(!state.request_quit());
        assert!(state.answer_quit(false, true));
        assert_eq!(
            crate::config::saved_on_quit(&file),
            Some(crate::config::OnQuit::Keep)
        );
    }

    /// The HTTP screen sends what its three fields say, blank meaning the
    /// configured value, and refuses what the window refuses.
    #[cfg(feature = "rest")]
    #[test]
    fn the_rest_form_builds_the_request_its_fields_describe() {
        use crate::standalone::RestRequest;

        let blank = RestForm::default();
        assert_eq!(
            blank.request(),
            Ok(RestRequest::Enable {
                bind: None,
                port: None,
                token: None,
            })
        );

        let network = RestForm {
            field: RestField::Token,
            bind: " 0.0.0.0 ".to_string(),
            port: "9601".to_string(),
            token: " s3cret ".to_string(),
        };
        assert_eq!(
            network.request(),
            Ok(RestRequest::Enable {
                bind: Some("0.0.0.0".to_string()),
                port: Some(9601),
                token: Some("s3cret".to_string()),
            })
        );

        let named = RestForm {
            bind: "localhost".to_string(),
            ..RestForm::default()
        };
        assert!(named.request().is_err(), "a name must be refused");
        let zero = RestForm {
            port: "0".to_string(),
            ..RestForm::default()
        };
        assert!(zero.request().is_err(), "port 0 must be refused");
    }

    /// Tab walks the three fields in a ring, Shift+Tab walks it back, and
    /// typing lands in the field that is active.
    #[cfg(feature = "rest")]
    #[test]
    fn tab_moves_between_the_rest_fields() {
        let mut form = RestForm::default();
        assert_eq!(form.field, RestField::Port, "the screen opens on the port");
        form.active().push('1');
        form.field = form.field.next();
        assert_eq!(form.field, RestField::Token);
        form.active().push('x');
        form.field = form.field.next();
        assert_eq!(form.field, RestField::Address);
        form.field = form.field.previous().previous();
        assert_eq!(form.field, RestField::Port);
        assert_eq!((form.port.as_str(), form.token.as_str()), ("1", "x"));
    }

    /// The token is drawn as dots, so it lands neither on screen nor in a
    /// recording of the terminal. Read from the rendered buffer, which is what
    /// the terminal receives.
    #[cfg(feature = "rest")]
    #[test]
    fn the_token_is_not_drawn() {
        let form = RestForm {
            field: RestField::Address,
            bind: "0.0.0.0".to_string(),
            port: "9600".to_string(),
            token: "s3cret".to_string(),
        };
        let backend = ratatui::backend::TestBackend::new(80, 1);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| frame.render_widget(Paragraph::new(rest_form_line(&form)), frame.area()))
            .expect("draw");
        let drawn: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(!drawn.contains("s3cret"), "{drawn}");
        assert!(drawn.contains("\u{2022}".repeat(6).as_str()), "{drawn}");
        assert!(
            drawn.contains("0.0.0.0") && drawn.contains("9600"),
            "{drawn}"
        );
    }
}

#[cfg(test)]
mod clear_capture_tests {
    use super::*;
    use crate::standalone::{CaptureRequest, fake_capture_control};

    type Asked = Arc<std::sync::Mutex<Vec<CaptureRequest>>>;
    type Storage = Arc<std::sync::Mutex<SqliteStorage>>;

    fn with_capture(lines: u64, fail: bool) -> (AppState, Asked, Storage) {
        let (control, asked) = fake_capture_control(lines, fail);
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.capture = Some(control);
        state.push_line("12:00:00.000".to_string(), "kept?".to_string());
        let storage = Arc::new(std::sync::Mutex::new(
            SqliteStorage::open_memory().expect("storage"),
        ));
        (state, asked, storage)
    }

    #[test]
    fn the_question_asks_what_the_capture_holds_and_deletes_nothing() {
        let (mut state, asked, _) = with_capture(42, false);
        state.begin_clear_capture();
        assert!(state.input_mode == InputMode::ClearCapture);
        assert!(matches!(state.capture_summary, Some(Ok((42, _)))));
        assert_eq!(*asked.lock().unwrap(), vec![CaptureRequest::Summary]);

        // Leaving it deletes nothing and keeps the display.
        state.cancel_clear_capture();
        assert!(state.input_mode == InputMode::Normal);
        assert_eq!(*asked.lock().unwrap(), vec![CaptureRequest::Summary]);
        assert_eq!(state.lines.len(), 1);
    }

    #[test]
    fn answering_with_a_copy_or_without_asks_for_exactly_that() {
        for archive in [true, false] {
            let (mut state, asked, storage) = with_capture(42, false);
            state.begin_clear_capture();
            state.answer_clear_capture(&storage, archive);
            assert_eq!(
                *asked.lock().unwrap(),
                vec![CaptureRequest::Summary, CaptureRequest::Clear { archive }]
            );
            assert!(state.input_mode == InputMode::Normal);
            // The display was emptied, and one marker says what happened.
            let marker = storage.lock().unwrap().read_lines(1, 10).expect("lines");
            assert_eq!(marker.len(), 1, "{marker:?}");
            assert!(marker[0].payload.contains("CAPTURE CLEARED (42 lines"));
            assert_eq!(marker[0].payload.contains("copy in"), archive);
            assert_eq!(state.lines.len(), 1, "only the marker is on screen");
        }
    }

    #[test]
    fn an_empty_capture_has_nothing_to_delete() {
        let (mut state, asked, storage) = with_capture(0, false);
        state.begin_clear_capture();
        state.answer_clear_capture(&storage, true);
        assert_eq!(*asked.lock().unwrap(), vec![CaptureRequest::Summary]);
        assert!(state.input_mode == InputMode::ClearCapture);
    }

    #[test]
    fn a_refusal_is_reported_and_the_display_stays() {
        let (mut state, _, storage) = with_capture(42, true);
        state.begin_clear_capture();
        state.answer_clear_capture(&storage, true);
        assert!(state.input_mode == InputMode::Normal);
        assert_eq!(
            state.lines.len(),
            1,
            "a failed clear must not empty the view"
        );
        let (status, _) = state.status_msg.clone().expect("a status");
        assert!(status.contains("failed"), "{status}");
        let stored = storage.lock().unwrap().read_lines(1, 10).expect("lines");
        assert_eq!(stored.len(), 0);
    }

    #[test]
    fn without_a_daemon_the_question_does_not_open() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.begin_clear_capture();
        assert!(state.input_mode == InputMode::Normal);
        assert!(state.status_msg.is_some());
    }
}

#[cfg(test)]
mod delete_lines_tests {
    use super::*;
    use crate::standalone::{CaptureAnswer, CaptureRequest, LineSide, fake_capture_control};

    type Asked = Arc<std::sync::Mutex<Vec<CaptureRequest>>>;

    /// A screen showing ids 1 to `count`, as if read from the capture, with a
    /// daemon that would delete `lines` lines (halved by the fake).
    fn with_stored(count: i64, lines: u64, fail: bool) -> (AppState, Asked) {
        let (control, asked) = fake_capture_control(lines, fail);
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.capture = Some(control);
        for id in 1..=count {
            state.last_id = id;
            state.push_stored(Some(id), format!("12:00:{id:02}"), format!("line {id}"));
        }
        (state, asked)
    }

    fn marked(state: &AppState) -> Option<i64> {
        state.mark
    }

    #[test]
    fn the_mark_starts_on_the_last_stored_line_and_stops_the_follow() {
        let (mut state, _) = with_stored(5, 10, false);
        state.push_line("12:00:09".into(), "a marker with no id".into());
        state.begin_lines(10);
        assert!(state.input_mode == InputMode::Lines);
        assert_eq!(
            marked(&state),
            Some(5),
            "a line without an id cannot be marked"
        );
        assert!(!state.auto_follow);
    }

    #[test]
    fn the_arrows_move_the_mark_over_stored_lines_and_stop_at_the_ends() {
        let (mut state, _) = with_stored(5, 10, false);
        state.push_line("12:00:09".into(), "no id".into());
        state.begin_lines(10);
        state.move_mark(-1, 10);
        assert_eq!(marked(&state), Some(4));
        state.move_mark(-100, 10);
        assert_eq!(marked(&state), Some(1));
        state.move_mark(1, 10);
        assert_eq!(marked(&state), Some(2));
        state.move_mark(100, 10);
        assert_eq!(
            marked(&state),
            Some(5),
            "the line with no id is passed over"
        );
    }

    #[test]
    fn the_view_follows_the_mark() {
        let (mut state, _) = with_stored(30, 10, false);
        state.begin_lines(5);
        assert_eq!(
            state.scroll_offset, 25,
            "the last line is the bottom of the view"
        );
        state.move_mark(-10, 5);
        assert_eq!(marked(&state), Some(20));
        assert_eq!(state.scroll_offset, 19);
    }

    #[test]
    fn the_mark_is_the_id_of_the_capture_not_the_place_in_the_filtered_view() {
        let (mut state, asked) = with_stored(6, 10, false);
        state.filter = "line 2".to_string();
        // Only line 2 is shown now, at place 0, but it is id 2.
        state.begin_lines(10);
        assert_eq!(marked(&state), Some(2));
        state.begin_delete_lines(true);
        assert_eq!(
            *asked.lock().unwrap(),
            vec![CaptureRequest::Delete {
                side: LineSide::Above(2),
                through: None,
                archive: false,
                dry_run: true,
            }]
        );
    }

    #[test]
    fn a_hidden_mark_is_stood_in_for_by_the_nearest_shown_line() {
        let (mut state, _) = with_stored(6, 10, false);
        state.begin_lines(10);
        state.move_mark(-1, 10);
        assert_eq!(marked(&state), Some(5));
        state.filter = "line 2".to_string();
        state.move_mark(1, 10);
        assert_eq!(marked(&state), Some(2), "line 2 is the only one shown");
    }

    #[test]
    fn the_question_counts_first_and_deletes_nothing() {
        let (mut state, asked) = with_stored(8, 10, false);
        state.begin_lines(10);
        state.move_mark(-3, 10);
        state.begin_delete_lines(true);
        assert!(state.input_mode == InputMode::DeleteLines);
        let question = state.delete_question.as_ref().expect("a question");
        assert_eq!(question.count, Ok(5));
        assert_eq!(question.line, "line 5");
        assert_eq!(
            *asked.lock().unwrap(),
            vec![CaptureRequest::Delete {
                side: LineSide::Above(5),
                through: None,
                archive: false,
                dry_run: true,
            }]
        );

        // Leaving it deletes nothing, keeps the screen and the mark.
        state.cancel_delete_lines();
        assert!(state.input_mode == InputMode::Lines);
        assert_eq!(marked(&state), Some(5));
        assert_eq!(state.lines.len(), 8);
        assert_eq!(asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_deletion_below_the_line_stops_at_the_last_line_seen() {
        let (mut state, asked) = with_stored(8, 10, false);
        state.begin_lines(10);
        state.move_mark(-3, 10);
        state.begin_delete_lines(false);
        // The capture goes on while the question is open.
        state.last_id = 9;
        state.push_stored(Some(9), "12:00:09".into(), "line 9".into());
        state.answer_delete_lines(true);

        let asked = asked.lock().unwrap();
        assert_eq!(
            asked[0],
            CaptureRequest::Delete {
                side: LineSide::Below(5),
                through: Some(8),
                archive: false,
                dry_run: true,
            }
        );
        assert_eq!(
            asked[1],
            CaptureRequest::Delete {
                side: LineSide::Below(5),
                through: Some(8),
                archive: true,
                dry_run: false,
            },
            "the deletion ends at line 8 although line 9 has arrived"
        );
        let kept: Vec<Option<i64>> = state.lines.iter().map(|line| line.id).collect();
        assert_eq!(
            kept,
            [Some(1), Some(2), Some(3), Some(4), Some(5), Some(9)],
            "lines 6 to 8 leave the screen, the marked line and the later one stay"
        );
        assert!(state.input_mode == InputMode::Normal);
        assert_eq!(marked(&state), None);
    }

    #[test]
    fn a_deletion_above_the_line_asks_for_exactly_the_copy_or_none() {
        for archive in [true, false] {
            let (mut state, asked) = with_stored(8, 10, false);
            state.begin_lines(10);
            state.move_mark(-3, 10);
            state.begin_delete_lines(true);
            state.answer_delete_lines(archive);
            assert_eq!(
                asked.lock().unwrap()[1],
                CaptureRequest::Delete {
                    side: LineSide::Above(5),
                    through: None,
                    archive,
                    dry_run: false,
                }
            );
            let kept: Vec<Option<i64>> = state.lines.iter().map(|line| line.id).collect();
            assert_eq!(
                kept,
                [Some(5), Some(6), Some(7), Some(8)],
                "line 5 itself stays"
            );
            let (status, _) = state.status_msg.clone().expect("a status");
            assert_eq!(status.contains("copy in"), archive, "{status}");
        }
    }

    #[test]
    fn a_line_without_an_id_stays_on_screen() {
        let (mut state, _) = with_stored(4, 10, false);
        state.push_line("12:00:09".into(), "no id".into());
        state.begin_lines(10);
        state.begin_delete_lines(true);
        state.answer_delete_lines(false);
        assert!(state.lines.iter().any(|line| line.id.is_none()));
    }

    #[test]
    fn nothing_to_delete_offers_nothing() {
        let (mut state, asked) = with_stored(4, 0, false);
        state.begin_lines(10);
        state.begin_delete_lines(true);
        state.answer_delete_lines(true);
        assert_eq!(asked.lock().unwrap().len(), 1, "only the count was asked");
        assert!(state.input_mode == InputMode::DeleteLines);
        assert_eq!(state.lines.len(), 4);
    }

    #[test]
    fn a_refusal_is_reported_and_the_screen_stays() {
        let (mut state, _) = with_stored(8, 10, true);
        state.begin_lines(10);
        state.begin_delete_lines(true);
        assert!(matches!(
            state.delete_question,
            Some(DeleteQuestion { count: Err(_), .. })
        ));
        // A count that failed leaves nothing to confirm.
        state.answer_delete_lines(true);
        assert_eq!(state.lines.len(), 8);
    }

    #[test]
    fn a_failed_deletion_does_not_trim_the_screen() {
        let (mut state, _) = with_stored(8, 10, false);
        state.begin_lines(10);
        state.begin_delete_lines(true);
        // The daemon refuses from now on, after having counted.
        let (control, _) = fake_capture_control(10, true);
        state.capture = Some(control);
        state.answer_delete_lines(true);
        assert_eq!(
            state.lines.len(),
            8,
            "a failed deletion must not empty the view"
        );
        assert!(state.input_mode == InputMode::Lines);
        let (status, _) = state.status_msg.clone().expect("a status");
        assert!(status.contains("failed"), "{status}");
    }

    #[test]
    fn without_a_daemon_or_a_stored_line_no_mark_is_set() {
        let mut state = AppState::new("/dev/x", &PortConfig::default());
        state.push_stored(Some(1), "12:00:00".into(), "line".into());
        state.begin_lines(10);
        assert!(state.input_mode == InputMode::Normal, "no daemon behind it");

        let (control, _) = fake_capture_control(1, false);
        state.capture = Some(control);
        state.lines.clear();
        state.push_line("12:00:01".into(), "no id".into());
        state.begin_lines(10);
        assert!(state.input_mode == InputMode::Normal, "nothing to point at");
        assert!(state.status_msg.is_some());
    }

    /// What a frame of the screen shows, row by row.
    fn drawn(state: &AppState) -> String {
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(110, 24)).expect("terminal");
        terminal.draw(|frame| render(frame, state)).expect("draw");
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_marked_line_is_drawn_with_an_arrow_and_the_question_with_its_count() {
        let (mut state, _) = with_stored(8, 10, false);
        state.begin_lines(18);
        state.move_mark(-3, 18);
        let screen = drawn(&state);
        let marked: Vec<&str> = screen.lines().filter(|row| row.contains("▶")).collect();
        assert_eq!(marked.len(), 1, "{screen}");
        assert!(marked[0].contains("line 5"), "{}", marked[0]);
        assert!(screen.contains("Ctrl+G") || screen.contains("a delete the lines above"));

        state.begin_delete_lines(true);
        let screen = drawn(&state);
        assert!(
            screen.contains("Delete the 5 lines above line 5"),
            "{screen}"
        );
        assert!(screen.contains("The line itself stays: line 5"), "{screen}");
        assert!(screen.contains("a  copy the capture"), "{screen}");

        // Nothing to delete: no letter to delete with is offered.
        let (mut empty, _) = with_stored(4, 0, false);
        empty.begin_lines(18);
        empty.begin_delete_lines(false);
        let screen = drawn(&empty);
        assert!(
            screen.contains("There is no line below this one"),
            "{screen}"
        );
        assert!(!screen.contains("d  delete without a copy"), "{screen}");
    }

    #[test]
    fn leaving_takes_the_mark_away() {
        let (mut state, _) = with_stored(3, 4, false);
        state.begin_lines(10);
        state.end_lines();
        assert!(state.input_mode == InputMode::Normal);
        assert_eq!(marked(&state), None);
    }

    #[test]
    fn the_answer_type_is_what_the_fake_gives_back_for_a_count() {
        // Pins the fake the tests above rely on: a dry run answers with a
        // count and no copy.
        let (control, _) = fake_capture_control(10, false);
        let answer = control(CaptureRequest::Delete {
            side: LineSide::Above(3),
            through: None,
            archive: true,
            dry_run: true,
        });
        assert!(matches!(
            answer,
            Ok(CaptureAnswer::Deleted {
                lines: 5,
                archive: None,
                dry_run: true
            })
        ));
    }
}

#[cfg(test)]
mod terminal_view_tests {
    use super::*;
    use crate::terminal::{TermInput, encode_input};
    use crossterm::event::KeyEvent;

    fn bytes(key: KeyEvent) -> Vec<u8> {
        let input = term_input(key).expect("the key is sent");
        encode_input(&[input], false).expect("it encodes")
    }

    #[test]
    fn keys_in_the_terminal_view_reach_the_device_as_a_terminal_sends_them() {
        let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(bytes(plain(KeyCode::Char('a'))), b"a");
        assert_eq!(bytes(plain(KeyCode::Enter)), b"\r");
        assert_eq!(bytes(plain(KeyCode::Up)), b"\x1b[A");
        assert_eq!(bytes(plain(KeyCode::F(5))), b"\x1b[15~");
        assert_eq!(bytes(plain(KeyCode::BackTab)), b"\x1b[Z");
        assert_eq!(
            bytes(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            [3]
        );
        assert_eq!(
            bytes(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)),
            b"\x1bx"
        );
        assert!(matches!(
            term_input(plain(KeyCode::Char('ä'))),
            Some(TermInput::Text(text)) if text == "ä"
        ));
    }

    #[test]
    fn the_terminal_bar_names_the_keyboard_holder_before_the_long_fields() {
        let state = AppState::new("/dev/cu.usbserial-A50285BI", &PortConfig::default());
        let bar = terminal_status_text(&state, "", "keyboard: yours");
        let holder = bar.find("keyboard: yours").expect("the holder is shown");
        assert!(holder < bar.find("View: terminal").expect("the view is named"));
        // Port, link state and holder fit into an 80-column terminal.
        assert!(holder + "keyboard: yours".len() <= 80, "{bar}");
        assert!(!bar.contains("Lines:"));
        assert!(bar.ends_with("View: terminal"));

        let with_message = terminal_status_text(&state, " [Keyboard taken] | ", "keyboard: yours");
        assert!(
            with_message.ends_with("View: terminal | [Keyboard taken]"),
            "{with_message}"
        );
    }

    #[test]
    fn ctrl_bracket_leaves_the_view_whichever_way_the_terminal_reports_it() {
        for code in [KeyCode::Char(']'), KeyCode::Char('5')] {
            assert!(is_escape_key(KeyEvent::new(code, KeyModifiers::CONTROL)));
        }
        assert!(!is_escape_key(KeyEvent::new(
            KeyCode::Char(']'),
            KeyModifiers::NONE
        )));
    }

    #[test]
    fn a_row_puts_each_span_at_its_column() {
        let span = |col, text: &str| crate::terminal::TermSpan {
            col,
            text: text.to_string(),
            style: crate::terminal::TermStyle::default(),
        };
        let row = terminal_row(&[span(0, "ab"), span(5, "cd")]);
        let text: String = row.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "ab   cd");
    }

    #[test]
    fn without_a_session_the_view_stays_shut() {
        let mut state = AppState::new("test", &PortConfig::default());
        state.enter_terminal();
        assert!(state.input_mode == InputMode::Normal);
    }

    #[test]
    fn the_replay_keeps_at_most_the_visible_lines() {
        assert_eq!(start_after(0, 50_000), 0);
        assert_eq!(start_after(100, 50_000), 0);
        assert_eq!(start_after(120_000, 50_000), 70_000);
        assert_eq!(start_after(i64::MAX, usize::MAX), 0);
    }
}

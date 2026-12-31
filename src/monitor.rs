// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Native GUI serial monitor window using egui/eframe with multi-window support.
//!
//! On macOS, all GUI windows run in a single application instance, sharing
//! exactly one Dock icon and appearing in the native `Window (Fenster)` menu.
//! Subsequent `devserial monitor` invocations multiplex into the running GUI
//! instance via a local domain socket.

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;

use crate::color::{self, Tone};
use crate::config::PortConfig;
use crate::export::{self, ExportFormat};
use crate::gui_ipc::{GuiCommand, MonitorEvent, OpenPortRequest};
use crate::lifecycle::IdleTimeout;
use crate::platform::{self, EditState, MenuRequest};
use crate::serial_params::{
    BAUD_PRESETS, DEFAULT_BAUD, DataBits, FlowControl, LineEnding, Parity, StopBits,
};

/// Maximum lines kept in the display buffer.
const MAX_DISPLAY_LINES: usize = 100_000;

/// How often an open monitor asks the daemon for REST state.
#[cfg(feature = "rest")]
const REST_STATUS_SYNC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

#[cfg(feature = "rest")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestOperation {
    Status,
    Start,
    Stop,
}

#[cfg(feature = "rest")]
type RestWorkerMessage = (
    u64,
    RestOperation,
    Result<crate::protocol::RestState, String>,
);

#[cfg(feature = "rest")]
type RestWorkerReceiver = std::sync::mpsc::Receiver<RestWorkerMessage>;

/// Whether a window may consume a native menu request.
///
/// Every window polls the same process-wide flag, so without this the first
/// window to render took Cmd+K, Cmd+E and the others, whichever one the user
/// was in. The focused window takes it; when no window reports focus (some
/// platforms never do), the root window does.
const fn owns_menu_request(this_focused: bool, any_focused: bool, is_root: bool) -> bool {
    this_focused || (!any_focused && is_root)
}

/// Whether the window of `ctx` may consume a native menu request.
fn window_owns_menu_request(ctx: &egui::Context) -> bool {
    let (this_focused, any_focused) = ctx.input(|i| {
        (
            i.viewport().focused == Some(true),
            i.raw.viewports.values().any(|v| v.focused == Some(true)),
        )
    });
    owns_menu_request(
        this_focused,
        any_focused,
        ctx.viewport_id() == egui::ViewportId::ROOT,
    )
}

/// Consume `request` only when the window of `ctx` is the one the user is in.
fn take_menu_request_here(ctx: &egui::Context, request: MenuRequest) -> bool {
    window_owns_menu_request(ctx) && platform::take_menu_request(request)
}

/// Whether Cmd+F (Ctrl+F off macOS) was pressed, without Shift or Alt.
fn filter_shortcut_pressed(input: &egui::InputState) -> bool {
    input.modifiers.command
        && !input.modifiers.shift
        && !input.modifiers.alt
        && input.key_pressed(egui::Key::F)
}

/// How many distinct commands the send history list reads.
const HISTORY_LIST_LIMIT: u32 = 1000;

/// Whether Cmd+L (Ctrl+L off Apple systems) was pressed: the send field,
/// as Cmd+L is the address field of a browser.
fn input_shortcut_pressed(input: &egui::InputState) -> bool {
    input.modifiers.command
        && !input.modifiers.shift
        && !input.modifiers.alt
        && input.key_pressed(egui::Key::L)
}

/// Whether the key of the send history was pressed: Cmd+Y on Apple systems,
/// the key of Safari's history, and Ctrl+H elsewhere, where Ctrl+Y is redo.
fn history_shortcut_pressed(input: &egui::InputState, apple: bool) -> bool {
    input.modifiers.command
        && !input.modifiers.shift
        && !input.modifiers.alt
        && input.key_pressed(if apple { egui::Key::Y } else { egui::Key::H })
}

/// The key of the send history, as the hover texts name it.
const fn history_shortcut_label(apple: bool) -> &'static str {
    if apple { "Cmd+Y" } else { "Ctrl+H" }
}

/// The key of the send field, as the hover texts name it.
const fn input_shortcut_label(apple: bool) -> &'static str {
    if apple { "Cmd+L" } else { "Ctrl+L" }
}

/// The searchable list of what was sent, open above the send field.
struct HistoryPopup {
    /// What is typed into its search field.
    query: String,
    /// The history of the port, each command once, newest first.
    entries: Vec<crate::storage::SendHistoryEntry>,
    /// The highlighted row, counted among the matches.
    selected: usize,
    /// The search field takes the cursor in the next frame.
    focus_query: bool,
    /// The question before the whole history is deleted is showing.
    confirm_clear: bool,
    /// Reading or changing the history failed.
    error: Option<String>,
}

/// What the send history list asks the window to do.
enum HistoryAction {
    /// Put the command into the send field, to be edited or sent.
    Take(String),
    /// Send the command at once.
    Send(String),
    /// Delete every occurrence of the command from the history.
    Delete(String),
    /// Delete the whole history of the port.
    Clear,
    /// Close the list.
    Close,
}

/// The keys of the send history list. They are taken before its search field
/// sees them: Enter would end its editing and the arrows would move its cursor.
fn history_keys(
    ctx: &egui::Context,
    popup: &mut HistoryPopup,
    matches: &[usize],
) -> Option<HistoryAction> {
    let last = matches.len().saturating_sub(1);
    ctx.input_mut(|i| {
        if i.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
            return Some(HistoryAction::Close);
        }
        if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
            popup.selected = (popup.selected + 1).min(last);
        }
        if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
            popup.selected = popup.selected.saturating_sub(1);
        }
        let chosen = matches
            .get(popup.selected)
            .map(|&index| popup.entries[index].command.clone());
        if i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter) {
            chosen.map(HistoryAction::Send)
        } else if i.consume_key(egui::Modifiers::NONE, egui::Key::Enter) {
            chosen.map(HistoryAction::Take)
        } else {
            None
        }
    })
}

/// The matching commands of the send history, one row each: the command, its
/// age and a button that deletes it. Rows are taller on a touch screen.
fn history_rows(
    ui: &mut egui::Ui,
    popup: &HistoryPopup,
    matches: &[usize],
    touch: bool,
) -> Option<HistoryAction> {
    if matches.is_empty() {
        ui.weak(if popup.entries.is_empty() {
            "Nothing sent yet."
        } else {
            "No command matches."
        });
        return None;
    }
    let now_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let row_height = if touch { 36.0 } else { 0.0 };
    let mut action = None;
    for (row, &index) in matches.iter().enumerate() {
        let entry = &popup.entries[index];
        let selected = row == popup.selected;
        ui.horizontal(|ui| {
            ui.set_min_height(row_height);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("\u{2715}")
                    .on_hover_text("Delete from the history")
                    .clicked()
                {
                    action = Some(HistoryAction::Delete(entry.command.clone()));
                }
                ui.weak(crate::send_history::age(entry.timestamp_ns, now_ns));
                let response = history_row(ui, &entry.command, selected, row_height)
                    .on_hover_text("Click to put it into the send field, double-click to send it");
                if selected {
                    response.scroll_to_me(None);
                }
                if response.double_clicked() {
                    action = Some(HistoryAction::Send(entry.command.clone()));
                } else if response.clicked() {
                    action = Some(HistoryAction::Take(entry.command.clone()));
                }
            });
        });
    }
    action
}

/// One command in the send history list: left-aligned in the font of the
/// send field, cut off with an ellipsis where the row ends, highlighted when
/// chosen. A selectable button would centre the text.
fn history_row(ui: &mut egui::Ui, command: &str, selected: bool, height: f32) -> egui::Response {
    let height = height.max(ui.spacing().interact_size.y);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    let visuals = ui.style().interact_selectable(&response, selected);
    if selected || response.hovered() {
        ui.painter()
            .rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);
    }
    let padding = ui.spacing().button_padding.x;
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let mut job =
        egui::text::LayoutJob::simple_singleline(command.to_owned(), font, visuals.text_color());
    job.wrap =
        egui::text::TextWrapping::truncate_at_width((rect.width() - padding - padding).max(0.0));
    let galley = ui.painter().layout_job(job);
    let top_left = egui::pos2(
        rect.left() + padding,
        rect.center().y - galley.size().y / 2.0,
    );
    ui.painter().galley(top_left, galley, visuals.text_color());
    response
}

/// The foot of the send history list: the keys, and clearing the history
/// after a question.
fn history_footer(
    ui: &mut egui::Ui,
    popup: &mut HistoryPopup,
    apple: bool,
) -> Option<HistoryAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        if popup.confirm_clear {
            ui.label("Delete the whole send history of this port?");
            if ui.button("Delete").clicked() {
                action = Some(HistoryAction::Clear);
            }
            if ui.button("Keep").clicked() {
                popup.confirm_clear = false;
            }
            return;
        }
        ui.weak(format!(
            "\u{2191}\u{2193} choose \u{00b7} Enter edit \u{00b7} {} send \u{00b7} Esc close",
            if apple { "Cmd+Enter" } else { "Ctrl+Enter" }
        ));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_enabled(
                    !popup.entries.is_empty(),
                    egui::Button::new("Clear History\u{2026}").small(),
                )
                .clicked()
            {
                popup.confirm_clear = true;
            }
        });
    });
    action
}

/// Give a text field the cursor and select what is in it, so that typing
/// replaces the old text, as in the find field of other applications.
fn focus_text_field(ctx: &egui::Context, id: egui::Id, text: &str) {
    ctx.memory_mut(|memory| memory.request_focus(id));
    if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
        let end = text.chars().count();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(end),
            )));
        state.store(ctx, id);
    }
}

/// What the hover text says about a control line and what a click does.
fn signal_hint(name: &str, state: SignalLine) -> String {
    let (known, click) = match state {
        SignalLine::High => ("asserted by this window", "release it"),
        SignalLine::Low => ("released by this window", "assert it"),
        SignalLine::Unknown => (
            "not set by this window since the port was opened or a macro ran; \
             the real level cannot be read back",
            "assert it",
        ),
    };
    format!("{name}: {known}. Click to {click}.")
}

/// Room kept in front of a control line's button for its indicator.
const SIGNAL_LED_SIZE: f32 = 12.0;

/// Where a control line's button and indicator were drawn.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the rectangles are read by the layout test")
)]
struct SignalControl {
    clicked: bool,
    button: egui::Rect,
    led: egui::Rect,
}

/// A button for a control line with an indicator in front of it: a filled
/// dot when the window set it high, a ring when it set it low, a dash when it
/// does not know. Returns whether the button was clicked.
fn signal_control(ui: &mut egui::Ui, name: &str, state: SignalLine) -> bool {
    signal_control_at(ui, name, state).clicked
}

/// [`signal_control`], with where its parts ended up.
///
/// The indicator is drawn after the button, from the button's own rectangle.
/// Placed in a row of its own it was centred in the row's minimum height,
/// which is less than the button's, and sat above the middle of the button.
fn signal_control_at(ui: &mut egui::Ui, name: &str, state: SignalLine) -> SignalControl {
    let hint = signal_hint(name, state);
    let mut control = None;
    let width = SIGNAL_LED_SIZE
        + 4.0
        + label_width(ui, name, egui::TextStyle::Button)
        + ui.spacing().button_padding.x
        + ui.spacing().button_padding.x;
    keep_together(ui, width);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        // Keep the room; the dot is painted into it below.
        ui.add_space(SIGNAL_LED_SIZE);
        let response = ui.add(egui::Button::new(name).selected(state == SignalLine::High));
        let button = response.rect;
        let led = egui::Rect::from_center_size(
            egui::pos2(
                button.left() - ui.spacing().item_spacing.x - SIGNAL_LED_SIZE / 2.0,
                button.center().y,
            ),
            egui::vec2(SIGNAL_LED_SIZE, SIGNAL_LED_SIZE),
        );
        paint_signal_led(ui, led.center(), state);
        ui.interact(led, response.id.with("led"), egui::Sense::hover())
            .on_hover_text(hint.clone());
        let clicked = response.on_hover_text(hint).clicked();
        control = Some(SignalControl {
            clicked,
            button,
            led,
        });
    });
    control.expect("the closure ran")
}

/// Draw the indicator of a control line.
fn paint_signal_led(ui: &egui::Ui, center: egui::Pos2, state: SignalLine) {
    let painter = ui.painter();
    match state {
        SignalLine::High => {
            painter.circle_filled(center, 5.0, egui::Color32::from_rgb(70, 200, 110));
        }
        SignalLine::Low => {
            painter.circle_stroke(
                center,
                4.5,
                egui::Stroke::new(1.5, ui.visuals().text_color()),
            );
        }
        SignalLine::Unknown => {
            painter.line_segment(
                [center - egui::vec2(4.0, 0.0), center + egui::vec2(4.0, 0.0)],
                egui::Stroke::new(1.5, ui.visuals().weak_text_color()),
            );
        }
    }
}

/// The time of day in front of a row.
///
/// It is set in the same monospaced font as the row, so every row's text
/// starts at the same place. In the proportional font of the rest of the
/// window the digits have different widths (a `1` is narrower than a `0`),
/// and the text after the stamp moved sideways from row to row.
fn timestamp_text(timestamp: &str, color: Option<egui::Color32>) -> egui::RichText {
    let text = egui::RichText::new(timestamp).monospace();
    match color {
        Some(color) => text.color(color),
        None => text,
    }
}

/// The time of day a buffer row shows: `HH:MM:SS.mmm`, or `HH:MM:SS` where
/// the screen is narrow (an iPhone held upright). There the milliseconds took
/// four of some thirty columns from the line itself. The capture and an export
/// keep them either way.
fn shown_time_of_day(timestamp: &str, narrow: bool) -> &str {
    if narrow {
        timestamp.get(..8).unwrap_or(timestamp)
    } else {
        timestamp
    }
}

/// A label without the symbol in front of it, such as the arrow of "▶ Open
/// Demo": what a screen reader should say, which would otherwise read out the
/// symbol's name first.
fn spoken_label(label: &str) -> &str {
    label
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim_end()
}

/// Give a control the name a screen reader says, without its leading symbol.
fn speak_plainly(response: &egui::Response, role: egui::Role, label: &str) {
    let enabled = response.enabled();
    let spoken = spoken_label(label).to_string();
    response.widget_info(|| egui::WidgetInfo::labeled(role, enabled, &spoken));
}

/// Wording for the global REST indicator, independent of serial-port state.
#[cfg(feature = "rest")]
fn rest_indicator_label(state: Option<&crate::protocol::RestState>, unavailable: bool) -> String {
    if unavailable {
        return "REST unavailable".to_string();
    }
    match state {
        Some(state) if state.listening => format!("REST :{}", state.port),
        Some(_) => "REST off".to_string(),
        None => "REST checking…".to_string(),
    }
}

/// What the daemon says about its idle period and what holds it.
fn daemon_state_labels(ui: &mut egui::Ui, view: &crate::standalone::DaemonView) {
    let life = &view.lifecycle;
    let period = if life.idle_seconds == 0 {
        "Never stops by itself".to_string()
    } else {
        format!(
            "Stops after {} idle ({})",
            IdleTimeout(std::time::Duration::from_secs(life.idle_seconds)),
            life.source
        )
    };
    ui.label(period);
    let holds = if life.leases.is_empty() {
        life.stops_in_seconds.map_or_else(String::new, |seconds| {
            format!(
                "Nothing holds it; it stops in {} unless something happens.",
                crate::lifecycle::format_remaining(seconds)
            )
        })
    } else {
        let names: Vec<String> = life.leases.iter().map(ToString::to_string).collect();
        format!("Held by: {}", names.join(", "))
    };
    ui.label(
        egui::RichText::new(holds)
            .size(11.0)
            .color(egui::Color32::from_rgb(150, 150, 150)),
    );
}

/// The question that comes before the capture of a port is emptied.
struct ClearCaptureQuestion {
    /// Lines and bytes the capture holds, or why that could not be read.
    summary: Result<(u64, u64), String>,
    /// Copy the capture to the archive folder first. On unless the user
    /// turns it off: what is deleted here can only come back from the copy.
    archive: bool,
}

/// The question before the lines on one side of a line are deleted.
struct DeleteLinesQuestion {
    side: crate::standalone::LineSide,
    /// The last line this window had seen, so that a deletion below a line
    /// does not take lines that arrived while the question was open.
    through: Option<i64>,
    /// The line the deletion is taken around, as the person pointed at it.
    anchor: String,
    /// How many lines would go, or why that could not be counted.
    count: Result<u64, String>,
    /// Copy the capture to the archive folder first. On unless turned off.
    archive: bool,
}

/// Everything the firmware dialog needs to keep between frames.
///
/// One struct rather than a dozen fields on the window, so the whole feature
/// sits behind a single `cfg` and leaves no dead state when espflash support
/// is compiled out.
#[cfg(feature = "esp")]
#[derive(Default)]
struct FlashDialog {
    open: bool,
    /// Path to the firmware image, as typed.
    path: String,
    /// Empty means espflash picks its own flashing baud rate.
    baud: String,
    /// How the ROM loader is entered before synchronization.
    reset: crate::protocol::EspResetBefore,
    /// The layout lines, as typed, in the order of
    /// [`crate::protocol::EspFlashLayout::FORM`]. Empty means the default.
    layout: [String; 7],
    /// Lines from the running tool, oldest first.
    log: Vec<String>,
    running: Option<RunningFlash>,
    /// Outcome of the last run and whether it failed.
    outcome: Option<(String, bool)>,
    /// Second press needed before the flash is erased.
    erase_armed: bool,
}

/// The channels of a flash or erase that is still running.
#[cfg(feature = "esp")]
struct RunningFlash {
    lines: tokio::sync::mpsc::UnboundedReceiver<crate::esp::OutputLine>,
    result: tokio::sync::oneshot::Receiver<Result<String, String>>,
    /// What to call the operation in the outcome message.
    what: &'static str,
}

/// Longest run of tool output the firmware dialog keeps.
#[cfg(feature = "esp")]
const MAX_FLASH_LOG_LINES: usize = 2000;

/// Check what the dialog was asked to do before anything is released.
///
/// The port is disconnected as the first step of a run, so a request that was
/// never going to work has to be rejected before that happens. Erasing needs
/// no image, which is the only difference between the two operations here.
///
/// Returns the image path and the baud rate for espflash, where `None` leaves
/// the choice to the tool.
#[cfg(feature = "esp")]
fn check_flash_request(
    path: &str,
    baud: &str,
    erase: bool,
) -> Result<(String, Option<u32>), String> {
    let path = path.trim().to_string();
    if !erase {
        if path.is_empty() {
            return Err("Name a firmware image first.".to_string());
        }
        if !std::path::Path::new(&path).is_file() {
            return Err(format!("No file at '{path}'."));
        }
    }

    let baud = match baud.trim() {
        "" => None,
        text => match text.parse::<u32>() {
            Ok(value) if value > 0 => Some(value),
            _ => return Err(format!("'{text}' is not a baud rate.")),
        },
    };

    Ok((path, baud))
}

/// The hardware action an event asks for, if it asks for one.
///
/// Writing and reconfiguring have their own direct paths, so only these three
/// reach the action closure. `MonitorEvent` is the wire type for talking to a
/// parent process; `PortAction` is what a surface asks of hardware it holds
/// itself, and the terminal speaks it too.
fn port_action_of(event: &MonitorEvent) -> Option<crate::standalone::PortAction> {
    use crate::standalone::PortAction;
    match event {
        MonitorEvent::Break { duration_ms } => Some(PortAction::Break {
            duration_ms: *duration_ms,
        }),
        MonitorEvent::Signal { dtr, rts } => Some(PortAction::Signal {
            dtr: *dtr,
            rts: *rts,
        }),
        MonitorEvent::Macro { name } => Some(PortAction::Macro { name: name.clone() }),
        _ => None,
    }
}

/// Carry out one transfer, through the container when there is a sandbox.
///
/// The daemon reads and writes the file, and in the App Sandbox it is a
/// child of the app with no part in what a panel granted this process. So
/// there a file to send is copied into the container first, and received
/// files land in the container and are moved to the folder that was picked.
/// `staging` is the place for that, and `None` outside the sandbox, where
/// the path goes to the daemon as it is.
fn run_transfer(
    transfer: &crate::standalone::TransferFn,
    send: bool,
    path: &str,
    protocol: crate::modem::FileTransferProtocol,
    staging: Option<&std::path::Path>,
) -> Result<String, String> {
    let Some(root) = staging else {
        return transfer(send, path, protocol);
    };
    // What a crash left behind, if anything.
    crate::staging::sweep_stale(root, crate::staging::STALE_AFTER);
    let denied = |error: std::io::Error, what: &str| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            format!("Choose the {what} with Browse… so that devserial may use it.")
        } else {
            error.to_string()
        }
    };
    if send {
        let staged = crate::staging::stage_input(root, std::path::Path::new(path))
            .map_err(|e| denied(e, "file"))?;
        transfer(true, &staged.path().display().to_string(), protocol)
    } else {
        if matches!(path, "" | ".") {
            return Err("Choose the folder to receive into with Browse….".to_string());
        }
        let staged = crate::staging::stage_output_dir(root).map_err(|e| e.to_string())?;
        transfer(false, &staged.path().display().to_string(), protocol)?;
        let delivered = staged
            .deliver_all(std::path::Path::new(path))
            .map_err(|e| denied(e, "folder"))?;
        let names: Vec<String> = delivered
            .iter()
            .filter_map(|file| file.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        Ok(format!("{} in {path}", names.join(", ")))
    }
}

/// Reduce a tool's output to the one line that says what went wrong.
///
/// The **last** line, not the first. espflash opens with timestamped notes and
/// sometimes a warning about an unrelated option, then prints the reason last
/// inside a box-drawing frame. Taking the first line of a failed connection
/// yields "Monitor options were provided", which explains nothing; taking the
/// last yields "Failed to connect to the device", which is the answer.
///
/// The frame characters come off, because they are decoration around the words
/// rather than part of them.
#[cfg(feature = "esp")]
pub(crate) fn failure_summary(text: &str) -> String {
    text.lines()
        .map(|line| {
            line.trim()
                .trim_start_matches(['\u{2570}', '\u{2500}', '\u{25b6}', '\u{d7}', ' '])
                .trim()
        })
        .rev()
        .find(|line| !line.is_empty())
        .unwrap_or("no output")
        .to_string()
}

/// Changes the line settings of the open port.
///
/// Defined with the session rather than here, because the terminal takes the
/// same closure.
pub use crate::standalone::ReconfigureFn;
use crate::standalone::SignalLine;

// --- Public API (spawn/handle) ---

/// Handle to a running monitor child process.
pub struct MonitorHandle {
    child: std::process::Child,
    shutdown: Arc<AtomicBool>,
}

impl MonitorHandle {
    /// Signal the monitor to close.
    pub fn close(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.child.kill().ok();
        self.child.wait().ok();
    }

    /// The process id of the monitor window, to tell one window of a port
    /// from the next.
    #[must_use]
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Check if the monitor process is still running.
    #[must_use]
    pub fn is_open(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_none()
    }

    /// Take the stdout pipe for reading send-data from the monitor.
    #[allow(clippy::missing_const_for_fn)] // Option::take is not const
    pub fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }

    /// Take the stdin pipe for sending notifications to the monitor.
    #[allow(clippy::missing_const_for_fn)]
    pub fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin.take()
    }
}

/// Spawn a monitor as a child process.
///
/// # Errors
/// Returns error if the child process cannot be spawned.
pub fn spawn_monitor(
    port_name: &str,
    db_path: &Path,
    port_info: &str,
) -> Result<MonitorHandle, std::io::Error> {
    let exe = std::env::current_exe()?;
    let child = std::process::Command::new(exe)
        .arg("monitor-subprocess")
        .arg("--port")
        .arg(port_name)
        .arg("--db")
        .arg(db_path)
        .arg("--info")
        .arg(port_info)
        .stdin(std::process::Stdio::piped()) // parent-death detection
        .stdout(std::process::Stdio::piped()) // send-data channel (monitor → server)
        .stderr(std::process::Stdio::inherit())
        .spawn()?;

    Ok(MonitorHandle {
        child,
        shutdown: Arc::new(AtomicBool::new(false)),
    })
}

/// Entry point for the monitor subprocess started by the MCP server.
///
/// The parent process owns the serial port, so this window only displays the
/// capture database and reports user actions back over stdout.
///
/// # Errors
/// Returns an error if the database cannot be opened or the window fails.
pub fn run_monitor(port_name: &str, db_path: &Path, port_info: &str) -> Result<(), String> {
    // A person is in front of the window, so a keychain dialog can be
    // answered: the window may read a devserial key kept there.
    #[cfg(feature = "ssh")]
    crate::ssh::keys::set_interactive();
    let request = OpenPortRequest {
        port_name: port_name.to_string(),
        db_path: db_path.to_path_buf(),
        port_info: port_info.to_string(),
        settings: None,
    };

    if matches!(crate::gui_ipc::try_open_in_existing_gui(&request), Ok(true)) {
        // A window already exists in the running instance. Stay alive until the
        // parent closes our stdin, because the parent uses that pipe to detect
        // that the window is gone.
        wait_for_parent();
        return Ok(());
    }

    // The subprocess the MCP server spawns has no session: it reports user
    // actions over stdout, and has no route to the daemon's switch either.
    let storage = crate::storage::SqliteStorage::open(db_path)
        .map_err(|e| format!("failed to open capture database: {e}"))?;
    let history = storage.load_send_history(500).unwrap_or_default();
    run_monitor_inner(
        PortMonitorState::new(
            port_name.to_string(),
            port_info.to_string(),
            storage,
            history,
            None,
        ),
        crate::standalone::DaemonTarget::default(),
    )
}

/// Block until the parent process closes our stdin.
fn wait_for_parent() {
    use std::io::Read;
    let mut buf = [0u8; 64];
    let stdin = std::io::stdin();
    loop {
        let read = stdin.lock().read(&mut buf).unwrap_or(0);
        if read == 0 {
            return;
        }
    }
}

/// Run the monitor for a session attached to the daemon.
///
/// The state arrives fully wired, built by the same function as a window that
/// `devserial gui` opens, so the two cannot differ in what their buttons do.
/// They did: this entry point used to build its own state and left out the
/// connection switch, the action path and the line settings.
///
/// # Errors
/// Returns an error if the window fails.
///
/// `target` is the daemon the window's connection form starts on, so a second
/// port opened from it comes from the same daemon as the first.
pub fn run_monitor_with_state(
    state: PortMonitorState,
    target: crate::standalone::DaemonTarget,
) -> Result<(), String> {
    #[cfg(feature = "ssh")]
    crate::ssh::keys::set_interactive();
    run_monitor_inner(state, target)
}

/// Publish the current edit state to the native menu.
pub fn update_macos_edit_state(state: EditState) {
    platform::update_edit_state(state);
}

/// Clipboard text from the platform, if it offers native access.
fn get_clipboard_text() -> Option<String> {
    platform::clipboard_text()
}

/// Shown where a typed path cannot be read in the App Sandbox.
///
/// Only the item the user picked in a panel is open to the sandboxed app, so
/// a path that was typed fails with a permission error and the way out is the
/// panel.
#[cfg(feature = "esp")]
const SANDBOX_READ_HINT: &str = "Choose the file with Browse… so that devserial may read it.";

/// Shown where a typed destination cannot be written in the App Sandbox.
const SANDBOX_WRITE_HINT: &str =
    "Choose the destination with Browse… so that devserial may write it.";

/// Whether the App Sandbox keeps this process from reading `path`.
///
/// Opening is the test, not a `stat`: the sandbox lets a process look at the
/// metadata of many paths it may not read. Outside the sandbox a permission
/// error is an ordinary one, so the answer is always no there.
#[cfg(feature = "esp")]
fn sandbox_denies_read(path: &str) -> bool {
    crate::paths::in_app_sandbox()
        && !path.trim().is_empty()
        && matches!(
            std::fs::File::open(path.trim()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied
        )
}

/// A "Browse…" button for a path field, where the platform has a panel.
///
/// Returns the path the user chose. The panel is modal and blocks the frame
/// until it closes, which is what a native panel does; egui is told to draw
/// again afterwards because the pointer state it holds is from before.
fn browse_button(
    ui: &mut egui::Ui,
    label: &str,
    kind: platform::PathChoice,
    title: &str,
    suggested_name: &str,
) -> Option<String> {
    if !platform::has_path_dialog() {
        return None;
    }
    if !ui.button(label).on_hover_text(title).clicked() {
        return None;
    }
    let chosen = platform::choose_path(kind, title, suggested_name)?;
    ui.ctx().request_repaint();
    Some(chosen.to_string_lossy().into_owned())
}

/// Context menu shared by every text field in the GUI.
fn text_edit_context_menu(ui: &mut egui::Ui, text: &mut String) {
    let has_text = !text.is_empty();
    let clipboard = get_clipboard_text();
    let has_clipboard = clipboard.as_ref().is_some_and(|s| !s.is_empty());

    if ui
        .add_enabled(has_text, egui::Button::new("✂ Cut").shortcut_text("Cmd+X"))
        .clicked()
    {
        ui.ctx().copy_text(text.clone());
        text.clear();
        ui.close();
    }

    if ui
        .add_enabled(
            has_text,
            egui::Button::new("📋 Copy").shortcut_text("Cmd+C"),
        )
        .clicked()
    {
        ui.ctx().copy_text(text.clone());
        ui.close();
    }

    if ui
        .add_enabled(
            has_clipboard,
            egui::Button::new("📥 Paste").shortcut_text("Cmd+V"),
        )
        .clicked()
    {
        if let Some(clip) = clipboard {
            text.push_str(&clip);
        }
        ui.close();
    }

    ui.separator();

    if ui
        .add_enabled(
            has_text,
            egui::Button::new("Select All").shortcut_text("Cmd+A"),
        )
        .clicked()
    {
        ui.close();
    }

    if ui
        .add_enabled(has_text, egui::Button::new("⌫ Clear"))
        .clicked()
    {
        text.clear();
        ui.close();
    }
}

/// The scale control in the status bar.
///
/// Two steps and a readout, so the scale can be found without knowing the
/// menu or the key combination. It sits in a layout that runs right to left,
/// which is why the plus comes first: the widget added first is the one
/// furthest right.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn render_zoom_control(ui: &mut egui::Ui) {
    let factor = ui.ctx().zoom_factor();

    if ui
        .add_enabled(factor < MAX_ZOOM, egui::Button::new("+").small())
        .on_hover_text("Enlarge the interface (Cmd+Plus)")
        .clicked()
    {
        egui::gui_zoom::zoom_in(ui.ctx());
    }

    // A click on the readout returns to unscaled, the same thing Cmd+0 does.
    let percent = (factor * 100.0).round() as i32;
    if ui
        .add(
            egui::Label::new(
                egui::RichText::new(format!("{percent} %"))
                    .color(egui::Color32::from_rgb(160, 160, 160)),
            )
            .sense(egui::Sense::click()),
        )
        .on_hover_text("Back to 100 % (Cmd+0)")
        .clicked()
    {
        ui.ctx().set_zoom_factor(1.0);
    }

    if ui
        .add_enabled(factor > MIN_ZOOM, egui::Button::new("\u{2212}").small())
        .on_hover_text("Shrink the interface (Cmd+Minus)")
        .clicked()
    {
        egui::gui_zoom::zoom_out(ui.ctx());
    }
}

/// Standard window options for a devserial GUI window.
fn window_options(title: String, size: [f32; 2], min_size: [f32; 2]) -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("devserial")
            .with_title(title)
            .with_icon(load_icon())
            .with_inner_size(size)
            .with_min_inner_size(min_size),
        #[cfg(target_os = "ios")]
        wgpu_options: ios_renderer(),
        ..Default::default()
    }
}

/// The renderer on iOS asks the GPU for what it has rather than for wgpu's
/// defaults. egui needs far less than either, and the defaults are more than
/// some devices offer: the simulator has 15 inter-stage shader variables where
/// the defaults ask for 16, and the window would not open.
#[cfg(target_os = "ios")]
fn ios_renderer() -> eframe::egui_wgpu::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
    WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(WgpuSetupCreateNew {
            device_descriptor: Arc::new(|adapter| eframe::wgpu::DeviceDescriptor {
                label: Some("devserial"),
                required_limits: adapter.limits(),
                ..Default::default()
            }),
            // eframe fills in the display handle of its window.
            ..WgpuSetupCreateNew::without_display_handle()
        }),
        ..Default::default()
    }
}

/// Whether this device has serial ports of its own and runs a daemon for them.
///
/// An iPad or iPhone has none until devserial carries its own `DriverKit`
/// drivers, which need an entitlement Apple grants for distribution
/// separately. Until then the app is only a window onto daemons on other machines: it offers no
/// "This machine" and lists no ports before a daemon is chosen.
pub(crate) const fn has_local_ports() -> bool {
    !cfg!(target_os = "ios")
}

/// The file of the system's interface font, as `CoreText` names it.
///
/// iOS keeps San Francisco at a path of its own choosing, and in the simulator
/// that path lies inside the simulator's runtime rather than under
/// `/System/Library/Fonts`, so the font is asked for instead of looked for.
#[cfg(target_os = "ios")]
fn ios_system_font() -> Option<String> {
    use objc2_core_foundation::CFURL;
    use objc2_core_text::{CTFont, CTFontUIFontType, kCTFontURLAttribute};
    #[allow(unsafe_code)]
    // SAFETY: plain CoreText queries without borrowed state; the returned
    // objects are reference-counted and released when dropped.
    let url = unsafe {
        let font = CTFont::new_ui_font_for_language(CTFontUIFontType::System, 0.0, None)?;
        font.attribute(kCTFontURLAttribute)?
    };
    let path = url.downcast::<CFURL>().ok()?.to_file_path()?;
    path.to_str().map(str::to_owned)
}

/// What the connect form says on a device without serial ports of its own
/// before a daemon is chosen.
///
/// Once the `DriverKit` drivers ship, a device that has them asks for a cable
/// instead: "Connect a USB serial adapter (an FTDI, Silicon Labs, WCH or
/// Prolific chip, or a board with native USB), or choose a daemon on another
/// machine." That text
/// waits until attached adapters are also detected and offered here.
const NO_LOCAL_PORTS: &str = "An iPhone or iPad cannot drive USB serial adapters itself yet, \
     because Apple does not allow it. devserial reaches the serial ports of a \
     computer instead, through the devserial daemon running there: one found \
     on this network, or user@host over SSH.";

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "jetbrains_mono".to_owned(),
        Arc::new(egui::FontData::from_static(include_bytes!(
            "../resources/fonts/JetBrainsMono-Regular.ttf"
        ))),
    );
    fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .insert(0, "jetbrains_mono".to_owned());

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    for (name, family, bytes) in [
        (
            "inter",
            egui::FontFamily::Proportional,
            include_bytes!("../resources/fonts/Inter.ttf").as_slice(),
        ),
        (
            "inter_mono",
            egui::FontFamily::Monospace,
            include_bytes!("../resources/fonts/InterMono-Regular.ttf").as_slice(),
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), Arc::new(egui::FontData::from_static(bytes)));
        fonts
            .families
            .entry(family)
            .or_default()
            .insert(0, name.into());
    }
    // Read Apple's faces locally. No system font is redistributed.
    #[cfg(target_os = "macos")]
    for (name, family, path) in [
        (
            "system_ui",
            egui::FontFamily::Proportional,
            "/System/Library/Fonts/SFNS.ttf",
        ),
        (
            "system_mono",
            egui::FontFamily::Monospace,
            "/System/Library/Fonts/SFNSMono.ttf",
        ),
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            let mut data = egui::FontData::from_owned(bytes);
            // The variable SF Mono file defaults to Light on some macOS versions.
            data.tweak.coords.push(b"wght", 400.0);
            if family == egui::FontFamily::Proportional {
                data.tweak.coords.push(b"opsz", 17.0);
            }
            fonts.font_data.insert(name.into(), Arc::new(data));
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, name.into());
        }
    }
    #[cfg(target_os = "ios")]
    {
        let system_font = ios_system_font();
        #[cfg(target_os = "ios")]
        let candidates: &[&str] = &system_font.as_deref().into_iter().collect::<Vec<_>>();
        for &path in candidates {
            if let Ok(data) = std::fs::read(path) {
                fonts.font_data.insert(
                    "system_ui".to_owned(),
                    Arc::new(egui::FontData::from_owned(data)),
                );
                fonts
                    .families
                    .entry(egui::FontFamily::Proportional)
                    .or_default()
                    .insert(0, "system_ui".to_owned());
                break;
            }
        }
    }

    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .push("jetbrains_mono".to_owned());

    ctx.set_fonts(fonts);
}

// Reserve the button height before a wrapped row lays out its first item.
// The dot is geometry so a fallback symbol font cannot shift the baseline.
fn connection_indicator(ui: &mut egui::Ui, color: egui::Color32, text: &str) -> egui::Response {
    let galley = egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Button,
    );
    let size = galley.size();
    let height = 2.0_f32
        .mul_add(ui.spacing().button_padding.y, size.y)
        .max(ui.spacing().interact_size.y);
    let radius = size.y * 0.23;
    let inset = radius.mul_add(2.0, ui.spacing().icon_spacing);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(size.x + inset, height), egui::Sense::hover());
    let center = rect.center().y;
    ui.painter()
        .circle_filled(egui::pos2(rect.left() + radius, center), radius, color);
    ui.painter().galley(
        egui::pos2(rect.left() + inset, center - size.y / 2.0),
        galley,
        color,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), text));
    response
}

#[derive(Clone, Copy)]
enum ToolbarIcon {
    Connection,
    Settings,
    Export,
    Pause,
    Resume,
    Filter,
    More,
    Collapse,
}

/// A compact toolbar button whose icon is drawn from vector primitives, so
/// its appearance does not depend on a platform symbol font.
#[expect(
    clippy::too_many_lines,
    reason = "one vector drawing definition for compact toolbar controls"
)]
fn toolbar_icon_button(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    label: &str,
    enabled: bool,
) -> egui::Response {
    let response = ui.add_enabled(
        enabled,
        egui::Button::new("").min_size(egui::vec2(34.0, 30.0)),
    );
    let color = ui
        .visuals()
        .widgets
        .inactive
        .fg_stroke
        .color
        .gamma_multiply(if enabled { 1.0 } else { 0.45 });
    let stroke = egui::Stroke::new(1.7, color);
    let rect = response.rect.shrink(8.0);
    let center = rect.center();
    let line = |from: egui::Pos2, to: egui::Pos2| {
        ui.painter().line_segment([from, to], stroke);
    };
    match icon {
        ToolbarIcon::Connection => {
            ui.painter().circle_stroke(center, 6.0, stroke);
            line(
                egui::pos2(center.x, center.y - 9.0),
                egui::pos2(center.x, center.y - 1.0),
            );
        }
        ToolbarIcon::Settings => {
            ui.painter().circle_stroke(center, 3.1, stroke);
            for step in [0_u8, 1, 2, 3, 4, 5, 6, 7] {
                let angle = std::f32::consts::TAU * f32::from(step) / 8.0;
                let (sin, cos) = angle.sin_cos();
                line(
                    center + egui::vec2(cos * 4.5, sin * 4.5),
                    center + egui::vec2(cos * 7.0, sin * 7.0),
                );
            }
        }
        ToolbarIcon::Export => {
            line(
                egui::pos2(center.x, center.y - 7.0),
                egui::pos2(center.x, center.y + 2.0),
            );
            line(
                egui::pos2(center.x - 3.5, center.y - 1.0),
                egui::pos2(center.x, center.y + 2.5),
            );
            line(
                egui::pos2(center.x + 3.5, center.y - 1.0),
                egui::pos2(center.x, center.y + 2.5),
            );
            line(
                egui::pos2(center.x - 7.0, center.y + 3.0),
                egui::pos2(center.x - 7.0, center.y + 7.0),
            );
            line(
                egui::pos2(center.x - 7.0, center.y + 7.0),
                egui::pos2(center.x + 7.0, center.y + 7.0),
            );
            line(
                egui::pos2(center.x + 7.0, center.y + 7.0),
                egui::pos2(center.x + 7.0, center.y + 3.0),
            );
        }
        ToolbarIcon::Pause => {
            line(
                egui::pos2(center.x - 3.0, center.y - 6.0),
                egui::pos2(center.x - 3.0, center.y + 6.0),
            );
            line(
                egui::pos2(center.x + 3.0, center.y - 6.0),
                egui::pos2(center.x + 3.0, center.y + 6.0),
            );
        }
        ToolbarIcon::Resume => {
            ui.painter().add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(center.x - 4.0, center.y - 7.0),
                    egui::pos2(center.x + 6.0, center.y),
                    egui::pos2(center.x - 4.0, center.y + 7.0),
                ],
                color,
                egui::Stroke::NONE,
            ));
        }
        ToolbarIcon::Filter => {
            line(
                egui::pos2(center.x - 7.0, center.y - 6.0),
                egui::pos2(center.x + 7.0, center.y - 6.0),
            );
            line(
                egui::pos2(center.x - 7.0, center.y - 6.0),
                egui::pos2(center.x - 2.0, center.y),
            );
            line(
                egui::pos2(center.x + 7.0, center.y - 6.0),
                egui::pos2(center.x + 2.0, center.y),
            );
            line(
                egui::pos2(center.x - 2.0, center.y),
                egui::pos2(center.x - 2.0, center.y + 6.0),
            );
            line(
                egui::pos2(center.x + 2.0, center.y),
                egui::pos2(center.x + 2.0, center.y + 6.0),
            );
            line(
                egui::pos2(center.x - 2.0, center.y + 6.0),
                egui::pos2(center.x + 2.0, center.y + 6.0),
            );
        }
        ToolbarIcon::More => {
            for offset in [-5.0, 0.0, 5.0] {
                ui.painter()
                    .circle_filled(egui::pos2(center.x + offset, center.y), 1.3, color);
            }
        }
        ToolbarIcon::Collapse => {
            line(
                egui::pos2(center.x - 6.0, center.y + 2.0),
                egui::pos2(center.x, center.y - 4.0),
            );
            line(
                egui::pos2(center.x, center.y - 4.0),
                egui::pos2(center.x + 6.0, center.y + 2.0),
            );
            line(
                egui::pos2(center.x - 6.0, center.y + 6.0),
                egui::pos2(center.x + 6.0, center.y + 6.0),
            );
        }
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    response.on_hover_text(label)
}

#[cfg(test)]
#[test]
fn connection_indicator_aligns_with_the_first_toolbar_button() {
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(scale);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.spacing_mut().button_padding.y = 5.0;
            for state in ["Connected", "Disconnected", "Retrying", "Reconnecting"] {
                ui.horizontal_wrapped(|ui| {
                    let label = connection_indicator(ui, egui::Color32::GREEN, state);
                    let button = ui.button("Disconnect");
                    let delta = (label.rect.center().y - button.rect.center().y).abs();
                    assert!(delta <= 0.5 / scale, "{state} at {scale}x: {delta} pt");
                });
            }
        });
        output.textures_delta.clear();
    }
}

#[cfg(test)]
#[test]
fn compact_toolbar_icons_wrap_inside_a_narrow_row() {
    let ctx = egui::Context::default();
    let mut edges = Vec::new();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        ui.set_width(82.0);
        let right = ui.max_rect().right();
        ui.horizontal_wrapped(|ui| {
            for (icon, label) in [
                (ToolbarIcon::Connection, "Reconnect"),
                (ToolbarIcon::Settings, "Serial settings"),
                (ToolbarIcon::Export, "Export lines"),
                (ToolbarIcon::Pause, "Pause display"),
                (ToolbarIcon::Resume, "Resume display"),
                (ToolbarIcon::Filter, "Focus filter"),
                (ToolbarIcon::More, "Show toolbar"),
                (ToolbarIcon::Collapse, "Hide toolbar"),
            ] {
                edges.push(toolbar_icon_button(ui, icon, label, true).rect.right());
            }
        });
        assert!(edges.iter().all(|edge| *edge <= right + 0.5));
    });
    output.textures_delta.clear();
}

/// Shared by the standalone monitor and connection manager.
fn configure_style(ctx: &egui::Context) {
    install_fonts(ctx);
    let mut style = (*ctx.global_style()).clone();
    // Keep the glyph atlas at native display scale. On Retina screens the
    // unhinted outline preserves SF's curves; 1x screens benefit from hinting.
    style.visuals.text_options.font_hinting = ctx.pixels_per_point() < 1.5;
    style.visuals.text_options.subpixel_binning = true;
    for (role, size) in [
        (egui::TextStyle::Small, 12.0),
        (egui::TextStyle::Body, 14.0),
        (egui::TextStyle::Button, 14.0),
        (egui::TextStyle::Heading, 21.0),
        (egui::TextStyle::Monospace, 13.0),
    ] {
        if let Some(font) = style.text_styles.get_mut(&role) {
            font.size = size;
        }
    }
    style.spacing.item_spacing = egui::vec2(8.0, 5.0);
    style.spacing.button_padding = egui::vec2(9.0, 5.0);

    ctx.set_global_style(style);

    // The scale is part of how the interface is drawn, so it is restored with
    // the fonts and the spacing rather than by each entry point separately.
    if let Some(factor) = stored_zoom() {
        ctx.set_zoom_factor(factor);
    }
}

/// Initialize the native app menu and reflect the current shared colour state.
fn init_platform_app() {
    platform::init_app();
    platform::update_color_state(color::ui_enabled(), color::ui_is_locked());
}

/// Start the GUI socket server if this platform supports multiplexing.
fn start_socket_server(
    tx: std::sync::mpsc::Sender<GuiCommand>,
    ctx_holder: &Arc<std::sync::Mutex<Option<egui::Context>>>,
    open_ports: &crate::gui_ipc::OpenPortsView,
) -> Option<crate::gui_ipc::GuiSocketServer> {
    #[cfg(unix)]
    {
        match crate::gui_ipc::start_gui_socket_server(
            tx,
            Arc::clone(ctx_holder),
            Arc::clone(open_ports),
        ) {
            Ok(server) => Some(server),
            Err(e) => {
                tracing::warn!(error = %e, "GUI multiplexing is unavailable");
                None
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (tx, ctx_holder, open_ports);
        None
    }
}

/// Run the GUI without opening a port up front.
///
/// # Errors
/// Returns an error if the window cannot be initialized.
pub fn run_monitor_gui(target: crate::standalone::DaemonTarget) -> Result<(), String> {
    // A person is in front of the window, so a keychain dialog can be
    // answered: the window may read a devserial key kept there.
    #[cfg(feature = "ssh")]
    crate::ssh::keys::set_interactive();
    init_platform_app();

    let ctx_holder: Arc<std::sync::Mutex<Option<egui::Context>>> =
        Arc::new(std::sync::Mutex::new(None));
    let open_ports: crate::gui_ipc::OpenPortsView = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (tx, rx) = std::sync::mpsc::channel();
    let socket_server = start_socket_server(tx, &ctx_holder, &open_ports);

    let mut config_dialog = PortConfigDialogState::for_target(target);
    config_dialog.is_open = true;

    let app = MultiMonitorApp {
        monitors: Vec::new(),
        commands: rx,
        open_ports,
        _socket_server: socket_server,
        icon_texture: None,
        config_dialog,
        connect_view_height: 0.0,
        grown_for_monitor: false,
        last_zoom: stored_zoom().unwrap_or(1.0),
        touch_scale: stored_zoom().unwrap_or(1.0),
        touch_scale_saved: stored_zoom().unwrap_or(1.0),
        pinch: PinchTracker::default(),
        quit_question: None,
        quit_pending: None,
        quit_resolved: false,
        // An iPad or iPhone has no AI tools that read skill files.
        skill_offer: if has_local_ports() {
            crate::agent_skill::Offer::for_this_user()
        } else {
            None
        },
        skill_result: None,
    };

    let options = window_options(
        format!("devserial v{}", env!("CARGO_PKG_VERSION")),
        CONNECT_WINDOW_SIZE,
        [520.0, 380.0],
    );

    eframe::run_native(
        "devserial",
        options,
        Box::new(move |cc| {
            init_platform_app();
            configure_style(&cc.egui_ctx);
            if let Ok(mut guard) = ctx_holder.lock() {
                *guard = Some(cc.egui_ctx.clone());
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("eframe error: {e}"))
}

fn run_monitor_inner(
    initial: PortMonitorState,
    target: crate::standalone::DaemonTarget,
) -> Result<(), String> {
    init_platform_app();

    let port_name = initial.port_name.clone();
    let port_info = initial.port_info.clone();
    let has_session = initial.writer.is_some();

    let ctx_holder: Arc<std::sync::Mutex<Option<egui::Context>>> =
        Arc::new(std::sync::Mutex::new(None));
    let open_ports: crate::gui_ipc::OpenPortsView =
        Arc::new(std::sync::Mutex::new(vec![port_name.clone()]));

    let (tx, rx) = std::sync::mpsc::channel();
    let socket_server = start_socket_server(tx, &ctx_holder, &open_ports);

    let app = MultiMonitorApp {
        monitors: vec![initial],
        commands: rx,
        open_ports,
        _socket_server: socket_server,
        icon_texture: None,
        config_dialog: PortConfigDialogState::for_target(target),
        connect_view_height: 0.0,
        grown_for_monitor: false,
        last_zoom: stored_zoom().unwrap_or(1.0),
        touch_scale: stored_zoom().unwrap_or(1.0),
        touch_scale_saved: stored_zoom().unwrap_or(1.0),
        pinch: PinchTracker::default(),
        quit_question: None,
        quit_pending: None,
        quit_resolved: false,
        // An iPad or iPhone has no AI tools that read skill files.
        skill_offer: if has_local_ports() {
            crate::agent_skill::Offer::for_this_user()
        } else {
            None
        },
        skill_result: None,
    };

    let options = window_options(
        format!(
            "{port_name} ({port_info}) — devserial v{}",
            env!("CARGO_PKG_VERSION")
        ),
        [900.0, 600.0],
        [500.0, 350.0],
    );

    let ctx_for_thread = Arc::clone(&ctx_holder);
    eframe::run_native(
        "devserial",
        options,
        Box::new(move |cc| {
            init_platform_app();
            configure_style(&cc.egui_ctx);
            if let Ok(mut guard) = ctx_for_thread.lock() {
                *guard = Some(cc.egui_ctx.clone());
            }

            // A window the MCP server spawned has no session of its own and
            // uses stdin as its lifeline: a byte means new data, end of file
            // means the parent is gone.
            if !has_session {
                std::thread::spawn(move || {
                    use std::io::Read;
                    let mut buf = [0u8; 64];
                    let stdin = std::io::stdin();
                    loop {
                        if stdin.lock().read(&mut buf).unwrap_or(0) == 0 {
                            std::process::exit(0);
                        }
                        if let Some(ctx) = ctx_holder.lock().ok().and_then(|g| g.clone()) {
                            ctx.request_repaint();
                        }
                    }
                });
            }

            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("eframe error: {e}"))
}

// --- Internal types ---

#[derive(Clone)]
struct DisplayLine {
    timestamp: String,
    /// Raw ingestion timestamp, kept so an export of the visible buffer carries
    /// real times instead of blanks.
    timestamp_ns: i64,
    payload: String,
    is_sent: bool,
    /// The line's id in the capture. `None` for what only exists on screen: a
    /// line sent from here that is not in the capture, or a marker that could
    /// not be stored.
    id: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExportScope {
    AllDb,
    VisibleBuffer,
    CustomRange,
}

// --- macOS-style Dialog Action Button Bar ---

/// Standard macOS-style dialog action button bar.
///
/// Places Cancel on the left and the primary action button on the far right
/// with macOS blue accent styling and proper keyboard handling (Enter / Escape).
pub struct MacosDialogButtons<'a> {
    pub cancel_label: &'a str,
    pub primary_label: &'a str,
    pub primary_enabled: bool,
    pub primary_tooltip: Option<&'a str>,
    /// Whether Enter and Escape press the buttons. A dialog that is not modal
    /// turns this off while the keyboard belongs to the window behind it.
    pub keys_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogAction {
    None,
    Cancel,
    Primary,
}

impl<'a> MacosDialogButtons<'a> {
    #[must_use]
    pub const fn new(primary_label: &'a str) -> Self {
        Self {
            cancel_label: "Cancel",
            primary_label,
            primary_enabled: true,
            primary_tooltip: None,
            keys_enabled: true,
        }
    }

    #[must_use]
    pub const fn with_cancel(mut self, cancel_label: &'a str) -> Self {
        self.cancel_label = cancel_label;
        self
    }

    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.primary_enabled = enabled;
        self
    }

    #[must_use]
    pub const fn with_keys(mut self, enabled: bool) -> Self {
        self.keys_enabled = enabled;
        self
    }

    #[must_use]
    pub const fn with_tooltip(mut self, tooltip: &'a str) -> Self {
        self.primary_tooltip = Some(tooltip);
        self
    }

    pub fn show(&self, ui: &mut egui::Ui) -> DialogAction {
        ui.add_space(12.0);
        ui.separator();
        ui.add_space(8.0);

        let mut action = DialogAction::None;

        // `with_layout` hands the child the whole remaining rectangle, and for a
        // horizontal layout `Align::Center` is the vertical axis. The buttons
        // then float in the middle of whatever space is left, and the enclosing
        // group grows with them. Allocating one row's height pins them under
        // the separator where they belong.
        let row_height = ui.spacing().interact_size.y.max(24.0);
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), row_height),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                let mut primary_btn =
                    egui::Button::new(egui::RichText::new(self.primary_label).strong().color(
                        if self.primary_enabled {
                            egui::Color32::from_rgb(255, 255, 255)
                        } else {
                            egui::Color32::from_rgb(140, 140, 140)
                        },
                    ))
                    .min_size(egui::vec2(84.0, 24.0));

                if self.primary_enabled {
                    primary_btn = primary_btn.fill(egui::Color32::from_rgb(0, 122, 255));
                }

                let mut primary_resp = ui.add_enabled(self.primary_enabled, primary_btn);
                speak_plainly(&primary_resp, egui::Role::Button, self.primary_label);
                if let Some(tt) = self.primary_tooltip {
                    primary_resp = primary_resp.on_hover_text(tt);
                }
                if primary_resp.clicked()
                    || (self.primary_enabled
                        && self.keys_enabled
                        && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                {
                    action = DialogAction::Primary;
                }

                ui.add_space(8.0);

                if !self.cancel_label.is_empty() {
                    let cancel_btn =
                        egui::Button::new(self.cancel_label).min_size(egui::vec2(72.0, 24.0));
                    let cancel_resp = ui.add(cancel_btn);
                    if cancel_resp.clicked()
                        || (self.keys_enabled && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                    {
                        action = DialogAction::Cancel;
                    }
                }
            },
        );

        action
    }
}

/// Whether a port name refers to a device an open window already holds.
///
/// Compares devices rather than strings, so the second device node of the same
/// hardware is recognised too.
/// Ask the daemon of another machine for its serial ports, on a thread of its
/// own so the window keeps drawing while SSH connects.
fn list_remote_ports(
    target: crate::standalone::DaemonTarget,
) -> std::sync::mpsc::Receiver<Result<Vec<String>, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let answer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("cannot start the runtime: {e}"))
            .and_then(|runtime| {
                runtime.block_on(async {
                    match target
                        .client()
                        .send(crate::protocol::RequestPayload::ListHardware)
                        .await
                    {
                        Ok(crate::protocol::ResponsePayload::HardwarePorts(ports)) => Ok(ports),
                        Ok(other) => Err(format!("unexpected answer: {other:?}")),
                        Err(e) => Err(e.to_string()),
                    }
                })
            });
        let _ = tx.send(answer);
    });
    rx
}

/// How the port list names `port`: the demo by what it is, a device by its
/// path.
fn port_choice_label(port: &str) -> String {
    if crate::demo::is_demo(port) {
        format!("{} (simulated)", crate::demo::DEMO_TITLE)
    } else {
        port.to_string()
    }
}

fn is_active(active_ports: &[String], port: &str) -> bool {
    active_ports
        .iter()
        .any(|active| crate::port_manager::same_device(active, port))
}

// --- Shared line-setting controls ---

/// Baud selector with presets and a free-text field.
///
/// Used by the connection dialog and by the per-window settings dialog, which
/// previously carried two copies of this list.
/// Content width of the connection form, shared by both places that draw it.
const FORM_WIDTH: f32 = 344.0;

/// Room a "Browse…" button takes beside a path field, spacing included, which
/// the field gives up so the dialog keeps its width.
const BROWSE_WIDTH: f32 = 80.0;

/// How much larger the connection form is drawn on a touch screen.
///
/// At the scale of a desktop window the form took up a quarter of an iPad's
/// width, in type too small to read at arm's length and with targets too
/// small for a finger.
const TOUCH_FORM_SCALE: f32 = 1.25;

/// Content width of the connection form on this kind of device.
fn connect_form_width() -> f32 {
    if has_local_ports() {
        FORM_WIDTH
    } else {
        FORM_WIDTH * TOUCH_FORM_SCALE
    }
}

/// Enlarge type, spacing and targets of `ui` for a finger, by
/// [`TOUCH_FORM_SCALE`]. Only `ui` and what is drawn inside it change.
fn touch_form_style(ui: &mut egui::Ui) {
    let style = ui.style_mut();
    for font in style.text_styles.values_mut() {
        font.size *= TOUCH_FORM_SCALE;
    }
    style.spacing.interact_size *= TOUCH_FORM_SCALE;
    style.spacing.button_padding *= TOUCH_FORM_SCALE;
    style.spacing.item_spacing *= TOUCH_FORM_SCALE;
    style.spacing.icon_width *= TOUCH_FORM_SCALE;
    style.spacing.icon_width_inner *= TOUCH_FORM_SCALE;
}

/// Window size while only the connection form is shown.
const CONNECT_WINDOW_SIZE: [f32; 2] = [560.0, 620.0];

/// Window size once a port is open and the monitor takes over.
const MONITOR_WINDOW_SIZE: [f32; 2] = [920.0, 620.0];

/// The range the interface scale may take.
///
/// The same bounds `egui::gui_zoom` enforces on its own steps, restated here
/// because a value read back from the settings store has not been through
/// them.
const MIN_ZOOM: f32 = 0.2;
const MAX_ZOOM: f32 = 5.0;

/// Where the interface scale is kept between runs.
const ZOOM_SETTING: &str = "ui.zoom";

/// Read the interface scale from the last run.
///
/// A preference must never keep the window from opening, so every failure
/// along the way, a missing database included, simply means the default.
fn stored_zoom() -> Option<f32> {
    let db = crate::state::StateDb::open(&crate::standalone::gui_data_dir()).ok()?;
    let factor: f32 = db.setting(ZOOM_SETTING).ok()??.parse().ok()?;
    factor.is_finite().then(|| factor.clamp(MIN_ZOOM, MAX_ZOOM))
}

/// Remember the interface scale for the next run.
fn store_zoom(factor: f32) {
    if let Ok(db) = crate::state::StateDb::open(&crate::standalone::gui_data_dir()) {
        drop(db.set_setting(ZOOM_SETTING, &factor.to_string()));
    }
}

fn baud_controls(ui: &mut egui::Ui, id: &str, baud: &mut u32, custom: &mut String) {
    // Both the connect dialog and the settings panel draw this row, so the
    // widgets inside it need ids that cannot collide.
    ui.push_id(id, |ui| {
        ui.horizontal(|ui| {
            // The field is the value. The menu beside it only writes into the
            // field, so there is one place to read the baud rate instead of a
            // dropdown and a text box showing the same number side by side.
            let response = ui.add(
                egui::TextEdit::singleline(custom)
                    .desired_width(96.0)
                    .font(egui::TextStyle::Monospace),
            );
            response.context_menu(|ui| {
                text_edit_context_menu(ui, custom);
            });
            if response.changed()
                && let Ok(value) = custom.trim().parse::<u32>()
                && value > 0
            {
                *baud = value;
            }

            ui.menu_button("Presets ⏷", |ui| {
                for preset in BAUD_PRESETS {
                    if ui
                        .selectable_label(*baud == preset, preset.to_string())
                        .clicked()
                    {
                        *baud = preset;
                        *custom = preset.to_string();
                        ui.close();
                    }
                }
            })
            .response
            .on_hover_text("Insert a common baud rate");

            // A value the field cannot be parsed from is the one thing a reader
            // has to be told about, because the dialog silently falls back.
            if !custom.trim().parse::<u32>().is_ok_and(|value| value > 0) {
                ui.colored_label(
                    egui::Color32::from_rgb(255, 180, 60),
                    format!("using {baud}"),
                );
            }
        });
    });
}

/// How far the on-screen keyboard reaches into the window from below, in
/// the window's own points (`UIKit`'s), as the iOS app shell last reported it.
static KEYBOARD_INSET: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Record how far the on-screen keyboard covers the window from below, in
/// `UIKit` points; zero once it is gone. Called by the iOS app shell.
pub fn set_keyboard_inset(points: f32) {
    KEYBOARD_INSET.store(
        points.max(0.0).to_bits(),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The covered height in egui points.
fn keyboard_inset(ctx: &egui::Context) -> f32 {
    f32::from_bits(KEYBOARD_INSET.load(std::sync::atomic::Ordering::Relaxed)) / ctx.zoom_factor()
}

/// How far the clock, the camera and the home indicator of a phone or
/// tablet reach into the window, in egui points; zero on a desktop. The
/// interface fills the whole screen and keeps only its controls out of
/// these margins.
fn safe_insets(ctx: &egui::Context) -> egui::Margin {
    /// What the rounded corners need on the side without the camera.
    const CORNER: f32 = 16.0;
    let full = ctx.viewport_rect();
    let safe = ctx.content_rect();
    #[allow(clippy::cast_possible_truncation)]
    let side = |points: f32| points.clamp(0.0, 127.0).ceil() as i8;
    let mut left = safe.left() - full.left();
    let mut right = full.right() - safe.right();
    // iOS reports the camera's inset on both sides of a phone held
    // sideways. Only one side has the camera; the other keeps what its
    // rounded corners need, so the lines do not lose that width for nothing.
    match INTERFACE_ORIENTATION.load(std::sync::atomic::Ordering::Relaxed) {
        LANDSCAPE_LEFT => left = left.min(CORNER),
        LANDSCAPE_RIGHT => right = right.min(CORNER),
        _ => {}
    }
    egui::Margin {
        left: side(left),
        right: side(right),
        top: side(safe.top() - full.top()),
        bottom: side(full.bottom() - safe.bottom()),
    }
}

/// `UIKit`'s interface orientation of the window, as the iOS app shell last
/// reported it; 0 where there is none.
static INTERFACE_ORIENTATION: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
/// `UIInterfaceOrientationLandscapeLeft`: the camera is on the right.
const LANDSCAPE_LEFT: i64 = 4;
/// `UIInterfaceOrientationLandscapeRight`: the camera is on the left.
const LANDSCAPE_RIGHT: i64 = 3;

/// Record the window's interface orientation, `UIKit`'s raw value. Called by
/// the iOS app shell whenever it changes.
pub fn set_interface_orientation(orientation: i64) {
    INTERFACE_ORIENTATION.store(orientation, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the app runs on a phone: on iOS, with a screen whose short side
/// is too small to give the toolbar its full height.
fn is_phone(ctx: &egui::Context) -> bool {
    let screen = ctx.viewport_rect();
    cfg!(target_os = "ios") && screen.width().min(screen.height()) < 500.0
}

/// `frame` with the safe insets of the sides named added to its padding.
fn inset_frame(frame: egui::Frame, ctx: &egui::Context, top: bool, bottom: bool) -> egui::Frame {
    let safe = safe_insets(ctx);
    let mut margin = frame.inner_margin;
    margin.left = margin.left.saturating_add(safe.left);
    margin.right = margin.right.saturating_add(safe.right);
    if top {
        margin.top = margin.top.saturating_add(safe.top);
    }
    // Under an on-screen keyboard there is no home indicator to keep clear.
    if bottom && keyboard_inset(ctx) <= 0.0 {
        margin.bottom = margin.bottom.saturating_add(safe.bottom);
    }
    frame.inner_margin(margin)
}

/// The width of a field that shares its row with one button, such as the
/// daemon field and Find: 260 points where there is room, less on a narrow
/// screen so the button stays beside it.
fn field_width(ui: &egui::Ui) -> f32 {
    let widest = connect_form_width() - 84.0;
    (ui.available_width() - 100.0).clamp(150.0, widest)
}

/// The narrowest form that still reads well: a field and its button, and the
/// framing controls in two columns. A screen narrower than the full form gets
/// this one, at a larger scale, rather than the full one at a smaller.
const NARROW_FORM_WIDTH: f32 = 270.0;

/// The width of the toolbar's filter field, in points.
const FILTER_FIELD_WIDTH: f32 = 130.0;

/// In a wrapping row, start the next row unless `width` points still fit on
/// this one; elsewhere nothing.
///
/// A row wraps before a widget that does not fit, but not before a group of
/// widgets laid out in a `ui.horizontal` of their own: the group is placed in
/// what is left of the row and runs past its end. That widened the whole
/// toolbar beyond the window on an iPad, and everything laid out after the
/// group took the wider row for room it had.
fn keep_together(ui: &mut egui::Ui, width: f32) {
    if ui.available_size_before_wrap().x < width {
        ui.end_row();
    }
}

/// The width of `text` on one line, in the given style.
fn label_width(ui: &egui::Ui, text: &str, style: egui::TextStyle) -> f32 {
    egui::WidgetText::from(text)
        .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, style)
        .size()
        .x
}

/// Below this width the status bar shows only the port and the controls on
/// its right, which otherwise run over the text on its left.
const NARROW_STATUS_WIDTH: f32 = 600.0;

/// Data bits, parity, stop bits and flow control for one configuration: in
/// two pairs of columns, or one pair per row where the form is narrow.
fn framing_controls(ui: &mut egui::Ui, id: &str, config: &mut PortConfig) {
    let narrow = ui.available_width() < 330.0;
    egui::Grid::new(format!("framing_grid_{id}"))
        .num_columns(if narrow { 2 } else { 4 })
        .spacing([14.0, 6.0])
        .show(ui, |ui| {
            ui.label("Data Bits:");
            egui::ComboBox::from_id_salt(format!("framing_db_{id}"))
                .selected_text(config.data_bits.to_string())
                .width(65.0)
                .show_ui(ui, |ui| {
                    for value in DataBits::all() {
                        ui.selectable_value(&mut config.data_bits, value, value.to_string());
                    }
                });
            if narrow {
                ui.end_row();
            }

            ui.label("Parity:");
            egui::ComboBox::from_id_salt(format!("framing_parity_{id}"))
                .selected_text(config.parity.label())
                .width(95.0)
                .show_ui(ui, |ui| {
                    for value in Parity::all() {
                        ui.selectable_value(&mut config.parity, value, value.label());
                    }
                });
            ui.end_row();

            ui.label("Stop Bits:");
            egui::ComboBox::from_id_salt(format!("framing_sb_{id}"))
                .selected_text(config.stop_bits.to_string())
                .width(65.0)
                .show_ui(ui, |ui| {
                    for value in StopBits::all() {
                        ui.selectable_value(&mut config.stop_bits, value, value.to_string());
                    }
                });
            if narrow {
                ui.end_row();
            }

            ui.label("Flow Control:");
            egui::ComboBox::from_id_salt(format!("framing_fc_{id}"))
                .selected_text(config.flow_control.label())
                .width(95.0)
                .show_ui(ui, |ui| {
                    for value in FlowControl::all() {
                        ui.selectable_value(&mut config.flow_control, value, value.label());
                    }
                });
            ui.end_row();
        });
}

// --- Port Configuration & Connection Dialog State ---

/// An answer that arrives from a worker thread, for a dialog that keeps
/// drawing while it waits.
type Pending<T> = Option<std::sync::mpsc::Receiver<Result<T, String>>>;

#[allow(
    clippy::struct_excessive_bools,
    reason = "independent switches of one dialog, not a state machine"
)]
pub struct PortConfigDialogState {
    pub available_ports: Vec<String>,
    scan: Option<Background<std::io::Result<Vec<String>>>>,
    scan_at: Option<std::time::Instant>,
    scan_error: Option<String>,
    arrivals: Vec<String>,
    removed: Option<String>,
    pub selected_port: String,
    pub custom_port: String,
    pub use_custom_port: bool,
    /// Line settings the dialog will open the port with.
    pub config: PortConfig,
    pub custom_baud: String,
    pub is_open: bool,
    pub error_message: Option<String>,
    /// The daemon the window was started for: `--socket`, `--config` and,
    /// with `--remote`, the machine it named.
    pub default_target: crate::standalone::DaemonTarget,
    /// SSH destination of another machine's daemon. Empty means this machine.
    pub remote_input: String,
    /// The destination last taken from a discovered daemon. As long as the
    /// field still holds it, the connection refuses a host key `ssh` does not
    /// already know, because an announcement is a claim anyone can make.
    discovered_destination: Option<String>,
    /// Daemons the last search found.
    pub found: Vec<crate::discovery::Found>,
    /// A search running off the interface thread.
    search: Pending<Vec<crate::discovery::Found>>,
    /// A port listing of another machine running off the interface thread,
    /// with the ports open in windows when it started.
    listing: Pending<Vec<String>>,
    listing_active: Vec<String>,
    /// What the last search or listing said, and whether it is a failure.
    daemon_note: Option<(String, bool)>,
    /// `ssh host` of the machine the port list belongs to, `None` for this one.
    listed_label: Option<String>,
    /// The pairing code typed for a daemon that does not know this machine.
    pub pair_code: String,
    /// A pairing by code running off the interface thread.
    pairing: Pending<String>,
    /// A pairing just succeeded: list the daemon's ports again.
    paired: bool,
    /// The chosen daemon turned this device away as unknown: the host key it
    /// presented, kept while the code is typed and after a wrong one.
    pair_offer: Option<String>,
    /// Why the last pairing by code failed.
    pair_error: Option<String>,
}

impl PortConfigDialogState {
    #[must_use]
    pub fn new() -> Self {
        Self::for_target(crate::standalone::DaemonTarget::default())
    }

    /// The dialog for a window started for `target`.
    #[must_use]
    pub fn for_target(target: crate::standalone::DaemonTarget) -> Self {
        let remote_input = target
            .remote
            .as_ref()
            .map_or_else(String::new, crate::remote::RemoteTarget::spec);
        let mut state = Self {
            available_ports: Vec::new(),
            scan: None,
            scan_at: None,
            scan_error: None,
            arrivals: Vec::new(),
            removed: None,
            selected_port: String::new(),
            custom_port: String::new(),
            use_custom_port: false,
            config: PortConfig::default(),
            custom_baud: DEFAULT_BAUD.to_string(),
            is_open: false,
            error_message: None,
            default_target: target,
            remote_input,
            discovered_destination: None,
            found: Vec::new(),
            search: None,
            listing: None,
            listing_active: Vec::new(),
            daemon_note: None,
            listed_label: None,
            pair_code: String::new(),
            pairing: None,
            paired: false,
            pair_offer: None,
            pair_error: None,
        };
        state.rescan(&[]);
        if !has_local_ports() && state.remote_input.trim().is_empty() {
            state.start_search();
        }
        state
    }

    /// The daemon a port opened now would belong to.
    ///
    /// # Errors
    /// Returns the reason the typed destination cannot be used.
    pub fn target(&self) -> Result<crate::standalone::DaemonTarget, String> {
        let input = self.remote_input.trim();
        let here = self.default_target.clone().with_remote(None);
        if input.is_empty() {
            return Ok(here);
        }
        if let Some(remote) = &self.default_target.remote
            && remote.spec() == input
        {
            return Ok(self.default_target.clone());
        }
        let program = std::env::var(crate::remote::ENV_REMOTE_PROGRAM).ok();
        let mut remote = crate::remote::RemoteTarget::parse(input, program)?;
        if self.discovered_destination.as_deref() == Some(input) {
            remote = remote.with_strict_host_keys();
        }
        Ok(here.with_remote(Some(remote)))
    }

    /// `ssh host` for the machine the dialog is pointed at, `None` for this one.
    #[must_use]
    pub fn remote_label(&self) -> Option<String> {
        self.target().ok().and_then(|target| target.remote_label())
    }

    /// Refresh the list of offered ports.
    ///
    /// Keep a still valid selection, but never choose a replacement automatically.
    ///
    /// The ports of another machine come from its daemon, over SSH, which can
    /// take a second or fail, so that question runs off the interface thread
    /// and its answer is taken up by [`Self::poll_jobs`].
    pub fn rescan(&mut self, active_ports: &[String]) {
        self.listed_label = self.remote_label();
        if self.listed_label.is_some() || !self.remote_input.trim().is_empty() {
            self.scan = None;
            self.scan_at = None;
            self.scan_error = None;
            self.arrivals.clear();
            self.removed = None;
        }
        match self.target() {
            Ok(target) if target.remote.is_some() => {
                self.available_ports.clear();
                self.listing_active = active_ports.to_vec();
                self.listing = Some(list_remote_ports(target));
                self.daemon_note = Some(("Asking the daemon for its ports…".to_string(), false));
                return;
            }
            Ok(_) => {
                self.listing = None;
                self.daemon_note = None;
            }
            Err(e) => {
                self.available_ports.clear();
                self.listing = None;
                self.daemon_note = Some((e, true));
                return;
            }
        }
        // A device without serial ports of its own still has the demo, which
        // the daemon in the app itself serves.
        if has_local_ports() {
            if self.available_ports.is_empty() {
                self.available_ports.push(crate::demo::DEMO_PORT.to_owned());
            }
            if self.scan.is_none() {
                self.scan = Some(Background::spawn(crate::port_manager::scan_ports));
            }
        } else {
            self.available_ports = vec![crate::demo::DEMO_PORT.to_owned()];
            self.retain_selection(active_ports);
        }
    }

    fn poll_devices(&mut self, ui: &egui::Ui, active: &[String]) {
        use std::time::{Duration, Instant};
        if !has_local_ports() || !self.remote_input.trim().is_empty() || self.listed_label.is_some()
        {
            return;
        }
        if let Some(result) = self.scan.as_ref().and_then(Background::poll) {
            self.scan = None;
            match result.and_then(|ports| ports.map_err(|e| e.to_string())) {
                Ok(ports) => {
                    self.scan_error = None;
                    self.update_devices(ports, active);
                }
                Err(reason) => self.scan_error = Some(reason),
            }
            self.scan_at = Some(Instant::now());
        }
        if self.scan.is_none()
            && self
                .scan_at
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            self.rescan(active);
        }
        ui.ctx()
            .request_repaint_after(Duration::from_millis(if self.scan.is_some() {
                100
            } else {
                500
            }));
    }

    fn update_devices(&mut self, ports: Vec<String>, active: &[String]) {
        self.arrivals.retain(|p| ports.contains(p));
        if self.scan_at.is_some() {
            self.arrivals.extend(
                ports
                    .iter()
                    .filter(|p| {
                        !self.available_ports.contains(p)
                            && !p.to_ascii_lowercase().contains("bluetooth")
                    })
                    .cloned(),
            );
        }
        self.available_ports = crate::demo::with_demo(ports);
        if !self.selected_port.is_empty() && !self.available_ports.contains(&self.selected_port) {
            self.removed = Some(std::mem::take(&mut self.selected_port));
        }
        self.retain_selection(active);
    }

    // Never silently switch a hardware target. A system Bluetooth endpoint
    // and the simulator are both valid choices only after an explicit click.
    fn retain_selection(&mut self, active: &[String]) {
        if !self.available_ports.contains(&self.selected_port)
            || is_active(active, &self.selected_port)
        {
            self.selected_port.clear();
        }
    }

    fn device_hint(&mut self, ui: &mut egui::Ui, active: &[String]) {
        if !self.remote_input.trim().is_empty() || self.use_custom_port {
            return;
        }
        if let Some(err) = &self.scan_error {
            ui.label(format!(
                "Cannot list ports. Check device permissions and refresh. {err}"
            ));
        } else if let Some(port) = &self.removed {
            ui.label(format!("{port} was unplugged. Select a port to continue."));
        } else if self.scan_at.is_none() {
            ui.label("Looking for serial devices…");
        } else if self.arrivals.is_empty() && self.selected_port.is_empty() {
            ui.label("Plug in a board to see its port here.");
        }
        for port in &self.arrivals {
            if self.selected_port != *port
                && !is_active(active, port)
                && ui.link(format!("Use new port · {port}")).clicked()
            {
                self.selected_port.clone_from(port);
                self.error_message = None;
                self.removed = None;
            }
        }
    }

    /// Start looking for daemons that announce themselves.
    pub fn start_search(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::discovery::browse(
                crate::discovery::DEFAULT_BROWSE_WINDOW,
            ));
        });
        self.search = Some(rx);
        self.daemon_note = Some(("Looking for daemons on this network…".to_string(), false));
    }

    /// Take up whatever a search or a port listing has answered.
    ///
    /// Returns whether one is still running, so the caller keeps redrawing
    /// until it has an answer to show.
    pub fn poll_jobs(&mut self) -> bool {
        if let Some(rx) = &self.search {
            match rx.try_recv() {
                Ok(Ok(found)) => {
                    self.daemon_note = Some(if found.is_empty() {
                        (
                            "No devserial daemon found on this network. A computer appears \
                             here once its daemon has advertise = true under [discovery]. \
                             Any other one can be entered above, for example as user@host."
                                .to_string(),
                            false,
                        )
                    } else {
                        (format!("{} found.", found.len()), false)
                    });
                    self.found = found;
                    self.search = None;
                }
                Ok(Err(e)) => {
                    self.daemon_note = Some((e, true));
                    self.search = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.search = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.listing {
            match rx.try_recv() {
                Ok(Ok(ports)) => {
                    self.available_ports = ports;
                    let active = std::mem::take(&mut self.listing_active);
                    self.retain_selection(&active);
                    self.daemon_note = None;
                    self.listing = None;
                }
                Ok(Err(e)) => {
                    self.daemon_note = Some((self.explain_failure(&e), true));
                    self.listing = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.listing = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.pairing {
            match rx.try_recv() {
                Ok(Ok(host)) => {
                    self.daemon_note = Some((format!("Paired (host key {host})."), false));
                    self.pair_code.clear();
                    self.pair_offer = None;
                    self.pair_error = None;
                    self.pairing = None;
                    self.paired = true;
                }
                Ok(Err(e)) => {
                    self.pair_error = Some(e);
                    self.pairing = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.pairing = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        self.search.is_some() || self.listing.is_some() || self.pairing.is_some()
    }

    /// Whether the chosen daemon has its own SSH server and turned this
    /// machine away because the two do not know each other yet.
    #[cfg(feature = "ssh")]
    fn needs_pairing(&self) -> bool {
        let builtin = self
            .target()
            .ok()
            .and_then(|target| target.remote)
            .is_some_and(|remote| remote.is_builtin() && remote.pairing().is_none());
        builtin
            && self.daemon_note.as_ref().is_some_and(|(note, failed)| {
                *failed
                    && (note.contains("not known yet")
                        || note.contains("allows none of this machine's keys"))
            })
    }

    /// Start pairing with the chosen daemon by the typed code.
    #[cfg(feature = "ssh")]
    fn start_pairing(&mut self) {
        let Some(target) = self.target().ok().and_then(|target| target.remote) else {
            return;
        };
        let code = self.pair_code.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let answer = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("cannot start the runtime: {e}"))
                .and_then(|runtime| {
                    runtime.block_on(crate::ssh::client::pair_by_code(
                        &target,
                        &code,
                        &crate::ssh::client::ClientOptions::for_user(),
                    ))
                });
            let _ = tx.send(answer);
        });
        self.pairing = Some(rx);
    }

    /// The row that pairs this machine with a daemon by its code.
    #[cfg(feature = "ssh")]
    fn render_pairing(&mut self, ui: &mut egui::Ui) {
        if self.pair_offer.is_none() && self.needs_pairing() {
            let note = self
                .daemon_note
                .as_ref()
                .map_or("", |(note, _)| note.as_str());
            let host = note
                .split_once("(host key ")
                .and_then(|(_, rest)| rest.split_once(')'))
                .map_or_else(String::new, |(key, _)| key.to_string());
            self.pair_offer = Some(host);
            self.daemon_note = None;
        }
        let Some(host) = self.pair_offer.clone() else {
            return;
        };
        ui.add_space(6.0);
        egui::Frame::group(ui.style())
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.label(egui::RichText::new("Pair with this daemon").strong());
                ui.add_space(2.0);
                ui.label(
                    "It does not know this device yet. On its machine, run \
                     devserial remote code and type the six digits it shows.",
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.pair_code)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(120.0)
                            .hint_text("123 456"),
                    );
                    let ready = self.pairing.is_none()
                        && crate::ssh::pake::normalize(&self.pair_code).is_some();
                    let entered =
                        response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let label = if self.pairing.is_some() {
                        "Pairing…"
                    } else {
                        "Pair"
                    };
                    if ui.add_enabled(ready, egui::Button::new(label)).clicked()
                        || (ready && entered)
                    {
                        self.pair_error = None;
                        self.start_pairing();
                    }
                    if self.pairing.is_some() {
                        ui.add(egui::Spinner::new());
                    }
                });
                if let Some(error) = &self.pair_error {
                    ui.add_space(4.0);
                    ui.colored_label(egui::Color32::from_rgb(255, 90, 90), error);
                }
                if !host.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(format!("Host key {host}"))
                            .weak()
                            .small(),
                    )
                    .on_hover_text(
                        "The code is never sent: both sides prove they know it, which also \
                             proves this host key belongs to that machine.",
                    );
                }
            });
    }

    /// A failure to reach another machine, with what to do about the one
    /// cause this window brings about itself.
    #[must_use]
    pub fn explain_failure(&self, error: &str) -> String {
        // A devserial:// target explains its own host key failures; this is
        // about the machine's ssh.
        let strict = self
            .target()
            .ok()
            .and_then(|target| target.remote)
            .is_some_and(|remote| !remote.is_builtin() && self.discovered_destination.is_some());
        if strict && error.to_ascii_lowercase().contains("host key") {
            format!(
                "{error}\n\nA daemon found on the network is only reached if ssh already knows \
                 that machine's host key. Connect once with `ssh {}` in a terminal, check the \
                 key and accept it, then try again.",
                self.remote_input.trim()
            )
        } else {
            error.to_string()
        }
    }

    /// Point the dialog at a daemon and list its ports.
    fn choose_daemon(&mut self, destination: String, discovered: bool, active_ports: &[String]) {
        self.discovered_destination = discovered.then(|| destination.clone());
        self.remote_input = destination;
        self.selected_port.clear();
        self.custom_port.clear();
        self.available_ports.clear();
        self.error_message = None;
        self.pair_offer = None;
        self.pair_error = None;
        self.pair_code.clear();
        self.rescan(active_ports);
    }

    /// Which daemon the port comes from: this machine, one typed by hand, or
    /// one that announced itself.
    fn render_daemon_picker(&mut self, ui: &mut egui::Ui, active_ports: &[String]) {
        if self.poll_jobs() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(150));
        }

        let heading = ui.label(
            egui::RichText::new(if has_local_ports() {
                "SSH destination"
            } else {
                "Or connect to a devserial daemon:"
            })
            .strong(),
        );
        ui.horizontal(|ui| {
            let response = ui
                .add(
                    egui::TextEdit::singleline(&mut self.remote_input)
                        .desired_width(field_width(ui))
                        .hint_text(if has_local_ports() {
                            "this machine, or user@host over SSH"
                        } else {
                            "user@host over SSH, or Find"
                        }),
                )
                .on_hover_text(
                    "Empty for the daemon on this machine. Otherwise an SSH destination: host, \
                     user@host or ssh://user@host:port, as with --remote. A daemon with its own \
                     SSH server is devserial://host; pair once with the code from `devserial \
                     remote code` there, or paste the link from `devserial remote invite`.",
                )
                // Named by the heading above it, so a screen reader says what
                // the field is for rather than reading out the whole tooltip.
                .labelled_by(heading.id);
            response.context_menu(|ui| {
                text_edit_context_menu(ui, &mut self.remote_input);
            });
            // A destination typed by hand is taken up when the field is left,
            // and only if it names another daemon than the list shows.
            if response.lost_focus()
                && (self.remote_label() != self.listed_label || self.target().is_err())
            {
                let typed = self.remote_input.trim().to_string();
                let discovered = self.discovered_destination.as_deref() == Some(typed.as_str());
                self.choose_daemon(typed, discovered, active_ports);
            }
            let find = ui
                .add_enabled(self.search.is_none(), egui::Button::new("🔍 Find"))
                .on_hover_text(
                    "Look for daemons that announce themselves on this network over mDNS",
                );
            speak_plainly(&find, egui::Role::Button, "Find");
            if find.clicked() {
                self.start_search();
            }
        });

        let here = self.remote_input.trim().is_empty();
        let mut chosen = None;
        ui.horizontal_wrapped(|ui| {
            // A device without ports of its own has no daemon of its own to
            // choose: the demo it runs inside the app is offered above the
            // picker instead, where it cannot pass for one more machine.
            if has_local_ports()
                && ui
                    .selectable_label(here, "This machine")
                    .on_hover_text("The daemon on this machine")
                    .clicked()
                && !here
            {
                chosen = Some((String::new(), false));
            }
            for found in &self.found {
                let destination = found.destination();
                let selected = self.remote_input.trim() == destination;
                if ui
                    .selectable_label(selected, &found.name)
                    .on_hover_text(format!(
                        "--remote {destination}\ndevserial {}",
                        found.version
                    ))
                    .clicked()
                    && !selected
                {
                    chosen = Some((destination, true));
                }
            }
        });
        if let Some((destination, discovered)) = chosen {
            self.choose_daemon(destination, discovered, active_ports);
        }

        #[cfg(feature = "ssh")]
        self.render_pairing(ui);
        if std::mem::take(&mut self.paired) {
            self.rescan(active_ports);
        }

        if let Some((note, failed)) = &self.daemon_note {
            let color = if *failed {
                egui::Color32::from_rgb(255, 90, 90)
            } else {
                egui::Color32::from_rgb(170, 170, 180)
            };
            let size = if has_local_ports() {
                11.5
            } else {
                11.5 * TOUCH_FORM_SCALE
            };
            ui.add(egui::Label::new(egui::RichText::new(note).color(color).size(size)).wrap());
        }
    }

    /// The way into the demo on a device without ports of its own: a button
    /// across the form and a line on what it opens.
    ///
    /// Returns whether it was pressed, with the dialog already pointed at the
    /// demo port of the daemon inside the app.
    fn render_demo_entry(&mut self, ui: &mut egui::Ui, active_ports: &[String]) -> bool {
        const LABEL: &str = "\u{25b6}  Try the demo";
        let label = egui::RichText::new(LABEL)
            .strong()
            .color(egui::Color32::WHITE);
        let button = ui.add_sized(
            [ui.available_width(), 44.0],
            egui::Button::new(label).fill(egui::Color32::from_rgb(10, 132, 255)),
        );
        speak_plainly(&button, egui::Role::Button, LABEL);
        let pressed = button.clicked();
        ui.add_space(4.0);
        ui.label(egui::RichText::new(crate::demo::DEMO_SUMMARY).weak());
        if !pressed {
            return false;
        }
        if !self.remote_input.trim().is_empty() {
            self.choose_daemon(String::new(), false, active_ports);
        }
        self.use_custom_port = false;
        self.selected_port = crate::demo::DEMO_PORT.to_string();
        true
    }

    #[must_use]
    pub fn effective_port(&self) -> String {
        if self.use_custom_port
            || (!self.remote_input.is_empty()
                && self.available_ports.is_empty()
                && self.daemon_note.is_none())
        {
            self.custom_port.trim().to_string()
        } else {
            self.selected_port.clone()
        }
    }

    /// Baud rate the dialog will use, preferring a non-empty custom entry.
    #[must_use]
    pub fn effective_baud(&self) -> u32 {
        self.custom_baud
            .trim()
            .parse()
            .ok()
            .filter(|value| *value > 0)
            .unwrap_or(self.config.baudrate)
    }

    /// Full configuration the dialog will open the port with.
    #[must_use]
    pub fn effective_config(&self) -> PortConfig {
        PortConfig {
            baudrate: self.effective_baud(),
            ..self.config.clone()
        }
    }

    #[allow(clippy::too_many_lines)]
    pub fn render_form(
        &mut self,
        ui: &mut egui::Ui,
        active_ports: &[String],
        cancellable: bool,
    ) -> Option<bool> {
        // A form is read left to right. One caller wraps this in
        // `vertical_centered`, and that Align::Center reaches in here: a lone
        // label would be centred while `ui.horizontal` and the grid claim the
        // full width and start at the left, so every heading floated above its
        // own controls. Stating the layout here makes the form look the same
        // whatever the caller does with it.
        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
            self.form_body(ui, active_ports, cancellable)
        })
        .inner
    }

    #[allow(clippy::too_many_lines)]
    fn form_body(
        &mut self,
        ui: &mut egui::Ui,
        active_ports: &[String],
        cancellable: bool,
    ) -> Option<bool> {
        ui.add_space(4.0);
        if !has_local_ports() {
            touch_form_style(ui);
            // The demo comes first on a device without ports of its own: it
            // is the one thing that works there without another machine, and
            // the only way into the app for someone who has none, App Review
            // among them. One tap opens it; it has no line settings to choose.
            if self.render_demo_entry(ui, active_ports) {
                return Some(true);
            }
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(8.0);
        }

        if has_local_ports() {
            let active = !self.remote_input.is_empty()
                || self.pair_offer.is_some()
                || self.listing.is_some();
            egui::CollapsingHeader::new("Connect to another computer")
                .open(active.then_some(true))
                .show(ui, |ui| self.render_daemon_picker(ui, active_ports));
        } else {
            self.render_daemon_picker(ui, active_ports);
        }
        ui.add_space(8.0);

        // Without ports of its own and without a daemon chosen, there is
        // nothing to configure yet: say why instead of showing a form that
        // cannot be used. While a daemon waits for its code, the form waits.
        let no_daemon = !has_local_ports() && self.remote_input.trim().is_empty();
        if no_daemon || self.pair_offer.is_some() {
            if no_daemon {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(NO_LOCAL_PORTS).weak());
            }
            if cancellable {
                ui.add_space(8.0);
                let mut cancelled = false;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    cancelled = ui.button("Cancel").clicked();
                });
                if cancelled {
                    return Some(false);
                }
            }
            return None;
        }
        ui.separator();
        ui.add_space(8.0);

        self.poll_devices(ui, active_ports);
        // Port selection
        let port_label = ui.label(egui::RichText::new("Serial port").strong());
        {
            ui.horizontal(|ui| {
                if self.listing.is_some() {
                    ui.add(egui::Spinner::new());
                    ui.label("Listing the ports of the other machine…");
                } else if (self.available_ports.is_empty() && !self.remote_input.is_empty())
                    || self.use_custom_port
                {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.custom_port)
                            .desired_width(
                                field_width(ui).min((ui.available_width() - 90.0).max(80.0)),
                            )
                            .hint_text(if has_local_ports() {
                                "/dev/cu.usbmodem... or COM3"
                            } else {
                                "/dev/ttyUSB0 or COM3 on the daemon's machine"
                            }),
                    );
                    let resp = resp.labelled_by(port_label.id);
                    resp.context_menu(|ui| {
                        text_edit_context_menu(ui, &mut self.custom_port);
                    });
                } else {
                    let selected_is_open = is_active(active_ports, &self.selected_port);
                    let display_title = if self.selected_port.is_empty() {
                        "Select Port...".to_string()
                    } else if selected_is_open {
                        format!("{} (Already Open)", port_choice_label(&self.selected_port))
                    } else {
                        port_choice_label(&self.selected_port)
                    };

                    egui::ComboBox::from_id_salt("port_selection_combo")
                        .selected_text(display_title)
                        .width(field_width(ui).min((ui.available_width() - 90.0).max(80.0)))
                        .show_ui(ui, |ui| {
                            for (index, p) in self.available_ports.iter().enumerate() {
                                let is_open = is_active(active_ports, p);
                                // The demo is not one more device: a line sets
                                // it apart from the hardware above it.
                                if index > 0 && crate::demo::is_demo(p) {
                                    ui.separator();
                                }
                                let label = if is_open {
                                    format!("{} (Already Open)", port_choice_label(p))
                                } else {
                                    port_choice_label(p)
                                };
                                if is_open {
                                    ui.add_enabled_ui(false, |ui| {
                                        ui.selectable_value(
                                            &mut self.selected_port,
                                            p.clone(),
                                            label,
                                        );
                                    });
                                } else {
                                    let label = if self.arrivals.contains(p) {
                                        format!("New · {label}")
                                    } else if p.to_ascii_lowercase().contains("bluetooth") {
                                        format!("Bluetooth · {label}")
                                    } else {
                                        label
                                    };
                                    if ui
                                        .selectable_value(&mut self.selected_port, p.clone(), label)
                                        .clicked()
                                    {
                                        self.removed = None;
                                        self.error_message = None;
                                    }
                                }
                            }
                        })
                        .response
                        .labelled_by(port_label.id);
                }

                if ui
                    .button("Refresh")
                    .on_hover_text("Rescan available serial ports")
                    .clicked()
                {
                    self.rescan(active_ports);
                }
            });
            ui.add_space(2.0);
            self.device_hint(ui, active_ports);
            ui.checkbox(&mut self.use_custom_port, "Enter a device path")
                .on_hover_text("Type a path instead of picking a detected port");
        }

        // With a few devices attached the demo sits at the end of a list that
        // has to be scrolled, so it is also offered here, where it opens at
        // once. A touch device has its own button above the form.
        let offers_demo = has_local_ports()
            && self.listing.is_none()
            && self.remote_input.trim().is_empty()
            && !crate::demo::is_demo(&self.effective_port())
            && self.available_ports.iter().any(|p| crate::demo::is_demo(p));
        if offers_demo {
            ui.add_space(2.0);
            let text = "\u{25b6} Try the demo board";
            let link = ui.link(text).on_hover_text(crate::demo::DEMO_SUMMARY);
            speak_plainly(&link, egui::Role::Link, text);
            if link.clicked() {
                self.use_custom_port = false;
                self.selected_port = crate::demo::DEMO_PORT.to_string();
                return Some(true);
            }
        }

        let eff_port = self.effective_port();
        let is_already_open = is_active(active_ports, &eff_port);
        let demo = crate::demo::is_demo(&eff_port);

        if demo && self.listing.is_none() {
            ui.add_space(4.0);
            ui.label(egui::RichText::new(crate::demo::DEMO_SUMMARY).weak());
        }

        if is_already_open {
            ui.add_space(4.0);
            ui.colored_label(
                egui::Color32::from_rgb(255, 180, 60),
                format!("ℹ '{eff_port}' is already active in an open window."),
            );
        }

        // The simulated board has no line to set, so the demo is opened
        // without asking for settings it would ignore.
        if !demo {
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            ui.label(egui::RichText::new("Baud rate").strong());
            baud_controls(
                ui,
                "connect_dialog",
                &mut self.config.baudrate,
                &mut self.custom_baud,
            );

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            egui::CollapsingHeader::new("Data bits, parity and flow control").show(ui, |ui| {
                framing_controls(ui, "connect_dialog", &mut self.config);
            });
        }

        if let Some(ref err) = self.error_message {
            ui.add_space(8.0);
            ui.strong(connection_advice(err));
            ui.collapsing("Technical details", |ui| {
                ui.label(err);
            });
        }

        let has_port = !eff_port.is_empty()
            && !is_already_open
            && self.listing.is_none()
            && self.listed_label == self.remote_label()
            && (demo || self.use_custom_port || self.scan_error.is_none());
        let (primary, tooltip) = if demo {
            (
                "\u{25b6} Open Demo",
                "Start the simulated board and watch it boot",
            )
        } else {
            (
                "Open port",
                "Open connection to serial port and start live monitoring",
            )
        };
        if demo {
            ui.add_space(8.0);
        }
        match MacosDialogButtons::new(primary)
            .with_cancel(if cancellable { "Cancel" } else { "" })
            .with_enabled(has_port)
            .with_tooltip(tooltip)
            .show(ui)
        {
            DialogAction::Primary => Some(true),
            DialogAction::Cancel => Some(false),
            DialogAction::None => None,
        }
    }
}

impl Default for PortConfigDialogState {
    fn default() -> Self {
        Self::new()
    }
}

// --- Multi-Monitor App State ---

#[allow(clippy::struct_excessive_bools)]
pub struct PortMonitorState {
    pub port_name: String,
    pub port_info: String,
    pub storage: crate::storage::SqliteStorage,
    lines: VecDeque<DisplayLine>,
    filtered_indices: Vec<usize>,
    auto_follow: bool,
    paused: bool,
    input: String,
    filter: String,
    filter_active: bool,
    line_ending: LineEnding,
    show_timestamps: bool,
    hex_view: bool,
    /// Interpret terminal control codes (cursor moves, screen clears,
    /// backspace) instead of showing them as received.
    control_codes: bool,
    /// The filter field takes the cursor in the next frame (Cmd+F).
    focus_filter: bool,
    /// The send field takes the cursor in the next frame (Cmd+L).
    focus_input: bool,
    /// The searchable send history, while it is open.
    history_popup: Option<HistoryPopup>,
    /// Where the send field was drawn, to anchor the history above it.
    input_rect: Option<egui::Rect>,
    /// Where the button of the history was drawn: a click there toggles
    /// the list and does not count as a click outside it.
    history_button_rect: Option<egui::Rect>,
    dtr_state: SignalLine,
    rts_state: SignalLine,
    last_id: i64,
    history: Vec<String>,
    history_idx: Option<usize>,
    history_draft: String,
    connected: bool,
    interruption: Interruption,
    pub writer: Option<Arc<std::sync::Mutex<Box<dyn std::io::Write + Send>>>>,
    pub reconfigure: Option<ReconfigureFn>,
    /// Carries out Break, DTR, RTS and macros through the session.
    ///
    /// Without it those four went through `send_event`, which refuses as soon
    /// as the window holds the port itself. Every one of them therefore did
    /// nothing at all in `devserial gui`.
    pub action: Option<crate::standalone::DirectActionFn>,
    /// Sends or receives a file through the session.
    ///
    /// The dialog had no way to the daemon at all: its two buttons went
    /// through `send_event`, which refuses in a window that holds a session,
    /// so in `devserial gui` they only ever showed "no action path".
    pub transfer: Option<crate::standalone::TransferFn>,
    /// The answer of a transfer that is under way.
    transfer_running: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    show_transfer_dialog: bool,
    transfer_path: String,
    transfer_proto: crate::modem::FileTransferProtocol,
    transfer_status: Option<String>,
    show_about_dialog: bool,
    /// Whether the HTTP interface window is open.
    #[cfg(feature = "rest")]
    show_rest_dialog: bool,
    /// Shows and changes the HTTP interface through the daemon.
    #[cfg(feature = "rest")]
    pub rest: Option<crate::standalone::RestControlFn>,
    /// What the daemon last said about the HTTP interface.
    #[cfg(feature = "rest")]
    rest_state: Option<crate::protocol::RestState>,
    /// Result of the one REST request currently running off the UI thread.
    #[cfg(feature = "rest")]
    rest_sync_receiver: Option<RestWorkerReceiver>,
    /// What the worker currently running on behalf of this monitor is doing.
    #[cfg(feature = "rest")]
    rest_sync_operation: Option<RestOperation>,
    /// Invalidates an older status reply when the user starts or stops REST.
    #[cfg(feature = "rest")]
    rest_sync_generation: u64,
    /// Next time a periodic REST status request may start.
    #[cfg(feature = "rest")]
    rest_next_sync: std::time::Instant,
    /// Most recent status query error, separate from port settings feedback.
    #[cfg(feature = "rest")]
    rest_error: Option<String>,
    /// Port validation and Start/Stop errors shown inside the REST API dialog.
    #[cfg(feature = "rest")]
    rest_dialog_error: Option<String>,
    /// The address typed into the window, before it is applied.
    #[cfg(feature = "rest")]
    rest_bind: String,
    /// The port typed into the window, before it is applied.
    #[cfg(feature = "rest")]
    rest_port: String,
    /// A token typed for the next start. Never filled from the daemon, which
    /// does not hand its token out, and cleared once a start succeeds or the
    /// dialog closes, so it is held no longer than it is needed.
    #[cfg(feature = "rest")]
    rest_token: String,
    /// Keeps periodic status updates from replacing an address or port being
    /// edited.
    #[cfg(feature = "rest")]
    rest_fields_edited: bool,
    pub show_settings_dialog: bool,
    /// Shows and changes the daemon's lifecycle, and stops it (#114).
    pub daemon: Option<crate::standalone::DaemonControlFn>,
    /// Looks at the capture of this port and empties it.
    pub capture: Option<crate::standalone::CaptureControlFn>,
    /// The question before the capture is emptied, while it is open.
    clear_capture: Option<ClearCaptureQuestion>,
    /// The question before the lines on one side of a line are deleted.
    delete_lines: Option<DeleteLinesQuestion>,
    /// A clear or delete the daemon is carrying out, off the frame thread.
    capture_job: Option<CaptureJob>,
    /// Daemon calls of this window that are on their way.
    jobs: WindowJobs,
    /// What quitting does to the daemon, as configured when the window opened.
    pub on_quit: crate::config::OnQuit,
    /// Where a setting saved from this window is written.
    pub config_file: Option<std::path::PathBuf>,
    /// Set when the daemon is another build than this window (#115).
    pub build_warning: Option<String>,
    /// `ssh host` when the port belongs to the daemon of another machine.
    pub remote: Option<String>,
    show_daemon_dialog: bool,
    daemon_view: Option<crate::standalone::DaemonView>,
    daemon_idle: String,
    daemon_status: Option<(String, bool)>,
    /// Live line settings; the single place this window keeps them.
    pub config: PortConfig,
    pub settings_custom_baud: String,
    pub settings_status: Option<(String, bool)>,
    show_export_dialog: bool,
    export_path: String,
    export_format: ExportFormat,
    export_scope: ExportScope,
    export_start_line: String,
    export_end_line: String,
    export_status: Option<(String, bool)>,
    pub is_open: bool,
    pub open_port_dialog_requested: bool,
    pub is_selecting_in_buffer: bool,
    pub toggle_connect: Option<crate::standalone::ToggleConnectFn>,
    /// Keeps the session runtime and reader alive for as long as this window
    /// exists. Dropping it shuts both down in order.
    ///
    /// The firmware dialog also borrows its runtime to run espflash while the
    /// port is released, so this is read as well as held.
    keepalive: Option<Arc<crate::standalone::SessionKeepalive>>,
    #[cfg(feature = "esp")]
    flash: FlashDialog,
    /// Show the terminal the daemon keeps instead of the lines.
    terminal_view: bool,
    /// On a phone, whether the toolbar is unfolded; folded it is one row.
    toolbar_open: bool,
    /// Whether the terminal had the keyboard focus last frame, so the
    /// window's own shortcuts leave its keys alone.
    terminal_focused: bool,
}

impl PortMonitorState {
    /// What the daemon last reported about the port's connection.
    #[must_use]
    pub fn connection_state(&self) -> Option<crate::reader::ConnectionState> {
        self.keepalive
            .as_ref()
            .and_then(|keepalive| keepalive.connection_state())
    }

    /// What has arrived since the most recent line delimiter, if anything.
    #[must_use]
    pub fn open_prompt(&self) -> Option<String> {
        self.open_line().map(|line| line.payload)
    }

    /// Whether the device's current prompt asks for a password or another
    /// secret, using the same check as the monitor's send field.
    #[must_use]
    pub fn awaits_secret_prompt(&self) -> bool {
        if let Some(prompt) = self.open_prompt() {
            return crate::send_history::asks_for_secret(&prompt);
        }
        // Native clients page the database directly and do not populate the egui buffer.
        let last = self
            .storage
            .last_id()
            .and_then(|id| self.storage.read_lines(id, 1));
        last.map_or(true, |lines| {
            lines
                .last()
                .is_some_and(|line| crate::send_history::asks_for_secret(&line.payload))
        })
    }

    /// What tells this window apart from every other: the port, and the
    /// machine when it is not this one. Two machines can each have a
    /// `/dev/ttyUSB0`, and egui would otherwise give both windows one id.
    #[must_use]
    pub fn view_key(&self) -> String {
        self.remote.as_ref().map_or_else(
            || self.port_name.clone(),
            |remote| format!("{} @ {remote}", self.port_name),
        )
    }

    /// The port as a person reads it: `/dev/ttyUSB0 (ssh bench.local)` for a
    /// port on another machine.
    #[must_use]
    pub fn display_name(&self) -> String {
        let name = crate::demo::shown_name(&self.port_name);
        self.remote
            .as_ref()
            .map_or_else(|| name.to_string(), |remote| format!("{name} ({remote})"))
    }

    /// The line settings as the header shows them: for the demo, which has
    /// no line, what it is instead.
    fn shown_info(&self) -> &str {
        if crate::demo::is_demo(&self.port_name) {
            "simulated"
        } else {
            &self.port_info
        }
    }

    /// Whether this window shows `port` of the daemon `remote` names.
    #[must_use]
    pub fn shows(&self, port: &str, remote: Option<&str>) -> bool {
        self.remote.as_deref() == remote && crate::port_manager::same_device(&self.port_name, port)
    }

    #[must_use]
    pub fn new(
        port_name: String,
        port_info: String,
        storage: crate::storage::SqliteStorage,
        history: Vec<String>,
        writer: Option<Arc<std::sync::Mutex<Box<dyn std::io::Write + Send>>>>,
    ) -> Self {
        Self::new_with_reconfigure(
            port_name, port_info, storage, history, writer, None, None, None, None, None,
        )
    }

    #[must_use]
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub fn new_with_reconfigure(
        port_name: String,
        port_info: String,
        storage: crate::storage::SqliteStorage,
        history: Vec<String>,
        writer: Option<Arc<std::sync::Mutex<Box<dyn std::io::Write + Send>>>>,
        reconfigure: Option<ReconfigureFn>,
        action: Option<crate::standalone::DirectActionFn>,
        initial_config: Option<PortConfig>,
        toggle_connect: Option<crate::standalone::ToggleConnectFn>,
        keepalive: Option<Arc<crate::standalone::SessionKeepalive>>,
    ) -> Self {
        let config = initial_config.unwrap_or_default();

        Self {
            port_name,
            port_info,
            storage,
            lines: VecDeque::new(),
            filtered_indices: Vec::new(),
            auto_follow: true,
            paused: false,
            input: String::new(),
            filter: String::new(),
            filter_active: false,
            line_ending: LineEnding::default(),
            show_timestamps: true,
            hex_view: false,
            control_codes: true,
            focus_filter: false,
            focus_input: false,
            history_popup: None,
            input_rect: None,
            history_button_rect: None,
            dtr_state: SignalLine::Unknown,
            rts_state: SignalLine::Unknown,
            last_id: i64::MAX,
            history,
            history_idx: None,
            history_draft: String::new(),
            connected: true,
            interruption: Interruption::default(),
            writer,
            reconfigure,
            action,
            transfer: None,
            transfer_running: None,
            show_transfer_dialog: false,
            transfer_path: String::new(),
            transfer_proto: crate::modem::FileTransferProtocol::Zmodem,
            transfer_status: None,
            show_about_dialog: false,
            #[cfg(feature = "rest")]
            show_rest_dialog: false,
            #[cfg(feature = "rest")]
            rest: None,
            #[cfg(feature = "rest")]
            rest_state: None,
            #[cfg(feature = "rest")]
            rest_sync_receiver: None,
            #[cfg(feature = "rest")]
            rest_sync_operation: None,
            #[cfg(feature = "rest")]
            rest_sync_generation: 0,
            #[cfg(feature = "rest")]
            rest_next_sync: std::time::Instant::now(),
            #[cfg(feature = "rest")]
            rest_error: None,
            #[cfg(feature = "rest")]
            rest_dialog_error: None,
            #[cfg(feature = "rest")]
            rest_bind: String::new(),
            #[cfg(feature = "rest")]
            rest_port: String::new(),
            #[cfg(feature = "rest")]
            rest_token: String::new(),
            #[cfg(feature = "rest")]
            rest_fields_edited: false,
            show_settings_dialog: false,
            daemon: None,
            capture: None,
            clear_capture: None,
            capture_job: None,
            jobs: WindowJobs::default(),
            delete_lines: None,
            on_quit: crate::config::OnQuit::Ask,
            config_file: None,
            build_warning: None,
            remote: None,
            show_daemon_dialog: false,
            daemon_view: None,
            daemon_idle: String::new(),
            daemon_status: None,
            settings_custom_baud: config.baudrate.to_string(),
            config,
            settings_status: None,
            show_export_dialog: false,
            export_path: String::new(),
            export_format: ExportFormat::Txt,
            export_scope: ExportScope::AllDb,
            export_start_line: "1".to_string(),
            export_end_line: String::new(),
            export_status: None,
            is_open: true,
            open_port_dialog_requested: false,
            is_selecting_in_buffer: false,
            toggle_connect,
            keepalive,
            #[cfg(feature = "esp")]
            flash: FlashDialog::default(),
            terminal_view: false,
            toolbar_open: false,
            terminal_focused: false,
        }
    }

    /// Live line settings of this window.
    #[must_use]
    pub fn current_config(&self) -> PortConfig {
        self.config.clone()
    }

    /// Connect or disconnect the port this window owns.
    ///
    /// Windows that only display a capture database, such as the monitor
    /// subprocess of the MCP server, do not own the port and say so instead of
    /// sending a command nobody handles.
    /// Runtime the session runs on, if this window owns its port.
    #[cfg(feature = "esp")]
    fn session_runtime(&self) -> Option<tokio::runtime::Handle> {
        self.keepalive.as_ref().and_then(|k| k.handle())
    }

    /// Start espflash with the port released, and remember how to get it back.
    ///
    /// espflash opens the port itself, so whoever holds it has to let go
    /// first. Releasing is therefore part of the operation rather than
    /// something the user has to remember, and reconnecting happens whatever
    /// the outcome.
    #[cfg(feature = "esp")]
    fn start_flash_operation(&mut self, ctx: &egui::Context, erase: bool) {
        let Some(runtime) = self.session_runtime() else {
            self.flash.outcome = Some((
                "This window has no session, so it cannot release the port for espflash."
                    .to_string(),
                true,
            ));
            return;
        };
        if let Some(remote) = &self.remote {
            self.flash.outcome = Some((crate::standalone::remote_flash_refusal(remote), true));
            return;
        }

        // A typed path outside the container cannot be read in the sandbox.
        // Say so before espflash does with an error that names nothing.
        if !erase
            && std::iter::once(self.flash.path.as_str())
                .chain([0, 1].map(|i| self.flash.layout[i].as_str()))
                .any(sandbox_denies_read)
        {
            self.flash.outcome = Some((SANDBOX_READ_HINT.to_string(), true));
            return;
        }

        let (path, baud) = match check_flash_request(&self.flash.path, &self.flash.baud, erase) {
            Ok(request) => request,
            Err(message) => {
                self.flash.outcome = Some((message, true));
                return;
            }
        };

        // Release first. A failure here means espflash would have found the
        // port busy, so the operation stops before it starts.
        let config = self.current_config();
        if self.connected
            && let Some(toggle) = self.toggle_connect.clone()
        {
            if let Err(e) = toggle(false, &config) {
                self.flash.outcome = Some((format!("Could not release the port: {e}"), true));
                return;
            }
            self.connected = false;
        }

        let (line_tx, line_rx) = tokio::sync::mpsc::unbounded_channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let port = self.port_name.clone();
        let reset = self.flash.reset;
        let layout = crate::protocol::EspFlashLayout::from_text(&std::array::from_fn(|index| {
            self.flash.layout[index].as_str()
        }));
        let repaint = ctx.clone();
        runtime.spawn(async move {
            let result = if erase {
                crate::esp::erase_flash_with_progress(&port, reset, Some(&line_tx)).await
            } else {
                crate::esp::flash_with_progress(&port, &path, baud, reset, &layout, Some(&line_tx))
                    .await
            };
            let _ = done_tx.send(result);
            repaint.request_repaint();
        });

        self.flash.log.clear();
        self.flash.outcome = None;
        self.flash.erase_armed = false;
        self.flash.running = Some(RunningFlash {
            lines: line_rx,
            result: done_rx,
            what: if erase { "Erase" } else { "Flash" },
        });
    }

    /// Move finished lines into the log and finish the run when it ends.
    #[cfg(feature = "esp")]
    fn poll_flash_operation(&mut self, ctx: &egui::Context) {
        let Some(running) = self.flash.running.as_mut() else {
            return;
        };

        while let Ok(line) = running.lines.try_recv() {
            self.flash.log.push(line.text);
        }
        // A long flash prints thousands of lines. Keeping all of them would
        // grow without bound for no benefit; the tail is what is being read.
        if self.flash.log.len() > MAX_FLASH_LOG_LINES {
            let excess = self.flash.log.len() - MAX_FLASH_LOG_LINES;
            self.flash.log.drain(..excess);
        }

        let outcome = match running.result.try_recv() {
            Ok(result) => result,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
                return;
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                Err("the operation ended without an answer".to_string())
            }
        };

        // Whatever happened, drain what is still queued before finishing, or
        // the last lines of a failure are the ones that never appear.
        while let Ok(line) = running.lines.try_recv() {
            self.flash.log.push(line.text);
        }
        let what = running.what;
        self.flash.running = None;

        self.flash.outcome = Some(match &outcome {
            Ok(_) => (format!("{what} finished."), false),
            Err(e) => (format!("{what} failed: {}", failure_summary(e)), true),
        });
        if let Err(e) = &outcome {
            self.flash.log.push(String::new());
            self.flash.log.push(e.clone());
        }

        // Reconnect in both cases. A window left disconnected after a failed
        // flash looks broken, and the port is free either way.
        let config = self.current_config();
        if let Some(toggle) = self.toggle_connect.clone() {
            match toggle(true, &config) {
                Ok(()) => {
                    self.connected = true;
                    self.forget_signal_lines();
                }
                Err(e) => {
                    self.flash.outcome = Some((
                        format!("{what} done, but the port did not come back: {e}"),
                        true,
                    ));
                }
            }
        }
    }

    #[cfg(feature = "esp")]
    #[allow(clippy::too_many_lines)]
    fn render_flash_dialog(&mut self, ctx: &egui::Context) {
        self.poll_flash_operation(ctx);

        let mut is_open = self.flash.open;
        let busy = self.flash.running.is_some();

        egui::Window::new(format!("Flash Firmware — {}", self.port_name))
            .open(&mut is_open)
            .resizable(false)
            .collapsible(false)
            // Centred, like the connection dialog. egui would otherwise place
            // it in the top left corner, over the toolbar it was opened from.
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(FORM_WIDTH + 120.0)
            .show(ctx, |ui| {
                ui.set_max_width(FORM_WIDTH + 120.0);

                ui.label(
                    "The port is released while espflash runs and reconnected afterwards, \
                     whether it worked or not.",
                );
                ui.add_space(8.0);

                ui.add_enabled_ui(!busy, |ui| {
                    ui.label(egui::RichText::new("Firmware image:").strong());
                    ui.horizontal(|ui| {
                        let browse = if platform::has_path_dialog() {
                            BROWSE_WIDTH
                        } else {
                            0.0
                        };
                        let path_resp = ui.add(
                            egui::TextEdit::singleline(&mut self.flash.path)
                                .desired_width(FORM_WIDTH + 100.0 - browse)
                                .hint_text("/path/to/firmware.elf"),
                        );
                        path_resp.context_menu(|ui| {
                            text_edit_context_menu(ui, &mut self.flash.path);
                        });
                        if let Some(chosen) = browse_button(
                            ui,
                            "Browse…",
                            platform::PathChoice::OpenFile,
                            "Choose the firmware image",
                            "",
                        ) {
                            self.flash.path = chosen;
                        }
                    });

                    ui.add_space(10.0);
                    ui.label(egui::RichText::new("Flashing baud rate:").strong());
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.flash.baud)
                                .desired_width(96.0)
                                .font(egui::TextStyle::Monospace)
                                .hint_text("default"),
                        );
                        ui.label(
                            egui::RichText::new("empty leaves the choice to espflash")
                                .color(egui::Color32::from_rgb(140, 140, 150)),
                        );
                    });

                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new("Layout (empty keeps espflash's choice):").strong(),
                    );
                    for (index, ((label, hint), value)) in crate::protocol::EspFlashLayout::FORM
                        .iter()
                        .zip(self.flash.layout.iter_mut())
                        .enumerate()
                    {
                        // The first two lines are paths to files, the rest
                        // are values.
                        let is_file = index < 2;
                        ui.horizontal(|ui| {
                            ui.label(format!("{label}:"));
                            let browse = if is_file && platform::has_path_dialog() {
                                BROWSE_WIDTH
                            } else {
                                0.0
                            };
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut *value)
                                    .desired_width(FORM_WIDTH - browse)
                                    .font(egui::TextStyle::Monospace)
                                    .hint_text(*hint),
                            );
                            response.context_menu(|ui| text_edit_context_menu(ui, value));
                            if is_file
                                && let Some(chosen) = browse_button(
                                    ui,
                                    "Browse…",
                                    platform::PathChoice::OpenFile,
                                    &format!("Choose the {}", label.to_lowercase()),
                                    "",
                                )
                            {
                                *value = chosen;
                            }
                        });
                    }

                    ui.add_space(10.0);
                    ui.label(egui::RichText::new("Reset before connect:").strong());
                    egui::ComboBox::from_id_salt("esp-reset-before")
                        .selected_text(self.flash.reset.to_string())
                        .show_ui(ui, |ui| {
                            for reset in [
                                crate::protocol::EspResetBefore::Auto,
                                crate::protocol::EspResetBefore::UsbReset,
                                crate::protocol::EspResetBefore::NoReset,
                                crate::protocol::EspResetBefore::NoResetNoSync,
                            ] {
                                ui.selectable_value(
                                    &mut self.flash.reset,
                                    reset,
                                    reset.to_string(),
                                );
                            }
                        });
                });

                if busy || !self.flash.log.is_empty() {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .max_height(180.0)
                        .stick_to_bottom(true)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for line in &self.flash.log {
                                ui.label(egui::RichText::new(line).monospace().size(11.0));
                            }
                        });
                }

                if let Some((message, failed)) = &self.flash.outcome {
                    ui.add_space(6.0);
                    let colour = if *failed {
                        egui::Color32::from_rgb(255, 90, 90)
                    } else {
                        egui::Color32::from_rgb(120, 220, 130)
                    };
                    ui.colored_label(colour, message);
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);

                let row_height = ui.spacing().interact_size.y.max(24.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), row_height),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        let flash_btn = egui::Button::new(
                            egui::RichText::new("Flash").strong().color(if busy {
                                egui::Color32::from_rgb(140, 140, 140)
                            } else {
                                egui::Color32::from_rgb(255, 255, 255)
                            }),
                        )
                        .fill(if busy {
                            ui.visuals().widgets.inactive.bg_fill
                        } else {
                            egui::Color32::from_rgb(0, 122, 255)
                        })
                        .min_size(egui::vec2(84.0, 24.0));
                        if ui.add_enabled(!busy, flash_btn).clicked() {
                            self.start_flash_operation(ctx, false);
                        }

                        ui.add_space(8.0);

                        // Erasing destroys everything on the chip, so it takes
                        // two presses and says so in between.
                        let erase_label = if self.flash.erase_armed {
                            "Erase everything?"
                        } else {
                            "Erase flash"
                        };
                        let erase = egui::Button::new(egui::RichText::new(erase_label).color(
                            if self.flash.erase_armed {
                                egui::Color32::from_rgb(255, 120, 120)
                            } else {
                                ui.visuals().text_color()
                            },
                        ))
                        .min_size(egui::vec2(72.0, 24.0));
                        if ui.add_enabled(!busy, erase).clicked() {
                            if self.flash.erase_armed {
                                self.start_flash_operation(ctx, true);
                            } else {
                                self.flash.erase_armed = true;
                            }
                        }

                        if busy {
                            ui.add_space(8.0);
                            ui.spinner();
                            ui.label("running...");
                        }
                    },
                );
            });

        // A run in flight keeps the window, otherwise closing it would orphan
        // a released port with nothing left to reconnect it.
        self.flash.open = is_open || busy;
        if !self.flash.open {
            self.flash.erase_armed = false;
        }
    }

    pub fn toggle_connection(&mut self) {
        let Some(toggle) = self.toggle_connect.clone() else {
            self.settings_status = Some((
                "This window does not own the port; connect and disconnect are unavailable here."
                    .to_string(),
                true,
            ));
            return;
        };

        if self.jobs.toggle.is_some() {
            return;
        }
        let config = self.current_config();
        let connect = !self.connected || self.status_error().is_some();
        // Opening or closing goes through the daemon, a round trip that is
        // noticeable over SSH; the window keeps drawing meanwhile.
        self.jobs.toggle = Some((connect, Background::spawn(move || toggle(connect, &config))));
    }

    /// Show what a connect or disconnect came to, once it has an answer.
    fn finish_toggle(&mut self, connect: bool, outcome: Result<(), String>) {
        if let Err(e) = outcome {
            let action = if connect { "Reconnect" } else { "Disconnect" };
            self.settings_status = Some((format!("{action} failed: {e}"), true));
            return;
        }

        self.connected = connect;
        if !connect {
            self.interruption = Interruption::default();
        }
        self.forget_signal_lines();
        let notice = if connect {
            format!(
                "━━━ PORT CONNECTED: {} ({}) ━━━",
                self.port_name, self.port_info
            )
        } else {
            format!("━━━ PORT DISCONNECTED: {} ━━━", self.port_name)
        };
        self.note(&notice);

        if self.filter_active {
            self.rebuild_filter();
        }
    }

    /// Record a marker line in the database, where the display picks it up.
    ///
    /// The display follows the database: `update_lines` reads every new row on
    /// the next frame and shows it, so a stored marker arrives there in its
    /// place among the captured lines. Showing it here as well put it on screen
    /// twice, once straight away and once when it was read back, and the first
    /// copy could land ahead of lines that were stored before it.
    ///
    /// A marker that could not be stored will never be read back, so that one
    /// is shown directly rather than not at all.
    fn note(&mut self, text: &str) {
        let timestamp_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        if let Err(e) = self.storage.insert_lines(&[(timestamp_ns, text)]) {
            tracing::debug!(error = %e, "could not persist marker line");
            self.push_display_line(DisplayLine {
                timestamp: crate::export::format_time_of_day(timestamp_ns),
                timestamp_ns,
                payload: text.to_string(),
                is_sent: false,
                id: None,
            });
        }
    }

    /// Push one line into the display buffer, keeping it within its cap.
    fn push_display_line(&mut self, line: DisplayLine) {
        self.lines.push_back(line);
        let excess = self.lines.len().saturating_sub(MAX_DISPLAY_LINES);
        if excess == 0 {
            return;
        }
        self.lines.drain(..excess);
        // One pass for all dropped lines. The indices ascend, so the dropped
        // ones are a prefix.
        let gone = self
            .filtered_indices
            .partition_point(|&index| index < excess);
        self.filtered_indices.drain(..gone);
        for index in &mut self.filtered_indices {
            *index -= excess;
        }
    }

    fn update_lines(&mut self) {
        if !self.paused {
            // The highest id, not the number of lines: after a trim or a
            // delete the count is lower, and the window would replay lines
            // that were already behind it.
            if self.last_id == i64::MAX
                && let Ok(last_id) = self.storage.last_id()
            {
                self.last_id = last_id;
            }

            if let Ok(new_lines) = self.storage.read_lines(self.last_id.saturating_add(1), 500) {
                for line in &new_lines {
                    let timestamp = crate::export::format_time_of_day(line.timestamp_ns);
                    self.last_id = line.id;
                    self.push_display_line(DisplayLine {
                        timestamp,
                        timestamp_ns: line.timestamp_ns,
                        payload: line.payload.clone(),
                        is_sent: false,
                        id: Some(line.id),
                    });
                }
                if !new_lines.is_empty() {
                    self.filter_new_lines(new_lines.len());
                }
            }
        }
    }

    // One frame of a window, panel by panel; splitting it would only move
    // the order of the panels somewhere else.
    #[allow(clippy::too_many_lines)]
    fn render_ui(&mut self, ui: &mut egui::Ui, icon_texture: Option<&egui::TextureHandle>) {
        #[cfg(feature = "rest")]
        self.refresh_rest(ui.ctx(), false);

        if take_menu_request_here(ui.ctx(), MenuRequest::Export) {
            self.show_export_dialog = true;
            if self.export_path.is_empty() {
                let sanitized_port = crate::paths::sanitize_port_name(&self.port_name);
                let now = crate::export::now_for_filename();
                self.export_path = format!("devserial_export_{sanitized_port}_{now}.txt");
            }
        }

        if take_menu_request_here(ui.ctx(), MenuRequest::ToggleConnect) {
            self.toggle_connection();
        }

        // Where Ctrl is the command key, the terminal needs Ctrl+K and Ctrl+E
        // for the device while it has the focus.
        let shortcuts = !self.terminal_focused || cfg!(target_os = "macos");

        // Global shortcut: Cmd+K to toggle Disconnect / Connect
        if shortcuts
            && ui
                .input(|i| i.modifiers.command && !i.modifiers.shift && i.key_pressed(egui::Key::K))
        {
            self.toggle_connection();
        }

        // Global shortcut: Cmd+E / Ctrl+E to open/toggle Export dialog
        if shortcuts && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::E)) {
            self.show_export_dialog = !self.show_export_dialog;
            if self.show_export_dialog && self.export_path.is_empty() {
                let sanitized_port = crate::paths::sanitize_port_name(&self.port_name);
                let now = crate::export::now_for_filename();
                self.export_path = format!("devserial_export_{sanitized_port}_{now}.txt");
            }
        }

        self.poll_filter_shortcut(ui);
        self.poll_input_shortcuts(ui);

        // Toolbar (top)
        let ctx = ui.ctx().clone();
        let bar = egui::Frame::side_top_panel(ui.style());
        egui::Panel::top(format!("toolbar_{}", self.view_key()))
            .frame(inset_frame(bar, &ctx, true, false))
            .show(ui, |ui| {
                self.render_toolbar(ui);
                self.render_recovery(ui);
            });

        // Input bar (bottom), or the keyboard bar of the terminal view
        // While the on-screen keyboard is up, the input bar rides on top of
        // it: an empty panel of its height comes first, below everything.
        let keyboard = keyboard_inset(&ctx);
        if keyboard > 0.0 {
            egui::Panel::bottom(format!("keyboard_space_{}", self.view_key()))
                .exact_size(keyboard)
                .resizable(false)
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(ui.visuals().panel_fill))
                .show(ui, |_| {});
        }
        egui::Panel::bottom(format!("input_panel_{}", self.view_key()))
            .frame(inset_frame(bar, &ctx, false, true))
            .show(ui, |ui| {
                if self.terminal_view {
                    self.render_terminal_bar(ui);
                } else {
                    self.render_input(ui);
                }
            });

        // Status bar (bottom)
        egui::Panel::bottom(format!("status_bar_{}", self.view_key()))
            .frame(inset_frame(bar, &ctx, false, false))
            .max_size(22.0)
            .show(ui, |ui| {
                self.render_status(ui);
            });

        // Main buffer (center)
        egui::CentralPanel::default()
            .frame(inset_frame(
                egui::Frame::central_panel(ui.style()),
                &ctx,
                false,
                false,
            ))
            .show(ui, |ui| {
                if self.terminal_view {
                    self.render_terminal(ui);
                } else {
                    self.terminal_focused = false;
                    self.render_buffer(ui);
                }
            });

        if self.show_settings_dialog {
            self.render_settings_dialog(ui.ctx());
        }

        // Every frame, not only while the dialog is open: a transfer goes on
        // when the dialog is closed, and its answer belongs to the next time
        // it is opened.
        self.poll_transfer(&ctx);
        self.poll_jobs(&ctx);
        if self.show_transfer_dialog {
            self.render_transfer_dialog(ui.ctx());
        }

        #[cfg(feature = "esp")]
        if self.flash.open {
            self.render_flash_dialog(ui.ctx());
        }

        if self.show_export_dialog {
            self.render_export_dialog(ui.ctx());
        }

        if self.show_about_dialog {
            self.render_about_dialog(ui.ctx(), icon_texture);
        }

        #[cfg(feature = "rest")]
        if self.show_rest_dialog {
            self.render_rest_dialog(ui.ctx());
        }

        if self.show_daemon_dialog {
            self.render_daemon_dialog(ui.ctx());
        }

        self.render_capture_questions(ui.ctx());

        if self.history_popup.is_some() {
            self.render_history_popup(ui.ctx());
        }

        // Compute context-aware edit state for macOS menu bar (Cut / Copy / Paste / Select All)
        let focused_id = ui.ctx().memory(egui::Memory::focused);
        let (is_text_focused, has_text_selection, text_field_not_empty) = if let Some(fid) =
            focused_id
        {
            if let Some(state) = egui::text_edit::TextEditState::load(ui.ctx(), fid) {
                let has_sel = state
                    .cursor
                    .char_range()
                    .is_some_and(|r| r.primary != r.secondary);
                let not_empty =
                    if fid == egui::Id::unique(format!("input_text_{}", self.view_key())) {
                        !self.input.is_empty()
                    } else if fid == egui::Id::unique(format!("filter_text_{}", self.view_key())) {
                        !self.filter.is_empty()
                    } else {
                        true
                    };
                (true, has_sel, not_empty)
            } else {
                (false, false, false)
            }
        } else {
            (false, false, false)
        };

        let buffer_not_empty = !self.lines.is_empty();
        let has_buffer_selection = self.is_selecting_in_buffer;

        update_macos_edit_state(EditState {
            text_focused: is_text_focused,

            text_selection: has_text_selection,

            text_not_empty: text_field_not_empty,

            buffer_not_empty,

            buffer_selection: has_buffer_selection,

            can_undo: text_field_not_empty,

            can_redo: false,
        });
    }
}

struct MultiMonitorApp {
    monitors: Vec<PortMonitorState>,
    /// Commands from other devserial invocations.
    commands: std::sync::mpsc::Receiver<GuiCommand>,
    /// Ports this instance shows, published for `Ping` answers.
    open_ports: crate::gui_ipc::OpenPortsView,
    _socket_server: Option<crate::gui_ipc::GuiSocketServer>,
    icon_texture: Option<egui::TextureHandle>,
    config_dialog: PortConfigDialogState,
    /// Height the connect view took last frame, used to centre it vertically.
    ///
    /// egui lays out in one pass, so the height of a block is only known after
    /// it has been drawn. The block is a fixed form, so last frame's height is
    /// this frame's height and the value settles immediately.
    connect_view_height: f32,
    /// Whether the window has already been grown for the monitoring view.
    ///
    /// The connection form is a narrow card. Opening the window at monitoring
    /// size would surround it with a field of empty grey, and opening the
    /// monitor at dialog size would be unusable. The window therefore grows
    /// once, at the moment the first port opens, and never resizes again so a
    /// size the user chose is left alone.
    grown_for_monitor: bool,
    /// Interface scale as it was last written to the settings store.
    ///
    /// egui owns the live value; this is only what is on disk, so a scale the
    /// user did not change costs no write.
    last_zoom: f32,
    /// On a touch screen: the person's own scale on top of the one fitted to
    /// the screen width, changed by pinching or by Cmd +/-. It is what the
    /// settings store keeps there, so it still fits after a rotation.
    touch_scale: f32,
    /// The touch scale as it was last written to the settings store.
    touch_scale_saved: f32,
    /// The fingers on the screen and the pinch they make, if any.
    pinch: PinchTracker,
    /// The question on quit while it is shown (#114).
    quit_question: Option<QuitQuestion>,
    /// A daemon call made on quit, until it has an answer.
    quit_pending: Option<QuitPending>,
    /// Whether quitting has been decided, so the window may close.
    quit_resolved: bool,
    /// The agent skill offered at start, until it is answered (#124).
    skill_offer: Option<crate::agent_skill::Offer>,
    /// What answering the offer did, until it is dismissed.
    skill_result: Option<String>,
}

/// The question on quit: stop the daemon too?
struct QuitQuestion {
    /// The window that asked; it closes once the question is answered.
    window: usize,
    /// What stopping the daemon would end.
    view: crate::standalone::DaemonView,
    /// Whether to save the answer as the setting.
    remember: bool,
}

impl MultiMonitorApp {
    /// Answer the agent skill offer: install (`Some(true)`), never offer these
    /// places again (`Some(false)`), or ask next time (`None`).
    fn answer_skill_offer(&mut self, answer: Option<bool>) {
        let Some(offer) = self.skill_offer.take() else {
            return;
        };
        self.skill_result = match answer {
            Some(true) => Some(offer.accept().join("\n")),
            Some(false) => Some(offer.decline().map_or_else(
                |e| format!("Could not save the answer: {e}"),
                |()| {
                    "Not offered again. `devserial skill --install` installs it later.".to_string()
                },
            )),
            None => None,
        };
    }

    /// The agent skill offer, and then what answering it did (#124).
    fn render_skill_offer(&mut self, ctx: &egui::Context) {
        if let Some(result) = &self.skill_result {
            let mut dismissed = false;
            egui::Window::new("AI tools")
                .resizable(false)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .default_width(FORM_WIDTH)
                .show(ctx, |ui| {
                    ui.set_max_width(FORM_WIDTH.min(ui.available_width()));
                    ui.label(result);
                    ui.add_space(8.0);
                    dismissed = ui.button("OK").clicked();
                });
            if dismissed {
                self.skill_result = None;
            }
            return;
        }
        let Some(offer) = &self.skill_offer else {
            return;
        };
        let mut answer = None;
        egui::Window::new("AI tools")
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(FORM_WIDTH)
            .show(ctx, |ui| {
                ui.set_max_width(FORM_WIDTH.min(ui.available_width()));
                ui.label(egui::RichText::new(crate::agent_skill::Offer::QUESTION).strong());
                ui.add_space(6.0);
                for line in offer.lines() {
                    ui.label(line);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Install").clicked() {
                        answer = Some(Some(true));
                    }
                    if ui.button("Not here").clicked() {
                        answer = Some(Some(false));
                    }
                    if ui.button("Later").clicked() {
                        answer = Some(None);
                    }
                });
            });
        if let Some(answer) = answer {
            self.answer_skill_offer(answer);
        }
    }

    /// The last window is closing: decide what happens to the daemon (#114).
    ///
    /// Leave it, stop it, or ask, as the setting says. Asking keeps the window
    /// open until the question is answered.
    fn begin_quit(&mut self, window: usize) {
        if self.quit_pending.is_some() {
            return;
        }
        let mon = &self.monitors[window];
        let Some(daemon) = mon.daemon.clone() else {
            self.resolve_quit(window);
            return;
        };
        // Read back from the file, so a choice made in another window counts.
        let on_quit = mon
            .config_file
            .as_deref()
            .and_then(crate::config::saved_on_quit)
            .unwrap_or(mon.on_quit);
        match on_quit {
            crate::config::OnQuit::Keep => self.resolve_quit(window),
            crate::config::OnQuit::Stop => self.quit_with(window, QuitStep::Stop, daemon),
            crate::config::OnQuit::Ask => self.quit_with(window, QuitStep::Ask, daemon),
        }
    }

    /// Send the daemon call a quit needs; the answer arrives in a later frame.
    ///
    /// The window keeps drawing meanwhile and shows what it waits for. Over
    /// SSH the round trip is long enough that a frozen window looked hung.
    fn quit_with(
        &mut self,
        window: usize,
        step: QuitStep,
        daemon: crate::standalone::DaemonControlFn,
    ) {
        let request = match step {
            QuitStep::Stop => crate::standalone::DaemonRequest::Stop,
            QuitStep::Ask => crate::standalone::DaemonRequest::Status,
        };
        self.quit_pending = Some(QuitPending {
            window,
            step,
            answer: Background::spawn(move || daemon(request)),
        });
    }

    /// Carry on with a quit once its daemon call has an answer.
    fn poll_quit(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.quit_pending else {
            return;
        };
        let Some(answer) = pending.answer.poll() else {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
            return;
        };
        let QuitPending { window, step, .. } = self.quit_pending.take().expect("checked above");
        match (step, answer.unwrap_or_else(Err)) {
            (QuitStep::Ask, Ok(view)) => {
                self.quit_question = Some(QuitQuestion {
                    window,
                    view,
                    remember: false,
                });
            }
            // Nothing answering: nothing to stop.
            (QuitStep::Ask, Err(_)) => self.resolve_quit(window),
            (QuitStep::Stop, outcome) => {
                if let Err(e) = outcome {
                    tracing::warn!(error = %e, "could not stop the daemon on quit");
                }
                self.resolve_quit(window);
            }
        }
    }

    /// Quit from the application menu (Cmd+Q on macOS).
    ///
    /// Asks once, over a window that talks to the daemon, as closing the last
    /// window does. Returns whether the application may close right away; when
    /// it asks, the answer closes it later.
    fn quit_from_menu(&mut self) -> bool {
        if self.quit_question.is_some() || self.quit_pending.is_some() {
            return false;
        }
        let asking = self
            .monitors
            .iter()
            .position(|m| m.is_open && m.daemon.is_some())
            .or_else(|| self.monitors.iter().position(|m| m.is_open));
        match asking {
            Some(window) if !self.quit_resolved => {
                self.begin_quit(window);
                self.quit_resolved
            }
            _ => {
                self.quit_resolved = true;
                for mon in &mut self.monitors {
                    mon.is_open = false;
                }
                true
            }
        }
    }

    /// Quitting is decided: every window closes, which ends the application.
    fn resolve_quit(&mut self, window: usize) {
        self.quit_question = None;
        self.quit_resolved = true;
        self.monitors[window].is_open = false;
        // A quit from the menu leaves other windows open until now; they go
        // with the application.
        for mon in &mut self.monitors {
            mon.is_open = false;
        }
    }

    /// The question on quit, over the window that asked.
    fn render_quit_question(&mut self, ctx: &egui::Context) {
        self.poll_quit(ctx);
        if let Some(pending) = &self.quit_pending {
            let text = match pending.step {
                QuitStep::Stop => "Stopping the daemon...",
                QuitStep::Ask => "Asking the daemon...",
            };
            egui::Window::new("Quit devserial")
                .resizable(false)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(text);
                    });
                });
            return;
        }
        let Some(question) = self.quit_question.as_mut() else {
            return;
        };
        let mut answer: Option<bool> = None;
        let mut cancel = false;
        egui::Window::new("Quit devserial")
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(FORM_WIDTH)
            .show(ctx, |ui| {
                ui.set_max_width(FORM_WIDTH.min(ui.available_width()));
                ui.label(egui::RichText::new("Stop the daemon too?").strong());
                ui.add_space(6.0);
                for line in question
                    .view
                    .what_stopping_ends(crate::protocol::LeaseKind::Gui)
                {
                    ui.label(line);
                }
                ui.add_space(8.0);
                ui.checkbox(&mut question.remember, "Remember my answer");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Stop the daemon").clicked() {
                        answer = Some(true);
                    }
                    if ui.button("Leave it running").clicked() {
                        answer = Some(false);
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if cancel {
            self.quit_question = None;
            return;
        }
        if let Some(stop) = answer {
            self.answer_quit(stop);
        }
    }

    /// Act on the answer to the quit question, and save it when asked to.
    fn answer_quit(&mut self, stop: bool) {
        let Some(question) = self.quit_question.take() else {
            return;
        };
        let (window, remember) = (question.window, question.remember);
        let mon = &mut self.monitors[window];
        if remember {
            mon.on_quit = if stop {
                crate::config::OnQuit::Stop
            } else {
                crate::config::OnQuit::Keep
            };
            if let Some(path) = mon.config_file.clone()
                && let Err(e) = crate::config::save_daemon_settings(&path, None, Some(mon.on_quit))
            {
                tracing::warn!(error = %e, "could not save the answer");
            }
        }
        match mon.daemon.clone() {
            Some(daemon) if stop => self.quit_with(window, QuitStep::Stop, daemon),
            _ => self.resolve_quit(window),
        }
    }

    /// Act on one command from another invocation.
    fn handle_command(&mut self, command: GuiCommand) {
        match command {
            GuiCommand::Ping => {}
            GuiCommand::OpenPort(request) => self.open_requested_port(request),
            // Another invocation speaks of this machine's ports, never of a
            // port of the same name on another one.
            GuiCommand::FocusPort { port_name } => {
                if let Some(monitor) = self.monitors.iter_mut().find(|m| m.shows(&port_name, None))
                {
                    monitor.is_open = true;
                }
            }
            GuiCommand::ClosePort { port_name } => {
                self.monitors.retain(|m| !m.shows(&port_name, None));
            }
        }
    }

    /// Open a window for a port requested from outside.
    /// Put the connection dialog away once a port has arrived.
    ///
    /// It is open from the start, because a window with no port is a window
    /// asking for one. A port opened by another invocation answers that
    /// question just as well as the dialog would, and leaving it up puts it
    /// over the window it just produced.
    fn dismiss_connect_dialog(&mut self) {
        self.config_dialog.is_open = false;
        self.config_dialog.error_message = None;
    }

    /// Ports of the daemon `remote` names that are shown in a window.
    fn active_ports_on(&self, remote: Option<&str>) -> Vec<String> {
        self.monitors
            .iter()
            .filter(|m| m.is_open && m.remote.as_deref() == remote)
            .map(|m| m.port_name.clone())
            .collect()
    }

    /// Ports shown in a window, of the daemon the connection form points at.
    fn dialog_active_ports(&self) -> Vec<String> {
        self.active_ports_on(self.config_dialog.remote_label().as_deref())
    }

    /// Open the connection form and offer a port that can actually be opened.
    ///
    /// Four places used to inline these two lines, and the rescan among them
    /// did not know which ports were taken.
    fn open_connect_dialog(&mut self) {
        self.config_dialog.is_open = true;
        let active = self.dialog_active_ports();
        self.config_dialog.rescan(&active);
    }

    fn open_requested_port(&mut self, request: OpenPortRequest) {
        if request.port_name.is_empty() {
            self.open_connect_dialog();
            return;
        }

        if let Some(monitor) = self
            .monitors
            .iter_mut()
            .find(|m| m.shows(&request.port_name, None))
        {
            monitor.is_open = true;
            self.dismiss_connect_dialog();
            return;
        }

        // With settings the sender expects this instance to own the port, so a
        // full session is started. Without them the sender keeps the port and
        // this window only shows the capture database.
        match request.settings {
            Some(settings) => {
                let config = PortConfig {
                    baudrate: settings.baudrate.unwrap_or(DEFAULT_BAUD),
                    data_bits: settings.data_bits.unwrap_or_default(),
                    parity: settings.parity.unwrap_or_default(),
                    stop_bits: settings.stop_bits.unwrap_or_default(),
                    flow_control: settings.flow_control.unwrap_or_default(),
                    ..PortConfig::default()
                };
                // Only an invocation on the default daemon hands a port over.
                let target = crate::standalone::DaemonTarget::default();
                match crate::standalone::open_standalone_session(
                    &request.port_name,
                    &config,
                    &target,
                ) {
                    Ok(state) => {
                        self.monitors.push(state);
                        self.dismiss_connect_dialog();
                    }
                    Err(e) => {
                        self.config_dialog.error_message = Some(e);
                        self.config_dialog.is_open = true;
                    }
                }
            }
            None => match crate::storage::SqliteStorage::open(&request.db_path) {
                Ok(storage) => {
                    let history = storage.load_send_history(500).unwrap_or_default();
                    self.monitors.push(PortMonitorState::new(
                        request.port_name,
                        request.port_info,
                        storage,
                        history,
                        None,
                    ));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "could not open the capture database");
                }
            },
        }
    }

    /// Publish the list of ports this instance shows.
    fn publish_open_ports(&self) {
        if let Ok(mut ports) = self.open_ports.lock() {
            ports.clear();
            ports.extend(
                self.monitors
                    .iter()
                    .filter(|m| m.remote.is_none())
                    .map(|m| m.port_name.clone()),
            );
        }
    }

    /// Open a port from the connection dialog.
    fn connect_from_dialog(&mut self) {
        let port = self.config_dialog.effective_port();
        let target = match self.config_dialog.target() {
            Ok(target) => target,
            Err(e) => {
                self.config_dialog.error_message = Some(e);
                return;
            }
        };
        let remote = target.remote_label();
        // The same hardware may be named by either of its device nodes, so an
        // existing window is matched by device and simply raised.
        if let Some(index) = self
            .monitors
            .iter()
            .position(|m| m.shows(&port, remote.as_deref()))
        {
            self.monitors[index].is_open = true;
            if !self.monitors[index].connected {
                self.monitors[index].toggle_connection();
            }
            self.config_dialog.is_open = false;
            self.config_dialog.error_message = None;
            return;
        }

        match crate::standalone::open_standalone_session(
            &port,
            &self.config_dialog.effective_config(),
            &target,
        ) {
            Ok(state) => {
                self.monitors.push(state);
                self.config_dialog.is_open = false;
                self.config_dialog.error_message = None;
            }
            Err(e) => {
                self.config_dialog.error_message = Some(self.config_dialog.explain_failure(&e));
            }
        }
    }
}

/// Follows the fingers on a touch screen in physical pixels and turns two or
/// more of them into a scale.
///
/// egui's own `zoom_delta` compares the fingers between two frames in egui
/// points. A pinch changes the size of a point, and egui keeps the old
/// position of a finger that did not move, so the next frames mix positions
/// at two sizes: the scale jumped with each frame, most of all with one finger
/// held still. Here every position is in pixels, and the scale is the spread
/// of the fingers against their spread when the pinch began, so nothing adds
/// up from frame to frame.
#[derive(Default)]
struct PinchTracker {
    /// Each finger's position in physical pixels.
    fingers: std::collections::HashMap<u64, egui::Vec2>,
    /// The zoom factor the backend used for the touch events of the next frame.
    event_zoom: Option<f32>,
    /// The pinch in progress.
    gesture: Option<Pinch>,
}

struct Pinch {
    /// How many fingers make it; another finger starts a new one.
    fingers: usize,
    /// The spread of the fingers, in pixels, the scale is measured against.
    spread: f32,
    /// The scale when the fingers were at that spread.
    scale: f32,
    /// Whether the fingers have spread or closed far enough to count as a
    /// pinch, so two fingers resting or scrolling do not change the size.
    started: bool,
}

impl PinchTracker {
    /// The relative change of spread that starts a pinch.
    const THRESHOLD: f32 = 0.04;

    /// Reads this frame's touch events and returns the scale a pinch asks for,
    /// or `None` while fewer than two fingers touch the screen.
    fn update(&mut self, ctx: &egui::Context, scale: f32) -> Option<f32> {
        // egui-winit turned the pixels into points with the zoom factor of the
        // previous frame; egui only takes over a new factor when a frame begins.
        let zoom = ctx.zoom_factor();
        let points_to_pixels =
            self.event_zoom.unwrap_or(zoom) * ctx.native_pixels_per_point().unwrap_or(1.0);
        self.event_zoom = Some(zoom);
        ctx.input(|input| {
            for event in &input.raw.events {
                if let egui::Event::Touch { id, phase, pos, .. } = *event {
                    match phase {
                        egui::TouchPhase::Start | egui::TouchPhase::Move => {
                            self.fingers.insert(id.0, pos.to_vec2() * points_to_pixels);
                        }
                        egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                            self.fingers.remove(&id.0);
                        }
                    }
                }
            }
        });

        let Some(spread) = spread(self.fingers.values().copied()) else {
            self.gesture = None;
            return None;
        };
        let count = self.fingers.len();
        let gesture = match &mut self.gesture {
            Some(gesture) if gesture.fingers == count => gesture,
            _ => self.gesture.insert(Pinch {
                fingers: count,
                spread,
                scale,
                started: false,
            }),
        };
        if !gesture.started {
            if (spread / gesture.spread - 1.0).abs() < Self::THRESHOLD {
                return Some(gesture.scale);
            }
            // Measured from here, so the size does not jump by the threshold.
            gesture.started = true;
            gesture.spread = spread;
        }
        Some(gesture.scale * spread / gesture.spread)
    }
}

/// The mean distance of the points from their centre, or `None` for fewer
/// than two points or points too close together to measure.
fn spread(points: impl Iterator<Item = egui::Vec2> + Clone) -> Option<f32> {
    // A hand has few fingers: the count converts to `f32` without loss.
    let count = u16::try_from(points.clone().count()).ok()?;
    if count < 2 {
        return None;
    }
    let count = f32::from(count);
    let centre = points
        .clone()
        .fold(egui::Vec2::ZERO, |sum, point| sum + point)
        / count;
    let spread = points.map(|point| (point - centre).length()).sum::<f32>() / count;
    (spread >= 1.0).then_some(spread)
}

impl MultiMonitorApp {
    /// Scale the interface for a touch screen: a size fitted to the screen
    /// width, times the person's own scale.
    ///
    /// egui draws its widgets for a mouse at about 12 points, where iOS sets
    /// body text at 17, so the fitted size is up to 1.4 times egui's, less
    /// where the form would not fit (an iPhone held upright). Pinching with
    /// two fingers or Cmd +/- on a keyboard changes the person's scale, which
    /// is kept for the next start.
    fn fit_touch_zoom(&mut self, ctx: &egui::Context) {
        const BODY_SCALE: f32 = 1.4;
        // The narrow form and the frame and margins around it, in egui points
        // at scale 1.
        const NEEDED_WIDTH: f32 = NARROW_FORM_WIDTH + 64.0;

        let zoom = ctx.zoom_factor();
        let width = ctx.content_rect().width() * zoom;
        let fitted = (width * 0.97 / NEEDED_WIDTH).clamp(1.0, BODY_SCALE);

        // Cmd +/- changed egui's zoom since the last frame: take it over.
        let mut scale = if (zoom - self.last_zoom).abs() > 0.001 {
            zoom / fitted
        } else {
            self.touch_scale
        };
        let pinch = self.pinch.update(ctx, scale);
        if let Some(pinched) = pinch {
            scale = pinched;
        }
        // Never so large that the form no longer fits across the screen.
        let widest = (width / NEEDED_WIDTH).max(fitted);
        scale = scale.clamp(0.6, widest / fitted);

        let wanted = (fitted * scale).clamp(MIN_ZOOM, MAX_ZOOM);
        if (wanted - zoom).abs() > 0.001 {
            ctx.set_zoom_factor(wanted);
        }
        self.last_zoom = wanted;
        self.touch_scale = scale;
        // Written once the fingers are lifted, not on every frame of a pinch.
        if pinch.is_none() && (scale - self.touch_scale_saved).abs() > f32::EPSILON {
            self.touch_scale_saved = scale;
            store_zoom(scale);
        }
    }
}

impl eframe::App for MultiMonitorApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // The Return key of the iOS on-screen keyboard, as the Enter press a
        // hardware keyboard gives, so a single-line field sends or confirms.
        for _ in 0..platform::take_soft_returns() {
            for pressed in [true, false] {
                raw_input.events.push(egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if platform::take_menu_request(MenuRequest::ToggleColor) && !color::ui_is_locked() {
            let color_enabled = !color::ui_enabled();
            if let Err(error) = color::save_preference(color_enabled) {
                tracing::warn!(%error, "could not save display colour preference");
            }
        }
        platform::update_color_state(color::ui_enabled(), color::ui_is_locked());

        if platform::take_menu_request(MenuRequest::OpenPort) {
            self.open_connect_dialog();
        }

        // Cmd+Q: the whole application, asked about the daemon like closing
        // the last window is (#114).
        if platform::take_menu_request(MenuRequest::Quit) && self.quit_from_menu() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        if platform::take_menu_request(MenuRequest::PortSettings) {
            // The settings of the window the user is in. The first open
            // monitor owns the root window, the others their own viewports.
            let open: Vec<usize> = (0..self.monitors.len())
                .filter(|&i| self.monitors[i].is_open)
                .collect();
            let focused = open.iter().enumerate().find_map(|(n, &i)| {
                let id = if n == 0 {
                    egui::ViewportId::ROOT
                } else {
                    egui::ViewportId::from_hash_of(self.monitors[i].view_key())
                };
                let has_focus =
                    ctx.input(|input| input.raw.viewports.get(&id).and_then(|v| v.focused));
                (has_focus == Some(true)).then_some(i)
            });
            if let Some(mon) = focused
                .or_else(|| open.first().copied())
                .and_then(|i| self.monitors.get_mut(i))
            {
                mon.show_settings_dialog = !mon.show_settings_dialog;
            }
        }

        // Interface scale. The menu items, the status-bar buttons and the
        // keyboard all go through `egui::gui_zoom`, so a step is the same step
        // whichever of them the user reaches for. The native menu claims
        // Cmd+Plus, Cmd+Minus and Cmd+0 and swallows them before the window
        // sees them; egui keeps Cmd+Equals, which is the same key without
        // shift and what most people actually press.
        if platform::take_menu_request(MenuRequest::ZoomIn) {
            egui::gui_zoom::zoom_in(ctx);
        }
        if platform::take_menu_request(MenuRequest::ZoomOut) {
            egui::gui_zoom::zoom_out(ctx);
        }
        if platform::take_menu_request(MenuRequest::ZoomReset) {
            ctx.set_zoom_factor(1.0);
        }

        if cfg!(target_os = "ios") {
            self.fit_touch_zoom(ctx);
        } else {
            let zoom = ctx.zoom_factor();
            if (zoom - self.last_zoom).abs() > f32::EPSILON {
                self.last_zoom = zoom;
                store_zoom(zoom);
            }
        }

        // Cmd+O and Cmd+N both open the connection form. They live here rather
        // than in the monitor window so they also work on the opening screen,
        // where there is no monitor to handle them.
        if ctx.input(|i| {
            i.modifiers.command
                && !i.modifiers.shift
                && (i.key_pressed(egui::Key::O) || i.key_pressed(egui::Key::N))
        }) {
            self.open_connect_dialog();
        }

        // Global shortcut: Cmd+Shift+P to open Port Settings
        if ctx.input(|i| i.modifiers.command && i.modifiers.shift && i.key_pressed(egui::Key::P))
            && let Some(mon) = self.monitors.iter_mut().find(|m| m.is_open)
        {
            mon.show_settings_dialog = !mon.show_settings_dialog;
        }

        // Drain commands from other invocations.
        while let Ok(command) = self.commands.try_recv() {
            self.handle_command(command);
        }
        self.publish_open_ports();

        // Check if any active monitor requested opening a new port from its toolbar
        let mut from_toolbar = false;
        for mon in &mut self.monitors {
            from_toolbar |= std::mem::take(&mut mon.open_port_dialog_requested);
        }
        if from_toolbar {
            self.open_connect_dialog();
        }

        // Update lines for all open monitors
        for mon in &mut self.monitors {
            if mon.is_open {
                mon.update_lines();
            }
        }

        // If not empty, and all monitors have been closed, exit application cleanly
        if !self.monitors.is_empty()
            && self.monitors.iter().all(|m| !m.is_open)
            && !self.config_dialog.is_open
        {
            // A last window closed some other way than its close button still
            // gets the question, shown on that window again (#114).
            if !self.quit_resolved
                && let Some(window) = self.monitors.iter().rposition(|m| m.daemon.is_some())
            {
                self.monitors[window].is_open = true;
                self.begin_quit(window);
                if !self.quit_resolved {
                    return;
                }
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        ctx.request_repaint_after(std::time::Duration::from_millis(150));
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.app_ui(ui, frame);
    }
}

impl MultiMonitorApp {
    /// The whole interface, laid out in `ui`: the connection view, or the
    /// monitors and their dialogs.
    #[allow(clippy::too_many_lines)]
    fn app_ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.icon_texture.is_none()
            && let Ok(img) = image::load_from_memory(crate::assets::ICON_PNG)
        {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            #[allow(clippy::cast_possible_truncation)]
            let color_image = egui::ColorImage::from_rgba_unmultiplied(
                [w as usize, h as usize],
                &rgba.into_raw(),
            );
            self.icon_texture = Some(ui.ctx().load_texture(
                "devserial_icon",
                color_image,
                egui::TextureOptions::LINEAR,
            ));
        }

        self.render_skill_offer(ui.ctx());

        let primary_idx = self.monitors.iter().position(|m| m.is_open);

        if primary_idx.is_some() && !self.grown_for_monitor {
            self.grown_for_monitor = true;
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::InnerSize(MONITOR_WINDOW_SIZE.into()));
        }

        // When no serial ports are open yet, display the Connection View directly in the main window!
        let Some(p_idx) = primary_idx else {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Title(format!(
                    "devserial v{} — Connect Serial Port",
                    env!("CARGO_PKG_VERSION")
                )));

            let mut connect_req = false;

            let active_ports = self.dialog_active_ports();

            let safe = safe_insets(ui.ctx());
            let panel = egui::Frame::central_panel(ui.style());
            egui::CentralPanel::default()
                .frame(inset_frame(panel, ui.ctx(), false, false))
                .show(ui, |ui| {
                    // The window may be resized below the height of the form. Without
                    // a scroll area the primary button would then sit outside the
                    // window with no way to reach it.
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        // Centre the block in whatever height the window has, with a
                        // floor so a short window keeps a margin instead of a negative
                        // one. Without this the form sits against the top edge and the
                        // whole window reads bottom-heavy.
                        let keyboard = keyboard_inset(ui.ctx());
                        let (top, bottom) = (f32::from(safe.top), f32::from(safe.bottom));
                        let leading = ((ui.available_height()
                            - top
                            - bottom
                            - keyboard
                            - self.connect_view_height)
                            * 0.5)
                            .max(16.0)
                            + top;
                        // The space goes outside the measured block. Inside it, the
                        // measurement would feed itself and the centre would settle at
                        // a third of the free height instead of half of it.
                        ui.add_space(leading);
                        let block = ui.vertical_centered(|ui| {
                            if let Some(ref tex) = self.icon_texture {
                                ui.add(
                                    egui::Image::new(tex)
                                        .fit_to_exact_size(egui::vec2(64.0, 64.0))
                                        .alt_text("devserial"),
                                );
                                ui.add_space(6.0);
                            }
                            ui.heading(egui::RichText::new("devserial").strong().size(26.0));
                            ui.label("Open a serial port to follow your device’s output.");
                            ui.add_space(8.0);

                            egui::Frame::group(ui.style())
                                .corner_radius(16.0)
                                .fill(ui.visuals().faint_bg_color)
                                .inner_margin(18.0)
                                .show(ui, |ui| {
                                    // The widest row is the port selector, 260 for the
                                    // combo plus the rescan button. A panel wider than
                                    // that puts dead space to the right of every row
                                    // while the separators keep spanning it.
                                    ui.set_max_width(
                                        connect_form_width().min(ui.available_width()),
                                    );
                                    if let Some(action) =
                                        self.config_dialog.render_form(ui, &active_ports, false)
                                        && action
                                    {
                                        connect_req = true;
                                    }
                                });
                        });
                        self.connect_view_height = block.response.rect.height();
                        // Room to scroll the last row above the home indicator.
                        ui.add_space(bottom);
                        if keyboard > 0.0 {
                            // Room to scroll the lowest field above the keyboard,
                            // and the field being typed in brought there once.
                            ui.add_space(keyboard);
                            let ctx = ui.ctx().clone();
                            let focused = ctx
                                .memory(egui::Memory::focused)
                                .and_then(|id| ctx.read_response(id).map(|r| (id, r.rect)));
                            let shown = egui::Id::unique("keyboard_scrolled_for");
                            if let Some((id, rect)) = focused
                                && ctx.data(|d| d.get_temp::<egui::Id>(shown)) != Some(id)
                            {
                                let visible_bottom = ctx.content_rect().bottom() - keyboard;
                                if rect.bottom() + 12.0 > visible_bottom {
                                    ui.scroll_to_rect(rect.expand(12.0), Some(egui::Align::Center));
                                }
                                ctx.data_mut(|d| d.insert_temp(shown, id));
                            }
                        } else {
                            ui.ctx().data_mut(|d| {
                                d.remove::<egui::Id>(egui::Id::unique("keyboard_scrolled_for"));
                            });
                        }
                    });
                });

            if connect_req {
                self.connect_from_dialog();
            }

            let focused_id = ui.ctx().memory(egui::Memory::focused);
            let (is_text_focused, has_text_selection, text_field_not_empty) =
                if let Some(fid) = focused_id {
                    if let Some(state) = egui::text_edit::TextEditState::load(ui.ctx(), fid) {
                        let has_sel = state
                            .cursor
                            .char_range()
                            .is_some_and(|r| r.primary != r.secondary);
                        (
                            true,
                            has_sel,
                            !self.config_dialog.custom_port.is_empty()
                                || !self.config_dialog.custom_baud.is_empty(),
                        )
                    } else {
                        (false, false, false)
                    }
                } else {
                    (false, false, false)
                };

            update_macos_edit_state(EditState {
                text_focused: is_text_focused,

                text_selection: has_text_selection,

                text_not_empty: text_field_not_empty,

                buffer_not_empty: false,

                buffer_selection: false,

                can_undo: text_field_not_empty,

                can_redo: false,
            });

            return;
        };

        // Render root viewport for the primary open monitor
        let primary_port_name = self.monitors[p_idx].display_name();
        let primary_port_info = self.monitors[p_idx].shown_info().to_string();
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Title(format!(
                "{primary_port_name} ({primary_port_info}) — devserial v{}",
                env!("CARGO_PKG_VERSION")
            )));

        let open_count = self.monitors.iter().filter(|m| m.is_open).count();
        if ui.ctx().input(|i| i.viewport().close_requested()) {
            if open_count > 1 {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.monitors[p_idx].is_open = false;
            } else if self.quit_resolved {
                self.monitors[p_idx].is_open = false;
            } else {
                // The last window: the daemon question comes first (#114).
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if self.quit_question.is_none() && self.quit_pending.is_none() {
                    self.begin_quit(p_idx);
                }
            }
        }

        let icon_tex = self.icon_texture.clone();
        self.monitors[p_idx].render_ui(ui, icon_tex.as_ref());
        self.render_quit_question(ui.ctx());

        // Show modal Connect Port dialog if triggered
        if self.config_dialog.is_open {
            let mut is_open = self.config_dialog.is_open;
            let mut connect_req = false;
            let mut close_req = false;

            let active_ports = self.dialog_active_ports();

            egui::Window::new("Connect Serial Port")
                .open(&mut is_open)
                .resizable(false)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .default_width(connect_form_width())
                .show(ui.ctx(), |ui| {
                    // The same clamp the opening screen puts on the form.
                    // Without it the dialog grew with the longest port name
                    // while the opening screen wrapped, and the same form came
                    // out two different widths.
                    ui.set_max_width(connect_form_width().min(ui.available_width()));
                    if let Some(action) = self.config_dialog.render_form(ui, &active_ports, true) {
                        if action {
                            connect_req = true;
                        } else {
                            close_req = true;
                        }
                    }
                });

            self.config_dialog.is_open = is_open && !close_req;

            if connect_req {
                self.connect_from_dialog();
            }
        }

        // Render secondary viewports for additional open monitors
        for (i, mon) in self.monitors.iter_mut().enumerate() {
            if i == p_idx || !mon.is_open {
                continue;
            }
            let port_name = mon.display_name();
            let port_info = mon.shown_info().to_string();
            let viewport_id = egui::ViewportId::from_hash_of(mon.view_key());
            let icon_tex_ref = icon_tex.clone();

            ui.ctx().show_viewport_immediate(
                viewport_id,
                egui::ViewportBuilder::default()
                    .with_title(format!(
                        "{port_name} ({port_info}) — devserial v{}",
                        env!("CARGO_PKG_VERSION")
                    ))
                    .with_icon(load_icon())
                    .with_inner_size([900.0, 600.0])
                    .with_min_inner_size([500.0, 350.0]),
                // egui 0.36 passes the viewport callback a `&mut Ui`, where
                // 0.34 passed a `&Context`. The old parameter name still
                // compiled against the new type, which would have quietly
                // misled every later reader.
                |viewport_ui, _class| {
                    if viewport_ui.input(|i| i.viewport().close_requested()) {
                        mon.is_open = false;
                    }
                    egui::CentralPanel::default().show(viewport_ui, |ui| {
                        mon.render_ui(ui, icon_tex_ref.as_ref());
                    });
                },
            );
        }
    }
}

// --- Rendering Details for PortMonitorState ---

impl PortMonitorState {
    #[allow(clippy::too_many_lines)]
    fn render_settings_dialog(&mut self, ctx: &egui::Context) {
        let mut is_open = self.show_settings_dialog;
        let mut close_requested = false;
        let mut apply_requested = false;
        let keys = self.dialog_keys_live(ctx);

        egui::Window::new(format!("⚙ Port Settings — {}", self.port_name))
            .open(&mut is_open)
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.heading(
                    egui::RichText::new("Runtime Port Configuration")
                        .strong()
                        .size(16.0),
                );
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(
                        "Change baud rate, framing, and flow control on the fly without closing the session.",
                    )
                    .size(11.5)
                    .color(egui::Color32::from_rgb(180, 180, 190)),
                );
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                ui.label(egui::RichText::new("Baud rate").strong());
                let key = self.view_key();
                baud_controls(
                    ui,
                    &key,
                    &mut self.config.baudrate,
                    &mut self.settings_custom_baud,
                );

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                ui.label(egui::RichText::new("Framing & Flow Control:").strong());
                framing_controls(ui, &key, &mut self.config);

                if let Some((ref status_msg, is_err)) = self.settings_status {
                    ui.add_space(8.0);
                    let col = if is_err {
                        egui::Color32::from_rgb(255, 90, 90)
                    } else {
                        egui::Color32::from_rgb(80, 220, 120)
                    };
                    ui.colored_label(col, status_msg);
                }

                match MacosDialogButtons::new("✓ Apply Changes")
                    .with_cancel("Cancel")
                    .with_tooltip("Apply new connection parameters immediately")
                    .with_keys(keys)
                    .show(ui)
                {
                    DialogAction::Primary => apply_requested = true,
                    DialogAction::Cancel => close_requested = true,
                    DialogAction::None => {}
                }
            });

        if apply_requested {
            self.apply_reconfiguration();
        } else {
            self.show_settings_dialog = is_open && !close_requested;
        }
    }

    fn apply_reconfiguration(&mut self) {
        if let Ok(value) = self.settings_custom_baud.trim().parse::<u32>()
            && value > 0
        {
            self.config.baudrate = value;
        }
        let config = self.current_config();

        let result = self.reconfigure.as_ref().map_or_else(
            || {
                self.send_event(&MonitorEvent::Reconfigure {
                    settings: crate::protocol::PortSettings {
                        baudrate: Some(config.baudrate),
                        data_bits: Some(config.data_bits),
                        parity: Some(config.parity),
                        stop_bits: Some(config.stop_bits),
                        flow_control: Some(config.flow_control),
                    },
                })
            },
            |reconfigure| reconfigure(&config),
        );

        match result {
            Ok(()) => {
                let summary = config.framing_summary();
                self.port_info.clone_from(&summary);
                self.note(&format!("━━━ PORT RECONFIGURED: {summary} ━━━"));
                if self.filter_active {
                    self.rebuild_filter();
                }
                self.settings_status = Some((format!("Port reconfigured to {summary}"), false));
                self.show_settings_dialog = false;
            }
            Err(e) => {
                self.settings_status = Some((format!("Reconfiguration failed: {e}"), true));
                self.show_settings_dialog = true;
            }
        }
    }

    #[allow(clippy::too_many_lines)] // one contiguous egui layout description
    /// Whether Enter and Escape belong to the open dialogs.
    ///
    /// The dialogs are windows, not modal, so the keys reach them while the
    /// user types in the send field, the filter or the terminal view. Those
    /// three keep their keys; anywhere else, or with nothing focused, the
    /// dialog takes them.
    fn dialog_keys_live(&self, ctx: &egui::Context) -> bool {
        let key = self.view_key();
        let behind = [
            egui::Id::unique(format!("input_text_{key}")),
            egui::Id::unique(format!("filter_text_{key}")),
            egui::Id::unique(format!("terminal_screen_{key}")),
        ];
        ctx.memory(egui::Memory::focused)
            .is_none_or(|id| !behind.contains(&id))
    }

    #[allow(clippy::too_many_lines)]
    fn render_transfer_dialog(&mut self, ctx: &egui::Context) {
        let mut is_open = self.show_transfer_dialog;
        let mut close_requested = false;
        let keys = self.dialog_keys_live(ctx);

        egui::Window::new(format!("File Transfer — {}", self.port_name))
            .open(&mut is_open)
            .resizable(false)
            .collapsible(false)
            .default_width(380.0)
            .show(ctx, |ui| {
                ui.label(
                    "Transfer files directly over the serial port using standard modem protocols.",
                );
                // The daemon reads and writes the file, so on another machine
                // the path is one of that machine's.
                if let Some(remote) = &self.remote {
                    ui.colored_label(
                        egui::Color32::from_rgb(255, 180, 60),
                        format!("ℹ The path is on {remote}, where the daemon runs."),
                    );
                }
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label("Protocol:");
                    egui::ComboBox::from_id_salt(format!("proto_combo_{}", self.view_key()))
                        .selected_text(self.transfer_proto.label())
                        .show_ui(ui, |ui| {
                            // From the shared list, so the terminal offers the
                            // same protocols under the same names.
                            for proto in crate::modem::FileTransferProtocol::ALL {
                                ui.selectable_value(&mut self.transfer_proto, proto, proto.label());
                            }
                        });
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Path:");
                    let path_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.transfer_path)
                            .desired_width(280.0)
                            .hint_text("/path/to/firmware.bin or ./downloads"),
                    );
                    path_resp.context_menu(|ui| {
                        text_edit_context_menu(ui, &mut self.transfer_path);
                    });
                });

                // Send reads a file and receive writes into a folder, so each
                // has its own panel and both fill the one field.
                if platform::has_path_dialog() {
                    ui.horizontal(|ui| {
                        if let Some(chosen) = browse_button(
                            ui,
                            "Browse file…",
                            platform::PathChoice::OpenFile,
                            "Choose the file to send",
                            "",
                        ) {
                            self.transfer_path = chosen;
                        }
                        if let Some(chosen) = browse_button(
                            ui,
                            "Browse folder…",
                            platform::PathChoice::Directory,
                            "Choose the folder to receive into",
                            "",
                        ) {
                            self.transfer_path = chosen;
                        }
                    });
                }

                if let Some(status) = &self.transfer_status {
                    ui.add_space(4.0);
                    ui.colored_label(egui::Color32::from_rgb(100, 200, 255), status);
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);

                // One transfer at a time: the port is taken while it runs.
                let idle = self.transfer_running.is_none();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(idle, egui::Button::new("Receive File"))
                        .on_hover_text("Receive file into directory")
                        .clicked()
                    {
                        let dir = if self.transfer_path.trim().is_empty() {
                            ".".to_string()
                        } else {
                            self.transfer_path.trim().to_string()
                        };
                        self.transfer_status = Some(format!(
                            "Waiting to receive via {:?} into '{dir}'...",
                            self.transfer_proto
                        ));
                        self.start_transfer(false, dir);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let send_btn = egui::Button::new(
                            egui::RichText::new("Send File")
                                .strong()
                                .color(egui::Color32::from_rgb(255, 255, 255)),
                        )
                        .min_size(egui::vec2(80.0, 24.0))
                        .fill(egui::Color32::from_rgb(0, 122, 255));

                        if ui
                            .add_enabled(idle, send_btn)
                            .on_hover_text("Transmit file via selected protocol")
                            .clicked()
                        {
                            let path = self.transfer_path.trim().to_string();
                            if path.is_empty() {
                                self.transfer_status =
                                    Some("Error: please specify file path".to_string());
                            } else {
                                self.transfer_status = Some(format!(
                                    "Initiating {:?} send for '{}'...",
                                    self.transfer_proto, path
                                ));
                                self.start_transfer(true, path);
                            }
                        }

                        ui.add_space(8.0);

                        if ui
                            .add(egui::Button::new("Cancel").min_size(egui::vec2(72.0, 24.0)))
                            .clicked()
                            || (keys && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                        {
                            close_requested = true;
                        }
                    });
                });
            });

        self.show_transfer_dialog = is_open && !close_requested;
    }

    /// Keep the global REST indicator synchronized without making an IPC call
    /// from the immediate-mode UI thread.
    ///
    /// There is at most one REST request in flight per monitor. Its reply is
    /// collected with `try_recv`, and the worker requests a repaint when it is
    /// ready. Failed status queries leave the last daemon state intact but mark
    /// the indicator unavailable; a failed connection is not evidence that
    /// REST is off.
    #[cfg(feature = "rest")]
    fn refresh_rest(&mut self, ctx: &egui::Context, force: bool) {
        let completed = self
            .rest_sync_receiver
            .as_ref()
            .map(std::sync::mpsc::Receiver::try_recv);
        match completed {
            Some(Ok((generation, operation, outcome))) => {
                self.rest_sync_receiver = None;
                self.rest_sync_operation = None;
                if generation == self.rest_sync_generation {
                    match operation {
                        RestOperation::Status => {
                            self.rest_next_sync =
                                std::time::Instant::now() + REST_STATUS_SYNC_INTERVAL;
                            match outcome {
                                Ok(state) => self.set_rest_state(state),
                                Err(error) => self.rest_error = Some(error),
                            }
                        }
                        RestOperation::Start | RestOperation::Stop => match outcome {
                            Ok(state) => {
                                self.rest_fields_edited = false;
                                self.rest_token.clear();
                                self.set_rest_state(state);
                                self.rest_dialog_error = None;
                                self.rest_next_sync =
                                    std::time::Instant::now() + REST_STATUS_SYNC_INTERVAL;
                            }
                            Err(error) => {
                                let verb = if operation == RestOperation::Start {
                                    "start"
                                } else {
                                    "stop"
                                };
                                self.rest_dialog_error =
                                    Some(format!("Could not {verb} REST API: {error}"));
                                // A failed action can still have changed daemon
                                // state (for example, a listener that failed to
                                // bind). Ask for its current state immediately.
                                self.rest_next_sync = std::time::Instant::now();
                            }
                        },
                    }
                }
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.rest_sync_receiver = None;
                let operation = self
                    .rest_sync_operation
                    .take()
                    .unwrap_or(RestOperation::Status);
                match operation {
                    RestOperation::Status => {
                        self.rest_error =
                            Some("status request ended without a response".to_string());
                        self.rest_next_sync = std::time::Instant::now() + REST_STATUS_SYNC_INTERVAL;
                    }
                    RestOperation::Start | RestOperation::Stop => {
                        let verb = if operation == RestOperation::Start {
                            "start"
                        } else {
                            "stop"
                        };
                        self.rest_dialog_error = Some(format!(
                            "Could not {verb} REST API: background request ended without a response."
                        ));
                        self.rest_next_sync = std::time::Instant::now();
                    }
                }
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) => return,
            None => {}
        }

        if self.rest_sync_receiver.is_some()
            || (!force && std::time::Instant::now() < self.rest_next_sync)
        {
            return;
        }

        let Some(rest) = self.rest.clone() else {
            self.rest_error = Some("no daemon connection".to_string());
            self.rest_next_sync = std::time::Instant::now() + REST_STATUS_SYNC_INTERVAL;
            return;
        };

        let generation = self.rest_sync_generation;
        let (sender, receiver) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let worker = std::thread::Builder::new()
            .name("devserial-rest-status".to_string())
            .spawn(move || {
                let result = rest(&crate::standalone::RestRequest::Status);
                let _ = sender.send((generation, RestOperation::Status, result));
                ctx.request_repaint();
            });

        match worker {
            Ok(_) => {
                self.rest_sync_receiver = Some(receiver);
                self.rest_sync_operation = Some(RestOperation::Status);
            }
            Err(error) => {
                self.rest_error = Some(format!("could not start status request: {error}"));
                self.rest_next_sync = std::time::Instant::now() + REST_STATUS_SYNC_INTERVAL;
            }
        }
    }

    /// Apply a state returned by either a background query or a user action.
    #[cfg(feature = "rest")]
    fn set_rest_state(&mut self, state: crate::protocol::RestState) {
        if !self.rest_fields_edited {
            self.rest_bind.clone_from(&state.bind);
            self.rest_port = state.port.to_string();
        }
        self.rest_state = Some(state);
        self.rest_error = None;
    }

    /// Make a background reply started before a user action ineligible to
    /// replace the newer state returned by that action.
    #[cfg(feature = "rest")]
    fn invalidate_rest_sync(&mut self) {
        self.rest_sync_generation = self.rest_sync_generation.wrapping_add(1);
        self.rest_sync_receiver = None;
        self.rest_sync_operation = None;
    }

    /// Send a REST Start or Stop command off the GUI thread.
    #[cfg(feature = "rest")]
    fn start_rest_action(&mut self, ctx: &egui::Context, request: crate::standalone::RestRequest) {
        let operation = match &request {
            crate::standalone::RestRequest::Enable { .. } => RestOperation::Start,
            crate::standalone::RestRequest::Disable => RestOperation::Stop,
            crate::standalone::RestRequest::Status => return,
        };

        self.invalidate_rest_sync();
        self.rest_dialog_error = None;
        let Some(rest) = self.rest.clone() else {
            let verb = if operation == RestOperation::Start {
                "start"
            } else {
                "stop"
            };
            self.rest_dialog_error =
                Some(format!("Could not {verb} REST API: no daemon connection."));
            return;
        };

        let generation = self.rest_sync_generation;
        let (sender, receiver) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let worker = std::thread::Builder::new()
            .name("devserial-rest-action".to_string())
            .spawn(move || {
                let result = rest(&request);
                let _ = sender.send((generation, operation, result));
                ctx.request_repaint();
            });

        match worker {
            Ok(_) => {
                self.rest_sync_receiver = Some(receiver);
                self.rest_sync_operation = Some(operation);
            }
            Err(error) => {
                let verb = if operation == RestOperation::Start {
                    "start"
                } else {
                    "stop"
                };
                self.rest_dialog_error = Some(format!(
                    "Could not {verb} REST API: could not start worker: {error}"
                ));
                self.rest_next_sync = std::time::Instant::now();
            }
        }
    }

    /// The HTTP interface, shown and changed.
    ///
    /// A window of its own rather than a modal sheet, because it shows state
    /// another process can change while it is open.
    #[cfg(feature = "rest")]
    #[allow(clippy::too_many_lines)]
    fn render_rest_dialog(&mut self, ctx: &egui::Context) {
        let mut is_open = self.show_rest_dialog;
        let mut close_requested = false;
        let mut request = None;

        egui::Window::new("REST API")
            .open(&mut is_open)
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(FORM_WIDTH)
            .show(ctx, |ui| {
                ui.set_max_width(FORM_WIDTH.min(ui.available_width()));
                let listening = self.rest_state.as_ref().is_some_and(|rest| rest.listening);
                let state_available = self.rest_state.is_some() && self.rest_error.is_none();
                let pending_action = matches!(
                    self.rest_sync_operation,
                    Some(RestOperation::Start | RestOperation::Stop)
                );

                ui.horizontal(|ui| {
                    let (colour, label) = if self.rest_error.is_some() || self.rest.is_none() {
                        (egui::Color32::from_rgb(255, 180, 60), "REST unavailable")
                    } else if listening {
                        (egui::Color32::from_rgb(80, 200, 120), "● Listening")
                    } else if self.rest_state.is_some() {
                        (egui::Color32::from_rgb(150, 150, 150), "○ Off")
                    } else {
                        (egui::Color32::from_rgb(150, 150, 150), "Checking…")
                    };
                    ui.colored_label(colour, label);
                    if let Some(rest) = self.rest_state.as_ref() {
                        ui.label(
                            egui::RichText::new(rest.url())
                                .color(egui::Color32::from_rgb(140, 200, 255)),
                        );
                    }
                });

                if let Some(error) = &self.rest_error {
                    ui.add_space(6.0);
                    ui.colored_label(
                        egui::Color32::from_rgb(255, 180, 60),
                        format!("Status unavailable: {error}"),
                    );
                }

                if let Some(reason) = self
                    .rest_state
                    .as_ref()
                    .and_then(|rest| rest.reason.as_deref())
                {
                    ui.add_space(6.0);
                    ui.colored_label(
                        egui::Color32::from_rgb(255, 180, 60),
                        format!("⚠ last attempt: {reason}"),
                    );
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                // Frozen while it listens: moving a running listener means
                // restarting it, and the note below says so rather than doing
                // it silently.
                let editable = !listening && state_available && !pending_action;
                let mut edited = false;
                egui::Grid::new("rest_fields")
                    .num_columns(2)
                    .spacing([8.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Address:").strong());
                        edited |= ui
                            .add_enabled(
                                editable,
                                egui::TextEdit::singleline(&mut self.rest_bind)
                                    .hint_text("127.0.0.1")
                                    .desired_width(160.0),
                            )
                            .changed();
                        ui.end_row();

                        ui.label(egui::RichText::new("Port:").strong());
                        edited |= ui
                            .add_enabled(
                                editable,
                                egui::TextEdit::singleline(&mut self.rest_port).desired_width(90.0),
                            )
                            .changed();
                        ui.end_row();

                        ui.label(egui::RichText::new("Token:").strong());
                        edited |= ui
                            .add_enabled(
                                editable,
                                egui::TextEdit::singleline(&mut self.rest_token)
                                    .password(true)
                                    .hint_text("from the configuration")
                                    .desired_width(160.0),
                            )
                            .changed();
                        ui.end_row();
                    });
                if edited {
                    self.rest_fields_edited = true;
                    self.rest_dialog_error = None;
                }
                if listening {
                    ui.label(
                        egui::RichText::new("Stop first to change address, port or token.")
                            .color(egui::Color32::from_rgb(150, 150, 150))
                            .size(11.0),
                    );
                }

                if let Some(error) = &self.rest_dialog_error {
                    ui.colored_label(egui::Color32::from_rgb(255, 90, 90), error);
                }

                // While it listens the state says what the listener requires.
                // Before it starts, the address being typed decides, because
                // that is what the next start will ask for.
                let token_required = if listening {
                    self.rest_state.as_ref().map(|rest| rest.token_required)
                } else {
                    match crate::standalone::parse_rest_bind(&self.rest_bind) {
                        Ok(Some(ip)) => {
                            Some(!ip.is_loopback() || !self.rest_token.trim().is_empty())
                        }
                        Ok(None) => self.rest_state.as_ref().map(|rest| rest.token_required),
                        Err(_) => None,
                    }
                };
                // A network bind also needs TLS, and this window has no field
                // for a certificate: the daemon takes it from its configuration
                // file, so the hint says where that is set.
                let network = {
                    let typed = crate::standalone::parse_rest_bind(&self.rest_bind)
                        .ok()
                        .flatten();
                    let configured = self
                        .rest_state
                        .as_ref()
                        .and_then(|rest| rest.bind.parse::<std::net::IpAddr>().ok());
                    let bind = if listening {
                        configured
                    } else {
                        typed.or(configured)
                    };
                    bind.is_some_and(|ip| !ip.is_loopback())
                };
                if let Some(required) = token_required {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(if required && network {
                            "A token and TLS are required: callers send the token as a bearer \
                             token over HTTPS. The certificate comes from tls_cert and tls_key \
                             under [rest] in the configuration file. Reach the interface by IP \
                             address or by a name the certificate covers."
                        } else if required {
                            "A token is required: callers send it as a bearer token."
                        } else {
                            "No token on loopback. Any local process can reach it."
                        })
                        .size(11.0)
                        .color(egui::Color32::from_rgb(150, 150, 150)),
                    );
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    if pending_action {
                        let progress = if self.rest_sync_operation == Some(RestOperation::Start) {
                            "Starting…"
                        } else {
                            "Stopping…"
                        };
                        ui.label(progress);
                    } else if state_available && listening {
                        if ui.button("⏹ Stop").clicked() {
                            request = Some(crate::standalone::RestRequest::Disable);
                        }
                    } else if state_available && ui.button("▶ Start").clicked() {
                        match (
                            crate::standalone::parse_rest_bind(&self.rest_bind),
                            crate::standalone::parse_rest_port(&self.rest_port),
                        ) {
                            (Ok(bind), Ok(port)) => {
                                self.rest_dialog_error = None;
                                let token = self.rest_token.trim();
                                request = Some(crate::standalone::RestRequest::Enable {
                                    bind: bind.map(|ip| ip.to_string()),
                                    port,
                                    token: (!token.is_empty()).then(|| token.to_string()),
                                });
                            }
                            (Err(error), _) | (_, Err(error)) => {
                                self.rest_dialog_error = Some(error.to_string());
                            }
                        }
                    }
                    if ui.button("Close").clicked() {
                        close_requested = true;
                    }
                });
            });

        if let Some(request) = request {
            self.start_rest_action(ctx, request);
        }

        self.show_rest_dialog = is_open && !close_requested;
        if !self.show_rest_dialog {
            self.rest_token.clear();
        }
    }

    fn render_about_dialog(
        &mut self,
        ctx: &egui::Context,
        icon_texture: Option<&egui::TextureHandle>,
    ) {
        let mut is_open = self.show_about_dialog;
        let mut close_requested = false;
        let keys = self.dialog_keys_live(ctx);

        egui::Window::new("About devserial")
            .open(&mut is_open)
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(380.0)
            .show(ctx, |ui| {
                ui.add_space(8.0);
                ui.vertical_centered(|ui| {
                    if let Some(texture) = icon_texture {
                        ui.add(
                            egui::Image::new(texture)
                                .fit_to_exact_size(egui::vec2(72.0, 72.0))
                                .alt_text("devserial"),
                        );
                        ui.add_space(8.0);
                    }

                    ui.heading(egui::RichText::new("devserial").strong().size(20.0));
                    ui.label(
                        egui::RichText::new(format!("Version {}", env!("CARGO_PKG_VERSION")))
                            .color(egui::Color32::from_rgb(120, 180, 255))
                            .monospace(),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "Modern MCP server & interactive serial terminal for LLMs, microcontrollers, and embedded developers.",
                        )
                        .size(12.0)
                        .color(egui::Color32::from_rgb(200, 200, 210)),
                    );
                });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);

                egui::Grid::new("about_info_grid")
                    .num_columns(2)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Author:").strong());
                        ui.label("Fabian Schmieder");
                        ui.end_row();

                        ui.label(egui::RichText::new("License:").strong());
                        ui.label("GNU General Public License v3.0");
                        ui.end_row();

                        ui.label(egui::RichText::new("Repository:").strong());
                        ui.hyperlink_to(
                            "github.com/metaneutrons/devserial",
                            "https://github.com/metaneutrons/devserial",
                        );
                        ui.end_row();
                    });

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    if ui.button("🌐 GitHub Repo").clicked() {
                        ctx.open_url(egui::OpenUrl::new_tab(
                            "https://github.com/metaneutrons/devserial",
                        ));
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let done_btn = egui::Button::new(
                            egui::RichText::new("Done")
                                .strong()
                                .color(egui::Color32::from_rgb(255, 255, 255)),
                        )
                        .min_size(egui::vec2(72.0, 24.0))
                        .fill(egui::Color32::from_rgb(0, 122, 255));

                        if ui.add(done_btn).clicked()
                            || (keys
                                && ui.input(|i| {
                                    i.key_pressed(egui::Key::Enter)
                                        || i.key_pressed(egui::Key::Escape)
                                }))
                        {
                            close_requested = true;
                        }
                    });
                });
            });

        self.show_about_dialog = is_open && !close_requested;
    }

    #[allow(clippy::too_many_lines)]
    fn render_export_dialog(&mut self, ctx: &egui::Context) {
        let mut is_open = self.show_export_dialog;
        let mut close_requested = false;
        let mut do_export = false;
        let mut do_copy = false;
        let keys = self.dialog_keys_live(ctx);

        egui::Window::new(format!("Export Buffer — {}", self.port_name))
            .open(&mut is_open)
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(440.0)
            .show(ctx, |ui| {
                ui.heading(
                    egui::RichText::new("Export Serial Buffer")
                        .strong()
                        .size(16.0),
                );
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(
                        "Save captured serial data to a file or copy directly to clipboard.",
                    )
                    .size(11.5)
                    .color(egui::Color32::from_rgb(180, 180, 190)),
                );
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                // Scope selection
                ui.label(egui::RichText::new("Export Scope:").strong());
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut self.export_scope,
                        ExportScope::AllDb,
                        "All SQLite Data",
                    );
                    ui.radio_value(
                        &mut self.export_scope,
                        ExportScope::VisibleBuffer,
                        "Display Buffer",
                    );
                    ui.radio_value(
                        &mut self.export_scope,
                        ExportScope::CustomRange,
                        "Line Range",
                    );
                });

                if self.export_scope == ExportScope::CustomRange {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("From ID:");
                        let s_resp = ui.add(
                            egui::TextEdit::singleline(&mut self.export_start_line)
                                .desired_width(70.0),
                        );
                        s_resp.context_menu(|ui| {
                            text_edit_context_menu(ui, &mut self.export_start_line);
                        });
                        ui.label("To ID:");
                        let e_resp = ui.add(
                            egui::TextEdit::singleline(&mut self.export_end_line)
                                .desired_width(70.0)
                                .hint_text("max"),
                        );
                        e_resp.context_menu(|ui| {
                            text_edit_context_menu(ui, &mut self.export_end_line);
                        });
                    });
                }

                ui.add_space(8.0);

                // Format selection
                ui.label(egui::RichText::new("Format:").strong());
                ui.horizontal(|ui| {
                    if ui
                        .radio_value(&mut self.export_format, ExportFormat::Txt, "TXT (Plain)")
                        .clicked()
                    {
                        self.export_path =
                            export::with_format_extension(&self.export_path, ExportFormat::Txt);
                    }
                    if ui
                        .radio_value(&mut self.export_format, ExportFormat::Csv, "CSV (Table)")
                        .clicked()
                    {
                        self.export_path =
                            export::with_format_extension(&self.export_path, ExportFormat::Csv);
                    }
                    if ui
                        .radio_value(
                            &mut self.export_format,
                            ExportFormat::Jsonl,
                            "JSONL (Structured)",
                        )
                        .clicked()
                    {
                        self.export_path =
                            export::with_format_extension(&self.export_path, ExportFormat::Jsonl);
                    }
                });

                ui.add_space(8.0);

                // Destination path
                ui.label(egui::RichText::new("Destination File Path:").strong());
                ui.horizontal(|ui| {
                    let browse = if platform::has_path_dialog() {
                        BROWSE_WIDTH
                    } else {
                        0.0
                    };
                    let ep_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.export_path)
                            .desired_width(300.0 - browse)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("devserial_export.txt"),
                    );
                    ep_resp.context_menu(|ui| {
                        text_edit_context_menu(ui, &mut self.export_path);
                    });
                    // The panel proposes the current name with the extension
                    // of the chosen format. What the user then types in the
                    // panel is kept as it is.
                    let suggested = std::path::Path::new(&self.export_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map_or_else(String::new, |n| {
                            export::with_format_extension(n, self.export_format)
                        });
                    if let Some(chosen) = browse_button(
                        ui,
                        "Browse…",
                        platform::PathChoice::Save,
                        "Choose where to save the export",
                        &suggested,
                    ) {
                        self.export_path = chosen;
                    }
                    if ui.button("Default").clicked() {
                        let sanitized_port = crate::paths::sanitize_port_name(&self.port_name);
                        let ext = match self.export_format {
                            ExportFormat::Txt => "txt",
                            ExportFormat::Csv => "csv",
                            ExportFormat::Jsonl => "jsonl",
                        };
                        let now = crate::export::now_for_filename();
                        self.export_path = format!("devserial_export_{sanitized_port}_{now}.{ext}");
                    }
                });

                if let Some((status_text, is_err)) = &self.export_status {
                    ui.add_space(6.0);
                    let color = if *is_err {
                        egui::Color32::from_rgb(255, 90, 90)
                    } else {
                        egui::Color32::from_rgb(80, 220, 120)
                    };
                    ui.colored_label(color, status_text);
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    if ui
                        .button("📋 Copy to Clipboard")
                        .on_hover_text("Copy formatted export data directly to clipboard")
                        .clicked()
                    {
                        do_copy = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let primary_btn = egui::Button::new(
                            egui::RichText::new("💾 Export to File")
                                .strong()
                                .color(egui::Color32::from_rgb(255, 255, 255)),
                        )
                        .min_size(egui::vec2(84.0, 24.0))
                        .fill(egui::Color32::from_rgb(0, 122, 255));

                        if ui
                            .add(primary_btn)
                            .on_hover_text("Write data to specified file path")
                            .clicked()
                            || (keys && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                        {
                            do_export = true;
                        }

                        ui.add_space(8.0);

                        if ui
                            .add(egui::Button::new("Cancel").min_size(egui::vec2(72.0, 24.0)))
                            .clicked()
                            || (keys && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                        {
                            close_requested = true;
                        }
                    });
                });
            });

        if do_export {
            self.execute_export_to_file();
        } else if do_copy {
            self.execute_export_to_clipboard(ctx);
        }

        self.show_export_dialog = is_open && !close_requested;
    }

    /// Collect the lines the current export scope covers.
    fn get_export_lines(&self) -> Result<Vec<crate::storage::StoredLine>, String> {
        match self.export_scope {
            ExportScope::AllDb => {
                let total = self
                    .storage
                    .line_count()
                    .map_err(|e| format!("database error: {e}"))?;
                let count = u32::try_from(total.min(u64::from(crate::export::MAX_EXPORT_LINES)))
                    .unwrap_or(1);
                self.storage
                    .read_lines(1, count.max(1))
                    .map_err(|e| format!("database read error: {e}"))
            }
            ExportScope::VisibleBuffer => Ok(self
                .lines
                .iter()
                .enumerate()
                .map(|(index, line)| crate::storage::StoredLine {
                    id: i64::try_from(index + 1).unwrap_or(i64::MAX),
                    timestamp_ns: line.timestamp_ns,
                    payload: line.payload.clone(),
                })
                .collect()),
            ExportScope::CustomRange => {
                let start: i64 = self
                    .export_start_line
                    .trim()
                    .parse()
                    .map_err(|_| "invalid start ID".to_string())?;
                let end: i64 = if self.export_end_line.trim().is_empty() {
                    i64::MAX
                } else {
                    self.export_end_line
                        .trim()
                        .parse()
                        .map_err(|_| "invalid end ID".to_string())?
                };
                if end < start {
                    return Err("end ID is before start ID".to_string());
                }
                let span = end.saturating_sub(start).saturating_add(1);
                let count = u32::try_from(span).unwrap_or(crate::export::MAX_EXPORT_LINES);
                self.storage
                    .read_lines(start, count.min(crate::export::MAX_EXPORT_LINES))
                    .map_err(|e| format!("database read error: {e}"))
            }
        }
    }

    /// Render the selected lines in the shared export format.
    fn format_export_data(&self, lines: &[crate::storage::StoredLine]) -> String {
        export::to_string(lines, self.export_format).unwrap_or_default()
    }

    fn execute_export_to_file(&mut self) {
        if self.export_path.trim().is_empty() {
            self.export_status = Some(("Please specify a destination file path".to_string(), true));
            return;
        }

        match self.get_export_lines() {
            Ok(lines) => {
                let count = lines.len();
                let data = self.format_export_data(&lines);
                let path = std::path::Path::new(&self.export_path);
                match std::fs::write(path, data.as_bytes()) {
                    Ok(()) => {
                        let size_kb = data.len() / 1024;
                        self.export_status = Some((
                            format!(
                                "✓ Exported {count} lines ({size_kb} KB) to {}",
                                path.display()
                            ),
                            false,
                        ));
                    }
                    Err(e) => {
                        let hint = if crate::paths::in_app_sandbox()
                            && e.kind() == std::io::ErrorKind::PermissionDenied
                        {
                            SANDBOX_WRITE_HINT.to_string()
                        } else {
                            format!("Export failed: {e}")
                        };
                        self.export_status = Some((hint, true));
                    }
                }
            }
            Err(e) => {
                self.export_status = Some((format!("Failed to query lines: {e}"), true));
            }
        }
    }

    fn execute_export_to_clipboard(&mut self, ctx: &egui::Context) {
        match self.get_export_lines() {
            Ok(lines) => {
                let count = lines.len();
                let data = self.format_export_data(&lines);
                ctx.copy_text(data);
                self.export_status = Some((format!("✓ Copied {count} lines to clipboard"), false));
            }
            Err(e) => {
                self.export_status = Some((format!("Failed to query lines: {e}"), true));
            }
        }
    }

    pub(crate) fn status_error(&self) -> Option<String> {
        self.keepalive.as_ref().and_then(|k| k.status_error())
    }

    fn port_closed(&self) -> bool {
        self.status_error()
            .is_some_and(|reason| reason.contains("is not open"))
    }

    fn ready_to_send(&self) -> bool {
        self.connected
            && self.jobs.toggle.is_none()
            && self.status_error().is_none()
            && !matches!(
                self.keepalive.as_ref().and_then(|k| k.connection_state()),
                Some(
                    crate::reader::ConnectionState::Disconnected { .. }
                        | crate::reader::ConnectionState::Reconnecting
                )
            )
    }

    fn render_recovery(&mut self, ui: &mut egui::Ui) {
        if !self.connected || self.jobs.toggle.is_some() {
            return;
        }
        let error = self.status_error();
        let healthy = self.ready_to_send();
        self.interruption.observe(healthy);
        if !healthy {
            ui.separator();
            if let Some(reason) = error {
                ui.strong(if self.port_closed() {
                    "Port closed · use Connect to reopen it"
                } else {
                    "Port status unavailable · checking again automatically"
                });
                ui.label(connection_advice(&reason));
                ui.collapsing("Technical details", |ui| {
                    ui.label(reason);
                });
            } else {
                ui.strong(format!("Check the cable and power for {}.", self.port_name));
                ui.label(if self.config.auto_reconnect {"Waiting for the same port. If its name changed, open the new port manually."} else {"Automatic reconnection is off. Disconnect, then connect after plugging the device back in."});
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Choose another port…").clicked() {
                    self.open_port_dialog_requested = true;
                }
                ui.label("Check the link before sending. Incoming data may be missing.");
            });
        } else if let Some(seconds) = self.interruption.gap {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "Connection restored after {seconds} s · data may be missing."
                ));
                if ui.button("Dismiss").clicked() {
                    self.interruption.gap = None;
                }
            });
        }
    }

    /// Colour and wording for the connection indicator.
    ///
    /// `self.connected` records what the user asked for. It says nothing about
    /// the hardware: a device that is unplugged leaves it untouched, and the
    /// indicator then claimed a connection that had been gone for minutes.
    /// The reader knows better, so it is asked first and only overruled when
    /// the user has deliberately disconnected.
    fn link_status(&self) -> (egui::Color32, String) {
        const GREEN: egui::Color32 = egui::Color32::from_rgb(80, 200, 80);
        const RED: egui::Color32 = egui::Color32::from_rgb(200, 60, 60);
        const AMBER: egui::Color32 = egui::Color32::from_rgb(255, 180, 60);

        if !self.connected {
            return (RED, "Disconnected".to_string());
        }
        if self.status_error().is_some() {
            return (AMBER, "Status unknown".to_owned());
        }
        match self.keepalive.as_ref().and_then(|k| k.connection_state()) {
            Some(crate::reader::ConnectionState::Disconnected { .. })
                if !self.config.auto_reconnect =>
            {
                (RED, "Device offline".to_owned())
            }
            Some(crate::reader::ConnectionState::Disconnected { attempts, .. }) => {
                (RED, format!("Link lost, retrying ({attempts})"))
            }
            Some(crate::reader::ConnectionState::Reconnecting) => {
                (AMBER, "Reconnecting".to_string())
            }
            // No reader means this window does not own the port, and the
            // question is answered by whoever does.
            Some(crate::reader::ConnectionState::Connected) | None => {
                (GREEN, "Connected".to_string())
            }
        }
    }

    /// The toolbar. On a phone it folds into one row with the link state, so
    /// that the lines keep most of a small screen, and unfolds on a tap.
    fn render_toolbar(&mut self, ui: &mut egui::Ui) {
        if !is_phone(ui.ctx()) {
            self.render_toolbar_full(ui);
            return;
        }
        if self.toolbar_open {
            self.render_toolbar_full(ui);
            return;
        }
        ui.horizontal(|ui| {
            let (status_color, status_label) = self.link_status();
            let detail = self.status_error().map_or_else(
                || format!("{status_label} · {}", self.port_name),
                |reason| format!("{status_label}\n{reason}"),
            );
            connection_indicator(ui, status_color, &status_label).on_hover_text(detail);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if toolbar_icon_button(ui, ToolbarIcon::More, "Show the toolbar", true).clicked() {
                    self.toolbar_open = true;
                }
            });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_toolbar_full(&mut self, ui: &mut egui::Ui) {
        let foldable = is_phone(ui.ctx());
        ui.horizontal_wrapped(|ui| {
            // First in the bar, where the Menu button that opened it was
            // last, so the way back is where the eye already is.
            if foldable
                && toolbar_icon_button(ui, ToolbarIcon::Collapse, "Hide the toolbar", true)
                    .clicked()
            {
                self.toolbar_open = false;
            }
            // Group 1: Connection status indicator & Disconnect/Connect toggle
            let (status_color, status_label) = self.link_status();
            let detail = self.status_error().map_or_else(
                || format!("{status_label} · {}", self.port_name),
                |reason| format!("{status_label}\n{reason}"),
            );
            connection_indicator(ui, status_color, &status_label).on_hover_text(detail);

            let can_disconnect = self.connected && self.status_error().is_none();
            let connection_action = if can_disconnect {
                "Disconnect from serial port (Cmd+K)"
            } else {
                "Reconnect to serial port (Cmd+K)"
            };
            if toolbar_icon_button(
                ui,
                ToolbarIcon::Connection,
                connection_action,
                self.jobs.toggle.is_none(),
            )
            .clicked()
            {
                self.toggle_connection();
            }
            ui.separator();

            // Group 2: Open Port & Port Settings
            if ui
                .button("Open port…")
                .on_hover_text("Open another serial port in a window (Cmd+O or Cmd+N)")
                .clicked()
            {
                self.open_port_dialog_requested = true;
            }

            if toolbar_icon_button(
                ui,
                ToolbarIcon::Settings,
                "Serial settings (Cmd+Shift+P)",
                true,
            )
            .clicked()
            {
                self.show_settings_dialog = !self.show_settings_dialog;
            }
            ui.separator();

            // The simulated board has no control lines: these would only
            // answer with an error, so the demo does not offer them.
            if !crate::demo::is_demo(&self.port_name) {
                ui.menu_button("Device", |ui| {
                    if !self.ready_to_send() {
                        ui.label("Reconnect to use device controls.");
                        return;
                    }
                    // Group 3: Hardware Macros
                    if ui
                        .button("Reset")
                        .on_hover_text("DTR toggle reset")
                        .clicked()
                    {
                        self.run_macro("reset");
                    }
                    if ui
                        .button("Bootloader")
                        .on_hover_text("Enter bootloader mode through a UART bridge")
                        .clicked()
                    {
                        self.run_macro("enter_bootloader");
                    }
                    if ui
                        .button("USB Bootloader")
                        .on_hover_text("Enter the ESP native USB Serial/JTAG ROM loader")
                        .clicked()
                    {
                        self.run_macro("enter_usb_bootloader");
                    }
                    if ui
                        .button("Break")
                        .on_hover_text("Send an RS-232 BREAK pulse")
                        .clicked()
                    {
                        self.request(&MonitorEvent::Break { duration_ms: None });
                    }
                    ui.separator();

                    // Group 4: DTR / RTS live toggles
                    if signal_control(ui, "DTR", self.dtr_state) {
                        self.dtr_state = self.dtr_state.after_click();
                        self.request(&MonitorEvent::Signal {
                            dtr: Some(self.dtr_state == SignalLine::High),
                            rts: None,
                        });
                    }
                    if signal_control(ui, "RTS", self.rts_state) {
                        self.rts_state = self.rts_state.after_click();
                        self.request(&MonitorEvent::Signal {
                            dtr: None,
                            rts: Some(self.rts_state == SignalLine::High),
                        });
                    }
                });
                ui.separator();
            }

            ui.menu_button("View", |ui| {
                // Group 5: View toggles & Clear/Pause
                // The zone is named here, once, rather than on every line. A
                // displayed time is local while an export carries UTC, and a
                // reader comparing the two would otherwise find an offset and no
                // explanation.
                ui.checkbox(&mut self.show_timestamps, "Time")
                    .on_hover_text(format!(
                        "Show the capture time of each line ({}; an export carries UTC)",
                        crate::export::DISPLAY_ZONE_NOTE
                    ));
                ui.checkbox(&mut self.hex_view, "Hex");
                let terminal = self.terminal_link();
                let toggle = ui
                .add_enabled(
                    terminal.is_some(),
                    egui::Checkbox::new(&mut self.terminal_view, "Terminal"),
                )
                .on_hover_text(
                    "Show the screen the daemon keeps for this port and type into it key by key, \
                     as in a terminal program. Off shows the lines again.",
                );
                if toggle.changed()
                    && let Some(link) = terminal
                {
                    link.set_active(self.terminal_view);
                }
                ui.checkbox(&mut self.control_codes, "Codes").on_hover_text(
                    "Interpret terminal control codes: remove cursor moves, screen clears and \
                 colours, apply backspace. Off shows them as received, spelled out as \\x1b.",
                );
                let mut color_enabled = color::ui_enabled();
                let color_toggle = ui.add_enabled(
                    !color::ui_is_locked(),
                    egui::Checkbox::new(&mut color_enabled, "Color"),
                );
                let color_changed = color_toggle.changed();
                if color_changed && let Err(error) = color::save_preference(color_enabled) {
                    tracing::warn!(%error, "could not save display colour preference");
                }
                if color_changed {
                    platform::update_color_state(color::ui_enabled(), color::ui_is_locked());
                }
                color_toggle
                    .on_hover_text("Color only changes capture text, not stored data or exports");
            });
            ui.separator();

            let mut clear_capture_asked = false;
            ui.menu_button("Clear", |ui| {
                if ui
                    .button("Clear display")
                    .on_hover_text("Empty the view. The capture on disk is untouched.")
                    .clicked()
                {
                    self.lines.clear();
                    self.filtered_indices.clear();
                    ui.close();
                }
                if ui
                    .add_enabled(self.capture.is_some(), egui::Button::new("Clear capture…"))
                    .on_hover_text("Delete what is stored for this port, after asking")
                    .clicked()
                {
                    clear_capture_asked = true;
                    ui.close();
                }
            });
            if clear_capture_asked {
                self.open_clear_capture();
            }

            let pause_label = if self.paused {
                "Resume live display"
            } else {
                "Pause live display"
            };
            if toolbar_icon_button(
                ui,
                if self.paused {
                    ToolbarIcon::Resume
                } else {
                    ToolbarIcon::Pause
                },
                pause_label,
                true,
            )
            .clicked()
            {
                self.paused = !self.paused;
            }
            if toolbar_icon_button(
                ui,
                ToolbarIcon::Export,
                "Export lines to a file or clipboard…",
                true,
            )
            .clicked()
            {
                self.show_export_dialog = true;
                if self.export_path.is_empty() {
                    let sanitized_port = crate::paths::sanitize_port_name(&self.port_name);
                    let now = crate::export::now_for_filename();
                    self.export_path = format!("devserial_export_{sanitized_port}_{now}.txt");
                }
            }
            ui.separator();

            ui.menu_button("Tools", |ui| {
                // Group 6: Transfer & Export Dialogs
                if ui
                    .button("Transfer…")
                    .on_hover_text("File transfer (ZMODEM / YMODEM / XMODEM)")
                    .clicked()
                {
                    self.show_transfer_dialog = !self.show_transfer_dialog;
                }

                // An ESP chip is what a flash writes to; the demo has none.
                #[cfg(feature = "esp")]
                if !crate::demo::is_demo(&self.port_name)
                    && ui
                        .button("Flash…")
                        .on_hover_text("Write firmware to an ESP device with espflash")
                        .clicked()
                {
                    self.flash.open = !self.flash.open;
                }

                if ui.button("About devserial").clicked() {
                    self.show_about_dialog = true;
                    ui.close();
                }
            });
            ui.separator();

            // Group 7: Instant Filter. The label and its field go to the next
            // row together when both do not fit on this one. Laid out as two
            // items, the bar wrapped between them on a phone.
            let filter_width = 34.0
                + ui.spacing().item_spacing.x
                + FILTER_FIELD_WIDTH
                + ui.spacing().button_padding.x
                + ui.spacing().button_padding.x;
            keep_together(ui, filter_width);
            let filter_id = egui::Id::unique(format!("filter_text_{}", self.view_key()));
            let focus_requested = std::mem::take(&mut self.focus_filter);
            if focus_requested {
                focus_text_field(ui.ctx(), filter_id, &self.filter);
            }
            let filter_response = ui
                .horizontal(|ui| {
                    if toolbar_icon_button(
                        ui,
                        ToolbarIcon::Filter,
                        "Focus the line filter (Cmd+F)",
                        true,
                    )
                    .clicked()
                    {
                        focus_text_field(ui.ctx(), filter_id, &self.filter);
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.filter)
                            .id(filter_id)
                            .desired_width(FILTER_FIELD_WIDTH)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("Filter lines"),
                    )
                })
                .inner;
            filter_response.context_menu(|ui| {
                text_edit_context_menu(ui, &mut self.filter);
            });
            if filter_response.changed() {
                self.filter_active = !self.filter.is_empty();
                self.rebuild_filter();
            }
        });
    }

    #[allow(clippy::too_many_lines)]
    fn render_buffer(&mut self, ui: &mut egui::Ui) {
        let text_style = egui::TextStyle::Monospace;
        let row_height = ui.text_style_height(&text_style) + 2.0;
        let color_enabled = color::ui_enabled();

        // Borrowed out for the frame and put back below, rather than copied:
        // with a full buffer that was 100,000 indices per window per frame.
        // Unfiltered, a row is its line, and no list is built at all.
        let filtered = self
            .filter_active
            .then(|| std::mem::take(&mut self.filtered_indices));
        let shown = filtered.as_ref().map_or(self.lines.len(), Vec::len);
        // Text received since the last delimiter, such as a prompt, on a row
        // of its own after the last line until it ends and is stored.
        // The same matcher as for the stored lines, so a row does not appear
        // or vanish when its line ends.
        let matcher = LineFilter::new(&self.filter);
        let open_line = self.open_line().filter(|open| {
            !self.filter_active || self.filter.is_empty() || matcher.matches(&open.payload)
        });
        let total_rows = shown + usize::from(open_line.is_some());

        // Rows have one height so that only the visible ones are laid out, so
        // a long line is not wrapped. Where the screen is narrow it can be
        // scrolled sideways instead, rather than ending at the window's edge.
        let narrow = ui.available_width() < NARROW_STATUS_WIDTH;
        let scroll = if narrow {
            egui::ScrollArea::both()
        } else {
            egui::ScrollArea::vertical()
        }
        .auto_shrink(false)
        .stick_to_bottom(self.auto_follow);

        let lines_not_empty = !self.lines.is_empty();
        let has_capture = self.capture.is_some();
        let mut clear_requested = false;
        let mut clear_capture_requested = false;
        let mut delete_requested: Option<(crate::standalone::LineSide, String)> = None;
        let mut copy_all_requested = false;

        let response = scroll.show_rows(ui, row_height, total_rows, |ui, row_range| {
            for row_idx in row_range {
                let line_idx = filtered.as_ref().map_or_else(
                    || (row_idx < shown).then_some(row_idx),
                    |indices| indices.get(row_idx).copied(),
                );
                let line = match line_idx {
                    Some(line_idx) => self.lines.get(line_idx),
                    None => open_line.as_ref(),
                };
                let Some(line) = line else {
                    continue;
                };
                ui.horizontal(|ui| {
                    if self.show_timestamps {
                        let weak = color_enabled.then(|| ui.visuals().weak_text_color());
                        ui.label(timestamp_text(
                            shown_time_of_day(&line.timestamp, narrow),
                            weak,
                        ));
                        ui.add_space(6.0);
                    }
                    let resp = if line.is_sent {
                        let shown = self.shown_payload(&line.payload);
                        let text = egui::RichText::new(format!(">> {shown}")).monospace();
                        let text = if color_enabled {
                            text.color(tone_color(Tone::Sent, ui.visuals().dark_mode))
                        } else {
                            text
                        };
                        ui.add(egui::Label::new(text).selectable(true))
                    } else if self.hex_view {
                        // Rendered from the payload itself. Keeping a second
                        // byte copy per line doubled the memory of the display
                        // buffer for the same content.
                        let hex = crate::hex::format_dump(line.payload.as_bytes());
                        ui.add(
                            egui::Label::new(egui::RichText::new(hex).monospace()).selectable(true),
                        )
                    } else {
                        let label = if color_enabled
                            && self.control_codes
                            && crate::control::is_styled(&line.payload)
                        {
                            // The device coloured the line itself; its colours
                            // win over the guess from what the line says.
                            egui::WidgetText::from(sgr_job(
                                &crate::control::segments(&line.payload),
                                ui.visuals(),
                                &text_style.resolve(ui.style()),
                            ))
                        } else {
                            egui::WidgetText::from(colorize_label(
                                &self.shown_payload(&line.payload),
                                color_enabled,
                                ui.visuals().dark_mode,
                            ))
                        };
                        ui.add(egui::Label::new(label).selectable(true))
                    };

                    resp.context_menu(|ui| {
                        if ui
                            .add_enabled(
                                !line.payload.is_empty(),
                                egui::Button::new("Copy Line").shortcut_text("Cmd+C"),
                            )
                            .clicked()
                        {
                            ui.ctx().copy_text(line.payload.clone());
                            ui.close();
                        }

                        if ui
                            .add_enabled(
                                lines_not_empty,
                                egui::Button::new("Copy Entire Buffer").shortcut_text("Cmd+A"),
                            )
                            .clicked()
                        {
                            copy_all_requested = true;
                            ui.close();
                        }

                        ui.separator();

                        if ui
                            .add_enabled(lines_not_empty, egui::Button::new("Clear Display"))
                            .clicked()
                        {
                            clear_requested = true;
                            ui.close();
                        }
                        if ui
                            .add_enabled(has_capture, egui::Button::new("Clear Capture…"))
                            .clicked()
                        {
                            clear_capture_requested = true;
                            ui.close();
                        }
                        // Only a line that is in the capture has an id to take
                        // the lines around.
                        if let Some(id) = line.id {
                            let anchor = format!("{} {}", line.timestamp, line.payload);
                            if ui
                                .add_enabled(has_capture, egui::Button::new("Delete Lines Above…"))
                                .clicked()
                            {
                                delete_requested =
                                    Some((crate::standalone::LineSide::Above(id), anchor.clone()));
                                ui.close();
                            }
                            if ui
                                .add_enabled(has_capture, egui::Button::new("Delete Lines Below…"))
                                .clicked()
                            {
                                delete_requested =
                                    Some((crate::standalone::LineSide::Below(id), anchor));
                                ui.close();
                            }
                        }
                    });
                });
            }
        });
        if let Some(indices) = filtered {
            self.filtered_indices = indices;
        }

        if clear_requested {
            self.lines.clear();
            self.filtered_indices.clear();
        }
        if clear_capture_requested {
            self.open_clear_capture();
        }
        if let Some((side, anchor)) = delete_requested {
            self.open_delete_lines(side, anchor);
        }

        if copy_all_requested && !self.lines.is_empty() {
            let all_text = self
                .lines
                .iter()
                .map(|l| l.payload.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            ui.ctx().copy_text(all_text);
        }

        // Auto-follow logic
        #[allow(clippy::cast_precision_loss)]
        let content_height = total_rows as f32 * row_height;
        let viewport_height = response.inner_rect.height();
        let max_offset = (content_height - viewport_height).max(0.0);
        let at_bottom = response.state.clamped_offset().y >= max_offset - row_height;

        // If user is actively clicking or dragging to select text within the buffer, pause auto-follow
        let user_selecting_in_buffer = ui.input(|i| {
            i.pointer.interact_pos().is_some_and(|pos| {
                (i.pointer.button_down(egui::PointerButton::Primary)
                    || i.pointer.is_decidedly_dragging())
                    && response.inner_rect.contains(pos)
            })
        });

        self.is_selecting_in_buffer = user_selecting_in_buffer;

        // Keyboard shortcuts when focusing buffer (and not inside an editable TextEdit)
        let focused_id = ui.ctx().memory(egui::Memory::focused);
        let is_in_text_edit = focused_id
            .is_some_and(|fid| egui::text_edit::TextEditState::load(ui.ctx(), fid).is_some());

        if !is_in_text_edit {
            // Buffer Select All (Cmd+A): copy entire buffer to clipboard
            if ui
                .input(|i| i.modifiers.command && !i.modifiers.shift && i.key_pressed(egui::Key::A))
                && !self.lines.is_empty()
            {
                let all_text = self
                    .lines
                    .iter()
                    .map(|l| l.payload.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.ctx().copy_text(all_text);
            }

            // Buffer Copy (Cmd+C): if no specific mouse selection, copy latest line
            if ui
                .input(|i| i.modifiers.command && !i.modifiers.shift && i.key_pressed(egui::Key::C))
                && !user_selecting_in_buffer
                && !self.lines.is_empty()
                && let Some(last) = self.lines.back()
            {
                ui.ctx().copy_text(last.payload.clone());
            }
        }

        if user_selecting_in_buffer && self.auto_follow {
            // Pause auto-follow immediately when selecting text
            self.auto_follow = false;
        } else if at_bottom && !self.auto_follow && !user_selecting_in_buffer {
            // User scrolled back to bottom and released mouse → re-enable
            self.auto_follow = true;
        } else if !at_bottom && self.auto_follow && ui.input(|i| i.smooth_scroll_delta.y != 0.0) {
            // User scrolled away from bottom → disable
            self.auto_follow = false;
        }
    }

    /// The terminal view of the port, when this window has a session.
    fn terminal_link(&self) -> Option<Arc<crate::term_link::TermLink>> {
        self.keepalive.as_ref().map(|k| k.terminal())
    }

    /// The screen the daemon keeps for the port. Clicking it gives it the
    /// keyboard; from then on every key goes to the device.
    fn render_terminal(&mut self, ui: &mut egui::Ui) {
        let Some(link) = self.terminal_link() else {
            self.terminal_view = false;
            return;
        };
        if let Some(error) = link.take_error() {
            self.settings_status = Some((error, true));
        }
        // The daemon answers a long poll; the window only has to look again.
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(40));
        let Some(screen) = link.screen() else {
            ui.weak("Waiting for the screen from the daemon…");
            return;
        };

        let font_id = egui::TextStyle::Monospace.resolve(ui.style());
        let (cell_w, cell_h) =
            ui.fonts_mut(|fonts| (fonts.glyph_width(&font_id, 'M'), fonts.row_height(&font_id)));
        let size = egui::vec2(
            cell_w * f32::from(screen.cols),
            cell_h * f32::from(screen.rows),
        );
        let id = egui::Id::unique(format!("terminal_screen_{}", self.view_key()));
        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            let response = ui.interact(rect, id, egui::Sense::click());
            if response.clicked() {
                response.request_focus();
            }
            let focused = response.has_focus();
            self.terminal_focused = focused;
            if focused {
                ui.memory_mut(|memory| {
                    memory.set_focus_lock_filter(
                        id,
                        egui::EventFilter {
                            tab: true,
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            escape: true,
                        },
                    );
                });
                let input = ui.input(|i| terminal_input(&i.events));
                if !input.is_empty() && self.ready_to_send() {
                    link.send(input);
                }
            }

            let painter = ui.painter_at(rect);
            let visuals = ui.visuals().clone();
            painter.rect_filled(rect, 0.0, visuals.extreme_bg_color);
            if let Some(rows) = &screen.styles {
                for (row, spans) in (0u16..).zip(rows) {
                    let segments = terminal_segments(spans);
                    let job = sgr_job(&segments, &visuals, &font_id);
                    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
                    let top = cell_h.mul_add(f32::from(row), rect.top());
                    painter.galley(egui::pos2(rect.left(), top), galley, visuals.text_color());
                }
            }
            if screen.cursor.visible {
                let at = egui::pos2(
                    cell_w.mul_add(f32::from(screen.cursor.col), rect.left()),
                    cell_h.mul_add(f32::from(screen.cursor.row), rect.top()),
                );
                let cell = egui::Rect::from_min_size(at, egui::vec2(cell_w, cell_h));
                let colour = visuals.text_color();
                if focused {
                    painter.rect_filled(cell, 0.0, colour.gamma_multiply(0.5));
                } else {
                    painter.rect_stroke(
                        cell,
                        0.0,
                        egui::Stroke::new(1.0, colour),
                        egui::StrokeKind::Inside,
                    );
                }
            }
        });
    }

    /// Who holds the keyboard of the terminal, and the buttons to take it
    /// over or let it go.
    fn render_terminal_bar(&self, ui: &mut egui::Ui) {
        let Some(link) = self.terminal_link() else {
            return;
        };
        ui.horizontal(|ui| {
            let label = link.keyboard_label();
            if link.holds_keyboard() || label == "keyboard: free" {
                ui.label(label);
            } else {
                ui.colored_label(egui::Color32::from_rgb(255, 200, 100), label);
            }
            ui.separator();
            if ui
                .button("Take keyboard")
                .on_hover_text("Type even though someone else holds the keyboard")
                .clicked()
            {
                link.take();
            }
            if ui
                .add_enabled(link.holds_keyboard(), egui::Button::new("Let go"))
                .on_hover_text("Free the keyboard for an agent or another window")
                .clicked()
            {
                link.release();
            }
            ui.separator();
            ui.weak(if self.terminal_focused {
                "Every key goes to the device. Click outside the screen to stop."
            } else {
                "Click the screen to type into it."
            });
        });
    }

    fn render_input(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let input_id = egui::Id::unique(format!("input_text_{}", self.view_key()));
            if std::mem::take(&mut self.focus_input) {
                focus_text_field(ui.ctx(), input_id, &self.input);
            }
            let apple = ui.ctx().os().is_mac();
            let response = ui
                .add(
                    egui::TextEdit::singleline(&mut self.input)
                        .id(input_id)
                        .desired_width(ui.available_width() - 168.0)
                        .font(egui::TextStyle::Monospace)
                        .hint_text(format!(
                            "Send data... (Up/Down for history, {} to search)",
                            history_shortcut_label(apple)
                        )),
                )
                .on_hover_text(format!(
                    "{} puts the cursor here from anywhere in the window",
                    input_shortcut_label(apple)
                ));
            self.input_rect = Some(response.rect);

            response.context_menu(|ui| {
                text_edit_context_menu(ui, &mut self.input);
            });

            egui::ComboBox::from_id_salt(format!("line_ending_{}", self.view_key()))
                .selected_text(self.line_ending.label())
                .width(55.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.line_ending, LineEnding::Cr, "CR");
                    ui.selectable_value(&mut self.line_ending, LineEnding::CrLf, "CRLF");
                    ui.selectable_value(&mut self.line_ending, LineEnding::Lf, "LF");
                    ui.selectable_value(&mut self.line_ending, LineEnding::None, "None");
                });

            if response.has_focus() {
                if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                    self.history_up();
                } else if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                    self.history_down();
                } else if ui.input(|i| {
                    // Ctrl+R, the history search of the shells.
                    i.modifiers.ctrl
                        && !i.modifiers.shift
                        && !i.modifiers.alt
                        && i.key_pressed(egui::Key::R)
                }) && self.history_popup.is_none()
                {
                    self.toggle_history_popup();
                }
            }

            let history_button = ui
                .add(egui::Button::new("\u{1f558}").selected(self.history_popup.is_some()))
                .on_hover_text(format!(
                    "Search everything sent on this port ({})",
                    history_shortcut_label(apple)
                ));
            self.history_button_rect = Some(history_button.rect);
            if history_button.clicked() {
                self.toggle_history_popup();
            }

            let send = ui.button("Send").clicked()
                || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));

            if send {
                self.send_input();
                response.request_focus();
            }
        });
    }

    /// The Daemon button, and the notice when the daemon is another build.
    fn render_daemon_controls(&mut self, ui: &mut egui::Ui) {
        if self.daemon.is_some() {
            ui.separator();
            if ui
                .add(egui::Button::new("Daemon").small())
                .on_hover_text("When the daemon stops by itself, and what quitting does")
                .clicked()
            {
                self.open_daemon_dialog();
            }
            if let Some(warning) = &self.build_warning {
                let notice = egui::RichText::new("\u{26a0} other daemon build")
                    .small()
                    .color(egui::Color32::from_rgb(230, 160, 40));
                if ui
                    .add(egui::Button::new(notice).small().frame(false))
                    .on_hover_text(warning.as_str())
                    .clicked()
                {
                    self.open_daemon_dialog();
                }
            }
        }
    }

    fn render_status(&mut self, ui: &mut egui::Ui) {
        if ui.available_width() < NARROW_STATUS_WIDTH {
            self.render_status_narrow(ui);
            return;
        }
        // The controls on the right are laid out first and keep their room;
        // what describes the port gets the rest and is cut off at its edge.
        // Laid out the other way round, a long port name, the match count and
        // a failure pushed past the controls, which were then drawn over them.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.checkbox(&mut self.auto_follow, "Auto-follow");
            ui.separator();
            render_zoom_control(ui);

            #[cfg(feature = "rest")]
            {
                ui.separator();
                let unavailable = self.rest_error.is_some() || self.rest.is_none();
                let label = rest_indicator_label(self.rest_state.as_ref(), unavailable);
                let colour = if unavailable {
                    egui::Color32::from_rgb(255, 180, 60)
                } else if self
                    .rest_state
                    .as_ref()
                    .is_some_and(|state| state.listening)
                {
                    egui::Color32::from_rgb(80, 200, 120)
                } else {
                    egui::Color32::from_rgb(160, 160, 160)
                };
                let hover_text = self.rest_error.as_ref().map_or_else(
                    || "Show and change the global REST API state".to_string(),
                    |error| format!("REST status unavailable: {error}"),
                );
                if ui
                    .add(egui::Button::new(egui::RichText::new(label).color(colour)).small())
                    .on_hover_text(hover_text)
                    .clicked()
                {
                    self.show_rest_dialog = true;
                    self.refresh_rest(ui.ctx(), true);
                }
            }

            self.render_daemon_controls(ui);

            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                ui.label(
                    egui::RichText::new(crate::demo::shown_name(&self.port_name))
                        .strong()
                        .color(egui::Color32::from_rgb(140, 200, 255)),
                );
                ui.label(
                    egui::RichText::new(format!("({})", self.shown_info()))
                        .color(egui::Color32::from_rgb(160, 160, 160)),
                );
                if let Some(remote) = &self.remote {
                    ui.separator();
                    ui.label(egui::RichText::new(format!("on {remote}")).strong())
                        .on_hover_text(
                            "The port belongs to the daemon of another machine, reached over SSH. \
                             This window shows a local copy of its newest lines.",
                        );
                }

                ui.separator();
                ui.label(format!("Lines: {}", self.lines.len()));

                if self.filter_active {
                    ui.separator();
                    ui.colored_label(
                        egui::Color32::from_rgb(255, 200, 100),
                        format!("Filtered: {} matches", self.filtered_indices.len()),
                    );
                }

                // Every action writes its failure to `settings_status`, not only
                // the settings dialog, which used to be the one place it showed.
                // A refused Disconnect or Break then changed nothing on screen and
                // looked like a dead button. Shown here while that dialog is
                // closed; a click dismisses it.
                let failure = self
                    .settings_status
                    .as_ref()
                    .filter(|(_, is_err)| *is_err && !self.show_settings_dialog)
                    .map(|(message, _)| message.clone());
                if let Some(message) = failure {
                    ui.separator();
                    let label = egui::Label::new(
                        egui::RichText::new(format!("⚠ {message}"))
                            .color(egui::Color32::from_rgb(255, 90, 90)),
                    )
                    .truncate()
                    .sense(egui::Sense::click());
                    // Bounded, so a long message is cut short rather than pushing
                    // the REST, zoom and follow controls off the bar.
                    let dismissed = ui
                        .scope(|ui| {
                            ui.set_max_width(360.0);
                            ui.add(label)
                                .on_hover_text(format!("{message}\n\nClick to dismiss"))
                                .clicked()
                        })
                        .inner;
                    if dismissed {
                        self.settings_status = None;
                    }
                }
            });
        });
    }

    /// The status bar of a narrow window, a phone held upright: the port, or
    /// the last failure, cut short to the room the controls on the right
    /// leave. Everything else the full bar shows is in the dialogs; the
    /// scale is a pinch away.
    fn render_status_narrow(&mut self, ui: &mut egui::Ui) {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.checkbox(&mut self.auto_follow, "Follow");
            self.render_daemon_controls(ui);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let failure = self
                    .settings_status
                    .as_ref()
                    .filter(|(_, is_err)| *is_err && !self.show_settings_dialog)
                    .map(|(message, _)| message.clone());
                if let Some(message) = failure {
                    let dismissed = ui
                        .add(
                            egui::Label::new(
                                egui::RichText::new(format!("\u{26a0} {message}"))
                                    .color(egui::Color32::from_rgb(255, 90, 90)),
                            )
                            .truncate()
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_text(format!("{message}\n\nTap to dismiss"))
                        .clicked();
                    if dismissed {
                        self.settings_status = None;
                    }
                } else {
                    let place = self
                        .remote
                        .as_ref()
                        .map_or_else(String::new, |remote| format!(" on {remote}"));
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "{}{place}",
                                crate::demo::shown_name(&self.port_name)
                            ))
                            .strong()
                            .color(egui::Color32::from_rgb(140, 200, 255)),
                        )
                        .truncate(),
                    )
                    .on_hover_text(format!(
                        "{} ({}){place}",
                        crate::demo::shown_name(&self.port_name),
                        self.shown_info()
                    ));
                }
            });
        });
    }

    /// Ask the daemon about itself and show the dialog (#114).
    fn open_daemon_dialog(&mut self) {
        self.show_daemon_dialog = true;
        self.daemon_status = None;
        self.ask_daemon(DaemonJob::Status { fill: true });
    }

    /// Send a request about the daemon itself; the answer arrives in a later
    /// frame. One at a time: the dialog shows one state.
    fn ask_daemon(&mut self, job: DaemonJob) {
        let Some(daemon) = self.daemon.clone() else {
            return;
        };
        if self.jobs.daemon.is_some() {
            return;
        }
        let request = match &job {
            DaemonJob::Status { .. } => crate::standalone::DaemonRequest::Status,
            DaemonJob::SetIdle { timeout, .. } => {
                crate::standalone::DaemonRequest::SetIdle(timeout.0.as_secs())
            }
        };
        self.daemon_status = Some(("Asking the daemon...".to_string(), false));
        self.jobs.daemon = Some((job, Background::spawn(move || daemon(request))));
    }

    /// Show what the daemon answered.
    fn finish_daemon(&mut self, job: DaemonJob, answer: DaemonReply) {
        match job {
            DaemonJob::Status { fill } => match answer {
                Ok(view) => {
                    if fill {
                        self.daemon_idle = IdleTimeout(std::time::Duration::from_secs(
                            view.lifecycle.idle_seconds,
                        ))
                        .to_string();
                    }
                    self.daemon_view = Some(view);
                    self.daemon_status = None;
                }
                Err(e) => {
                    self.daemon_view = None;
                    self.daemon_status = Some((format!("Daemon not reachable: {e}"), true));
                }
            },
            DaemonJob::SetIdle { timeout, save } => match answer {
                Ok(view) => {
                    self.daemon_view = Some(view);
                    self.save_daemon_idle(timeout, save);
                }
                Err(e) => {
                    self.daemon_status = Some((format!("Could not change it: {e}"), true));
                }
            },
        }
    }

    /// Apply the typed period to the running daemon, and save it if asked.
    fn apply_daemon_idle(&mut self, save: bool) {
        let timeout = match self.daemon_idle.trim().parse::<IdleTimeout>() {
            Ok(timeout) => timeout,
            Err(e) => {
                self.daemon_status = Some((e, true));
                return;
            }
        };
        self.ask_daemon(DaemonJob::SetIdle { timeout, save });
    }

    /// Report the period the daemon took, and save it if asked.
    fn save_daemon_idle(&mut self, timeout: IdleTimeout, save: bool) {
        if !save {
            self.daemon_status = Some((format!("{timeout} for the running daemon"), false));
            return;
        }
        let Some(path) = self.config_file.clone() else {
            self.daemon_status = Some(("No configuration file to save to".to_string(), true));
            return;
        };
        self.daemon_status = Some(
            match crate::config::save_daemon_settings(&path, Some(timeout), None) {
                Ok(()) => (format!("{timeout} saved to {}", path.display()), false),
                Err(e) => (e.to_string(), true),
            },
        );
    }

    fn save_on_quit(&mut self) {
        let Some(path) = self.config_file.clone() else {
            return;
        };
        if let Err(e) = crate::config::save_daemon_settings(&path, None, Some(self.on_quit)) {
            self.daemon_status = Some((e.to_string(), true));
        }
    }

    /// The idle period, what holds the daemon, and what quitting does.
    fn render_daemon_dialog(&mut self, ctx: &egui::Context) {
        let mut is_open = self.show_daemon_dialog;
        let mut close_requested = false;
        let (mut apply, mut save) = (false, false);
        let before = self.on_quit;

        egui::Window::new("Daemon")
            .open(&mut is_open)
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(FORM_WIDTH)
            .show(ctx, |ui| {
                ui.set_max_width(FORM_WIDTH.min(ui.available_width()));
                if let Some(view) = &self.daemon_view {
                    daemon_state_labels(ui, view);
                }
                if let Some(warning) = &self.build_warning {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(warning.trim_start_matches("warning: "))
                            .color(egui::Color32::from_rgb(230, 160, 40)),
                    );
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Idle period:").strong());
                    ui.add(
                        egui::TextEdit::singleline(&mut self.daemon_idle)
                            .hint_text("15m")
                            .desired_width(80.0),
                    );
                    ui.label(
                        egui::RichText::new("90s, 15m, 2h; 0 = never")
                            .size(11.0)
                            .color(egui::Color32::from_rgb(150, 150, 150)),
                    );
                });
                ui.horizontal(|ui| {
                    apply = ui.button("Apply now").clicked();
                    save = ui
                        .add_enabled(
                            self.config_file.is_some(),
                            egui::Button::new("Save as default"),
                        )
                        .clicked();
                });

                ui.add_space(8.0);
                ui.label(egui::RichText::new("When this window quits:").strong());
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.on_quit, crate::config::OnQuit::Ask, "Ask");
                    ui.radio_value(
                        &mut self.on_quit,
                        crate::config::OnQuit::Stop,
                        "Stop the daemon",
                    );
                    ui.radio_value(
                        &mut self.on_quit,
                        crate::config::OnQuit::Keep,
                        "Leave it running",
                    );
                });
                if let Some(path) = &self.config_file {
                    ui.label(
                        egui::RichText::new(format!("Saved to {}", path.display()))
                            .size(11.0)
                            .color(egui::Color32::from_rgb(150, 150, 150)),
                    );
                }

                if let Some((message, is_err)) = &self.daemon_status {
                    let colour = if *is_err {
                        egui::Color32::from_rgb(255, 90, 90)
                    } else {
                        egui::Color32::from_rgb(80, 220, 120)
                    };
                    ui.colored_label(colour, message);
                }

                ui.add_space(8.0);
                if ui.button("Close").clicked() {
                    close_requested = true;
                }
            });

        if apply || save {
            self.apply_daemon_idle(save);
        }
        if self.on_quit != before {
            self.save_on_quit();
        }
        self.show_daemon_dialog = is_open && !close_requested;
    }

    /// Ask the owning process to run a macro.
    fn run_macro(&mut self, name: &str) {
        self.request(&MonitorEvent::Macro {
            name: name.to_string(),
        });
        // A macro drives DTR and RTS itself, so what this window set before
        // no longer says what the lines are.
        self.forget_signal_lines();
    }

    /// Ask what the capture holds and open the question before it is emptied.
    fn open_clear_capture(&mut self) {
        use crate::standalone::CaptureRequest;
        let Some(control) = self.capture.clone() else {
            self.settings_status = Some((
                "No daemon behind this window, so the capture cannot be cleared from here."
                    .to_string(),
                true,
            ));
            return;
        };
        if self.jobs.summary.is_none() && self.clear_capture.is_none() {
            self.jobs.summary = Some(Background::spawn(move || control(CaptureRequest::Summary)));
        }
    }

    /// Open the question to clear, with the size the daemon reported.
    fn finish_summary(&mut self, answer: CaptureReply) {
        use crate::standalone::CaptureAnswer;
        let summary = match answer {
            Ok(CaptureAnswer::Summary { lines, bytes }) => Ok((lines, bytes)),
            Ok(_) => Err("unexpected answer from the daemon".to_string()),
            Err(e) => Err(e),
        };
        self.clear_capture = Some(ClearCaptureQuestion {
            summary,
            archive: true,
        });
    }

    /// Cmd+F puts the cursor in the filter field. On macOS the menu item gets
    /// the key first and reports it as a request; elsewhere, and in a window
    /// the menu does not reach, the shortcut itself arrives here.
    fn poll_filter_shortcut(&mut self, ui: &egui::Ui) {
        if take_menu_request_here(ui.ctx(), MenuRequest::FocusFilter)
            || ui.input(filter_shortcut_pressed)
        {
            self.focus_filter = true;
        }
    }

    /// Cmd+L puts the cursor in the send field and Cmd+Y opens the send
    /// history; on macOS both come from the Edit menu. From the terminal view
    /// either returns to the lines, where the send field is.
    fn poll_input_shortcuts(&mut self, ui: &egui::Ui) {
        let apple = ui.ctx().os().is_mac();
        // Where Ctrl is the command key, the terminal needs Ctrl+L and
        // Ctrl+H for the device while it holds the keyboard.
        let free = !self.terminal_focused || apple;
        if take_menu_request_here(ui.ctx(), MenuRequest::FocusInput)
            || (free && ui.input(input_shortcut_pressed))
        {
            self.leave_terminal_view();
            self.history_popup = None;
            self.focus_input = true;
        }
        if take_menu_request_here(ui.ctx(), MenuRequest::SendHistory)
            || (free && ui.input(|i| history_shortcut_pressed(i, apple)))
        {
            self.leave_terminal_view();
            self.toggle_history_popup();
        }
    }

    /// Back from the terminal view to the lines, giving up the keyboard.
    fn leave_terminal_view(&mut self) {
        if !self.terminal_view {
            return;
        }
        self.terminal_view = false;
        self.terminal_focused = false;
        if let Some(link) = self.terminal_link() {
            link.set_active(false);
        }
    }

    /// Open the send history, or close it when it is open.
    fn toggle_history_popup(&mut self) {
        if self.history_popup.take().is_some() {
            self.focus_input = true;
            return;
        }
        let (entries, error) = match self.storage.load_send_history_entries(HISTORY_LIST_LIMIT) {
            Ok(entries) => (entries, None),
            Err(e) => (
                Vec::new(),
                Some(format!("Cannot read the send history: {e}")),
            ),
        };
        self.history_popup = Some(HistoryPopup {
            query: String::new(),
            entries,
            selected: 0,
            focus_query: true,
            confirm_clear: false,
            error,
        });
    }

    /// The send history above the send field: a search field, the matching
    /// commands newest first, and the keys to pick one.
    fn render_history_popup(&mut self, ctx: &egui::Context) {
        let Some(anchor) = self.input_rect else {
            return;
        };
        if self.terminal_view {
            self.history_popup = None;
            return;
        }
        let apple = ctx.os().is_mac();
        let touch = ctx.input(egui::InputState::any_touches) || cfg!(target_os = "ios");
        let view_key = self.view_key();
        let Some(popup) = self.history_popup.as_mut() else {
            return;
        };

        let query = crate::send_history::Query::parse(&popup.query);
        let matches = crate::send_history::matching(&popup.entries, &query);
        popup.selected = popup.selected.min(matches.len().saturating_sub(1));
        let mut action = history_keys(ctx, popup, &matches);

        let width = anchor.width().clamp(280.0, 640.0);
        let shown = egui::Area::new(egui::Id::unique(format!("send_history_{view_key}")))
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::LEFT_BOTTOM)
            .fixed_pos(anchor.left_top() - egui::vec2(0.0, 6.0))
            .constrain(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(width);
                    let query_id = egui::Id::unique(format!("send_history_query_{view_key}"));
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut popup.query)
                            .id(query_id)
                            .desired_width(f32::INFINITY)
                            .hint_text("Search the send history (re: for a regular expression)"),
                    );
                    if std::mem::take(&mut popup.focus_query) {
                        field.request_focus();
                    }
                    if field.changed() {
                        popup.selected = 0;
                    }
                    let red = egui::Color32::from_rgb(255, 120, 100);
                    if let crate::send_history::Query::Invalid(reason) = &query {
                        ui.colored_label(red, reason);
                    }
                    if let Some(error) = &popup.error {
                        ui.colored_label(red, error);
                    }
                    egui::ScrollArea::vertical()
                        .max_height(if touch { 420.0 } else { 300.0 })
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if let Some(chosen) = history_rows(ui, popup, &matches, touch) {
                                action = Some(chosen);
                            }
                        });
                    ui.separator();
                    if let Some(chosen) = history_footer(ui, popup, apple) {
                        action = Some(chosen);
                    }
                });
            });

        // A click outside closes the list, except on its own button, which
        // closes it by itself.
        let on_button = ctx
            .pointer_interact_pos()
            .zip(self.history_button_rect)
            .is_some_and(|(pos, rect)| rect.contains(pos));
        if action.is_none() && shown.response.clicked_elsewhere() && !on_button {
            action = Some(HistoryAction::Close);
        }
        if let Some(action) = action {
            self.apply_history_action(action);
        }
    }

    /// Carry out what the send history list asked for.
    fn apply_history_action(&mut self, action: HistoryAction) {
        match action {
            HistoryAction::Close => {
                self.history_popup = None;
                self.focus_input = true;
            }
            HistoryAction::Take(command) => {
                self.history_popup = None;
                self.input = command;
                self.history_idx = None;
                self.focus_input = true;
            }
            HistoryAction::Send(command) => {
                self.history_popup = None;
                self.input = command;
                self.history_idx = None;
                self.send_input();
                self.focus_input = true;
            }
            HistoryAction::Delete(command) => {
                let result = self.storage.delete_send_history_command(&command);
                self.history.retain(|c| *c != command);
                self.history_idx = None;
                if let Some(popup) = self.history_popup.as_mut() {
                    popup.entries.retain(|e| e.command != command);
                    popup.error = result
                        .err()
                        .map(|e| format!("Cannot delete from the send history: {e}"));
                    popup.focus_query = true;
                }
            }
            HistoryAction::Clear => {
                let result = self.storage.clear_send_history();
                self.history.clear();
                self.history_idx = None;
                if let Some(popup) = self.history_popup.as_mut() {
                    popup.entries.clear();
                    popup.confirm_clear = false;
                    popup.error = result
                        .err()
                        .map(|e| format!("Cannot clear the send history: {e}"));
                    popup.focus_query = true;
                }
            }
        }
    }

    /// The questions asked before the capture, or lines of it, are deleted.
    fn render_capture_questions(&mut self, ctx: &egui::Context) {
        if self.clear_capture.is_some() {
            self.render_clear_capture(ctx);
        }
        if self.delete_lines.is_some() {
            self.render_delete_lines(ctx);
        }
    }

    /// Count what a deletion around a line would take and open the question.
    fn open_delete_lines(&mut self, side: crate::standalone::LineSide, anchor: String) {
        use crate::standalone::{CaptureRequest, LineSide};
        let Some(control) = self.capture.clone() else {
            self.settings_status = Some((
                "No daemon behind this window, so lines cannot be deleted from here.".to_string(),
                true,
            ));
            return;
        };
        let through = match side {
            LineSide::Below(_) if self.last_id != i64::MAX => Some(self.last_id),
            _ => None,
        };
        if self.jobs.count.is_some() || self.delete_lines.is_some() {
            return;
        }
        let answer = Background::spawn(move || {
            control(CaptureRequest::Delete {
                side,
                through,
                archive: false,
                dry_run: true,
            })
        });
        self.jobs.count = Some(PendingCount {
            side,
            through,
            anchor,
            answer,
        });
    }

    /// Open the question to delete, with the count the daemon reported.
    fn finish_count(&mut self, pending: PendingCount, answer: CaptureReply) {
        use crate::standalone::CaptureAnswer;
        let PendingCount {
            side,
            through,
            anchor,
            ..
        } = pending;
        let count = match answer {
            Ok(CaptureAnswer::Deleted { lines, .. }) => Ok(lines),
            Ok(_) => Err("unexpected answer from the daemon".to_string()),
            Err(e) => Err(e),
        };
        self.delete_lines = Some(DeleteLinesQuestion {
            side,
            through,
            anchor,
            count,
            archive: true,
        });
    }

    /// Close the question without deleting anything.
    fn cancel_delete_lines(&mut self) {
        self.delete_lines = None;
    }

    /// Delete the lines, take them off the screen, and say what happened. A
    /// failure is reported and the display is left alone.
    fn confirm_delete_lines(&mut self) {
        use crate::standalone::CaptureRequest;
        let Some(question) = self.delete_lines.take() else {
            return;
        };
        let (side, through) = (question.side, question.through);
        self.start_capture_job(
            CaptureRequest::Delete {
                side,
                through,
                archive: question.archive,
                dry_run: false,
            },
            CaptureJobKind::Delete { side, through },
            "Deleting the lines...",
        );
    }

    /// Take the deleted lines off the screen, and say what happened. A
    /// failure is reported and the display is left alone.
    fn finish_delete_lines(
        &mut self,
        side: crate::standalone::LineSide,
        through: Option<i64>,
        answer: Result<crate::standalone::CaptureAnswer, String>,
    ) {
        use crate::standalone::{CaptureAnswer, LineSide};
        match answer {
            Ok(CaptureAnswer::Deleted { lines, archive, .. }) => {
                self.lines.retain(|line| {
                    line.id.is_none_or(|id| match side {
                        LineSide::Above(line_id) => id >= line_id,
                        LineSide::Below(line_id) => {
                            id <= line_id || through.is_some_and(|last| id > last)
                        }
                    })
                });
                self.rebuild_filter();
                let copy = archive
                    .as_ref()
                    .map_or_else(String::new, |path| format!(", copy in {path}"));
                self.settings_status = Some((format!("Deleted {lines} lines{copy}"), false));
            }
            Ok(_) => {
                self.settings_status =
                    Some(("unexpected answer from the daemon".to_string(), true));
            }
            Err(e) => {
                self.settings_status = Some((format!("Deleting the lines failed: {e}"), true));
            }
        }
    }

    /// The question before lines are deleted. Cancel has the focus, so Enter
    /// deletes nothing.
    fn render_delete_lines(&mut self, ctx: &egui::Context) {
        let Some(question) = self.delete_lines.as_mut() else {
            return;
        };
        let mut confirm = false;
        let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        let deletable = matches!(question.count, Ok(count) if count > 0);
        let (side_word, other) = match question.side {
            crate::standalone::LineSide::Above(_) => ("above", "below"),
            crate::standalone::LineSide::Below(_) => ("below", "above"),
        };
        egui::Window::new(format!("Delete lines — {}", self.port_name))
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(FORM_WIDTH)
            .show(ctx, |ui| {
                ui.set_max_width(FORM_WIDTH.min(ui.available_width()));
                match &question.count {
                    Ok(0) => {
                        ui.label(format!("There are no lines {side_word} this one."));
                    }
                    Ok(count) => {
                        ui.label(
                            egui::RichText::new(format!(
                                "Delete the {count} lines {side_word} this one?"
                            ))
                            .strong(),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(&question.anchor)
                                .monospace()
                                .color(ui.visuals().weak_text_color()),
                        );
                        ui.add_space(4.0);
                        ui.label(format!(
                            "That line and the lines {other} it stay. Once deleted, the \
                             lines can only come back from the copy."
                        ));
                    }
                    Err(e) => {
                        ui.colored_label(
                            egui::Color32::from_rgb(255, 120, 100),
                            format!("The lines could not be counted: {e}"),
                        );
                    }
                }
                ui.add_space(8.0);
                ui.add_enabled(
                    deletable,
                    egui::Checkbox::new(
                        &mut question.archive,
                        "Copy the capture to the archive folder first (recommended)",
                    ),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let cancel_button = ui.button("Cancel");
                    if !ui.memory(|m| m.focused().is_some()) {
                        cancel_button.request_focus();
                    }
                    if cancel_button.clicked() {
                        cancel = true;
                    }
                    let delete = egui::Button::new(
                        egui::RichText::new("Delete lines").color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(180, 50, 50));
                    if ui.add_enabled(deletable, delete).clicked() {
                        confirm = true;
                    }
                });
            });
        if cancel {
            self.cancel_delete_lines();
        } else if confirm {
            self.confirm_delete_lines();
        }
    }

    /// Close the question without deleting anything.
    /// Hand a clear or delete to a worker thread.
    ///
    /// With a copy kept, the daemon first writes the whole capture to a file,
    /// which takes seconds on a large one, longer over SSH. Waited for on the
    /// frame thread, every window of the app froze for that time.
    fn start_capture_job(
        &mut self,
        request: crate::standalone::CaptureRequest,
        kind: CaptureJobKind,
        busy: &str,
    ) {
        let Some(control) = self.capture.clone() else {
            return;
        };
        if self.capture_job.is_some() {
            self.settings_status =
                Some(("The daemon is still busy with the last one".into(), true));
            return;
        }
        let (tx, answer) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("devserial-capture".into())
            .spawn(move || {
                let _ = tx.send(control(request));
            });
        match spawned {
            Ok(_) => {
                self.capture_job = Some(CaptureJob { kind, answer });
                self.settings_status = Some((busy.to_string(), false));
            }
            Err(e) => {
                self.settings_status = Some((format!("Could not ask the daemon: {e}"), true));
            }
        }
    }

    /// Apply every daemon call of this window that has an answer; called
    /// every frame.
    fn poll_jobs(&mut self, ctx: &egui::Context) {
        let mut waiting = false;
        if let Some((connect, job)) = &self.jobs.toggle {
            match job.poll() {
                Some(outcome) => {
                    let connect = *connect;
                    self.jobs.toggle = None;
                    self.finish_toggle(connect, outcome.unwrap_or_else(Err));
                }
                None => waiting = true,
            }
        }
        if let Some(job) = &self.jobs.summary {
            match job.poll() {
                Some(answer) => {
                    self.jobs.summary = None;
                    self.finish_summary(answer.unwrap_or_else(Err));
                }
                None => waiting = true,
            }
        }
        if let Some(pending) = &self.jobs.count {
            match pending.answer.poll() {
                Some(answer) => {
                    let pending = self.jobs.count.take().expect("checked above");
                    self.finish_count(pending, answer.unwrap_or_else(Err));
                }
                None => waiting = true,
            }
        }
        if let Some((_, job)) = &self.jobs.daemon {
            match job.poll() {
                Some(answer) => {
                    let (job, _) = self.jobs.daemon.take().expect("checked above");
                    self.finish_daemon(job, answer.unwrap_or_else(Err));
                }
                None => waiting = true,
            }
        }
        self.poll_capture_job(ctx);
        if waiting {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    /// Apply a clear or delete that has ended.
    fn poll_capture_job(&mut self, ctx: &egui::Context) {
        let Some(job) = self.capture_job.as_ref() else {
            return;
        };
        let answer = match job.answer.try_recv() {
            Ok(answer) => answer,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("the request ended without an answer".to_string())
            }
        };
        let kind = job.kind;
        self.capture_job = None;
        match kind {
            CaptureJobKind::Clear => self.finish_clear_capture(answer),
            CaptureJobKind::Delete { side, through } => {
                self.finish_delete_lines(side, through, answer);
            }
        }
    }

    fn cancel_clear_capture(&mut self) {
        self.clear_capture = None;
    }

    /// Empty the capture, and show what happened. The question is closed
    /// either way; a failure is reported in the status line.
    fn confirm_clear_capture(&mut self) {
        use crate::standalone::CaptureRequest;
        let Some(question) = self.clear_capture.take() else {
            return;
        };
        self.start_capture_job(
            CaptureRequest::Clear {
                archive: question.archive,
            },
            CaptureJobKind::Clear,
            "Clearing the capture...",
        );
    }

    /// Empty the display after the capture was cleared, and say what
    /// happened; a failure leaves the display alone.
    fn finish_clear_capture(&mut self, answer: Result<crate::standalone::CaptureAnswer, String>) {
        use crate::standalone::CaptureAnswer;
        match answer {
            Ok(CaptureAnswer::Cleared { lines, archive }) => {
                self.lines.clear();
                self.filtered_indices.clear();
                let copy = archive
                    .as_ref()
                    .map_or_else(String::new, |path| format!(", copy in {path}"));
                self.note(&format!("━━━ CAPTURE CLEARED ({lines} lines{copy}) ━━━"));
                self.settings_status = Some((format!("Cleared {lines} lines{copy}"), false));
            }
            Ok(_) => {
                self.settings_status =
                    Some(("unexpected answer from the daemon".to_string(), true));
            }
            Err(e) => {
                self.settings_status = Some((format!("Clearing the capture failed: {e}"), true));
            }
        }
    }

    /// The question before the capture is emptied. Cancel has the focus, so
    /// Enter does not delete anything; deleting takes a click on its button.
    fn render_clear_capture(&mut self, ctx: &egui::Context) {
        let Some(question) = self.clear_capture.as_mut() else {
            return;
        };
        let mut confirm = false;
        let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        let deletable = matches!(question.summary, Ok((lines, _)) if lines > 0);
        egui::Window::new(format!("Clear capture — {}", self.port_name))
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(FORM_WIDTH)
            .show(ctx, |ui| {
                ui.set_max_width(FORM_WIDTH.min(ui.available_width()));
                match &question.summary {
                    Ok((0, _)) => {
                        ui.label("The capture of this port is empty.");
                    }
                    Ok((lines, bytes)) => {
                        ui.label(
                            egui::RichText::new(format!(
                                "Delete all {lines} lines ({} KiB) from the capture of {}?",
                                bytes.div_ceil(1024),
                                self.port_name
                            ))
                            .strong(),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            "The capture is the record of what the device sent. Once \
                             deleted it can only come back from the copy.",
                        );
                    }
                    Err(e) => {
                        ui.colored_label(
                            egui::Color32::from_rgb(255, 120, 100),
                            format!("The capture could not be read: {e}"),
                        );
                    }
                }
                ui.add_space(8.0);
                ui.add_enabled(
                    deletable,
                    egui::Checkbox::new(
                        &mut question.archive,
                        "Copy it to the archive folder first (recommended)",
                    ),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let cancel_button = ui.button("Cancel");
                    if !ui.memory(|m| m.focused().is_some()) {
                        cancel_button.request_focus();
                    }
                    if cancel_button.clicked() {
                        cancel = true;
                    }
                    let delete = egui::Button::new(
                        egui::RichText::new("Clear capture").color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(180, 50, 50));
                    if ui.add_enabled(deletable, delete).clicked() {
                        confirm = true;
                    }
                });
            });
        if cancel {
            self.cancel_clear_capture();
        } else if confirm {
            self.confirm_clear_capture();
        }
    }

    /// Start a transfer without holding up the window for it.
    fn start_transfer(&mut self, send: bool, path: String) {
        if !self.ready_to_send() {
            self.transfer_status = Some("Reconnect before starting a transfer.".to_owned());
            return;
        }
        let protocol = self.transfer_proto;
        let Some(transfer) = self.transfer.clone() else {
            // A window another program opened reports the wish to it.
            let event = if send {
                MonitorEvent::SendFile { path, protocol }
            } else {
                MonitorEvent::ReceiveFile {
                    dir: path,
                    protocol,
                }
            };
            if let Err(e) = self.send_event(&event) {
                self.transfer_status = Some(format!("Transfer failed: {e}"));
            }
            return;
        };
        // A daemon on another machine reads the path there, where neither
        // the sandbox nor the container of this one means anything.
        let staging = (crate::paths::in_app_sandbox() && self.remote.is_none())
            .then(crate::staging::staging_root);
        let (answer, running) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = answer.send(run_transfer(
                &transfer,
                send,
                &path,
                protocol,
                staging.as_deref(),
            ));
        });
        self.transfer_running = Some(running);
    }

    /// Take the answer of a running transfer once it is there.
    fn poll_transfer(&mut self, ctx: &egui::Context) {
        let Some(running) = &self.transfer_running else {
            return;
        };
        let outcome = match running.try_recv() {
            Ok(outcome) => outcome,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("the transfer ended without an answer".to_string())
            }
        };
        self.transfer_running = None;
        self.transfer_status = Some(match outcome {
            Ok(summary) => format!("Transfer finished: {summary}"),
            Err(e) => format!("Transfer failed: {e}"),
        });
    }

    /// The lines are no longer known to be what this window set: a macro ran,
    /// or the port was opened again, which sets them as the system does.
    const fn forget_signal_lines(&mut self) {
        self.dtr_state = SignalLine::Unknown;
        self.rts_state = SignalLine::Unknown;
    }

    /// Send an event and surface a failure in the status line.
    fn request(&mut self, event: &MonitorEvent) {
        if let Err(e) = self.send_event(event) {
            self.settings_status = Some((e, true));
        }
    }

    /// Report a user action to whoever can carry it out.
    ///
    /// A window with a session sends the action to the daemon; one the MCP
    /// server spawned forwards the typed event over stdout. Before there was
    /// an action path, the first case simply returned an error, so Break, DTR,
    /// RTS and the macro buttons were dead in `devserial gui`.
    fn send_event(&self, event: &MonitorEvent) -> Result<(), String> {
        if !self.ready_to_send() && !matches!(event, MonitorEvent::Reconfigure { .. }) {
            return Err("Reconnect before sending a device command.".to_owned());
        }
        if let Some(act) = self.action.as_ref()
            && let Some(action) = port_action_of(event)
        {
            return act(&action);
        }
        if self.writer.is_some() {
            return Err("this window has no action path for that".to_string());
        }
        let line = event.encode().map_err(|e| e.to_string())?;
        let mut out = std::io::stdout().lock();
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
        out.flush().map_err(|e| e.to_string())
    }

    /// A payload as the buffer shows it, with control codes interpreted or
    /// spelled out.
    fn shown_payload<'a>(&self, payload: &'a str) -> std::borrow::Cow<'a, str> {
        if self.control_codes {
            crate::control::interpret(payload)
        } else {
            crate::control::visible(payload)
        }
    }

    /// The text the port received since its last delimiter, as a row.
    fn open_line(&self) -> Option<DisplayLine> {
        let watch = self.keepalive.as_ref()?.open_line();
        let open = watch.borrow().clone()?;
        Some(DisplayLine {
            timestamp: crate::export::format_time_of_day(open.timestamp_ns),
            timestamp_ns: open.timestamp_ns,
            payload: open.payload,
            is_sent: false,
            id: None,
        })
    }

    fn send_input(&mut self) {
        if !self.ready_to_send() {
            self.settings_status = Some((
                "Send cancelled. Check the connection, then send again.".into(),
                true,
            ));
            return;
        }
        // What was typed goes out as typed, leading and trailing spaces
        // included, as in the terminal UI. Only hex detection looks at the
        // trimmed text, so " 0x41" still reads as hex.
        let input = self.input.clone();

        // The answer to a password prompt is sent, but not remembered and
        // not shown.
        let secret = self.awaits_secret();
        // An empty line is sent too: Enter alone answers a prompt, wakes a
        // console or accepts a default, and sends just the line ending. It is
        // not worth a place in the history.
        if !input.trim().is_empty()
            && !secret
            && self.history.last().is_none_or(|last| *last != input)
        {
            self.history.push(input.clone());
            self.storage.append_send_history(&input).ok();
        }
        self.history_idx = None;
        self.history_draft.clear();

        let data = if crate::hex::has_prefix(input.trim()) {
            match crate::hex::decode(input.trim()) {
                Ok(bytes) => bytes,
                Err(e) => {
                    self.settings_status = Some((format!("Invalid hex input: {e}"), true));
                    return;
                }
            }
        } else {
            let mut bytes = input.as_bytes().to_vec();
            bytes.extend_from_slice(self.line_ending.suffix());
            bytes
        };

        // Windows that own the port write directly; the others report the
        // action to the process that does.
        if let Some(ref port) = self.writer {
            if let Ok(mut port) = port.lock() {
                let _ = port.write_all(&data);
                let _ = port.flush();
            }
        } else if let Err(e) = self.send_event(&MonitorEvent::Write {
            hex: crate::hex::encode(&data),
        }) {
            self.settings_status = Some((e, true));
            return;
        }

        let timestamp_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        self.push_display_line(DisplayLine {
            timestamp: crate::export::now_time_of_day(),
            timestamp_ns,
            payload: if secret {
                "\u{2022}".repeat(input.chars().count())
            } else {
                input
            },
            is_sent: true,
            id: None,
        });
        if self.filter_active {
            self.rebuild_filter();
        }

        self.input.clear();
    }

    /// Whether the device asks for a password or another secret: in the
    /// open line, where a prompt without a line ending stays, or else in the
    /// last line this window received.
    fn awaits_secret(&self) -> bool {
        let asks = |line: &DisplayLine| crate::send_history::asks_for_secret(&line.payload);
        self.open_line().map_or_else(
            || {
                self.lines
                    .iter()
                    .rev()
                    .find(|line| !line.is_sent)
                    .is_some_and(asks)
            },
            |open| asks(&open),
        )
    }

    fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        match self.history_idx {
            None => {
                self.history_draft = self.input.clone();
                self.history_idx = Some(self.history.len() - 1);
                self.input.clone_from(&self.history[self.history.len() - 1]);
            }
            Some(0) => {}
            Some(idx) => {
                self.history_idx = Some(idx - 1);
                self.input.clone_from(&self.history[idx - 1]);
            }
        }
    }

    fn history_down(&mut self) {
        match self.history_idx {
            None => {}
            Some(idx) => {
                if idx + 1 >= self.history.len() {
                    self.history_idx = None;
                    self.input.clone_from(&self.history_draft);
                } else {
                    self.history_idx = Some(idx + 1);
                    self.input.clone_from(&self.history[idx + 1]);
                }
            }
        }
    }

    /// Add the last `count` lines to the filter result, if they match.
    ///
    /// New lines are only appended, so the lines already judged keep their
    /// verdict; judging all of them again in every frame that brought one
    /// line cost a lowercase copy of up to 100,000 lines.
    fn filter_new_lines(&mut self, count: usize) {
        if !self.filter_active || self.filter.is_empty() {
            return;
        }
        let matcher = LineFilter::new(&self.filter);
        let start = self.lines.len().saturating_sub(count);
        self.filtered_indices.extend(
            self.lines
                .iter()
                .enumerate()
                .skip(start)
                .filter(|(_, line)| matcher.matches(&line.payload))
                .map(|(idx, _)| idx),
        );
    }

    fn rebuild_filter(&mut self) {
        if !self.filter_active || self.filter.is_empty() {
            self.filtered_indices.clear();
            return;
        }

        let matcher = LineFilter::new(&self.filter);
        self.filtered_indices = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| matcher.matches(&line.payload))
            .map(|(idx, _)| idx)
            .collect();
    }
}

#[cfg(test)]
impl PortMonitorState {
    /// Wait for every daemon call of the window and apply it, as frames
    /// would.
    pub(crate) fn wait_for_jobs(&mut self) {
        let ctx = egui::Context::default();
        let busy = |m: &Self| {
            m.capture_job.is_some()
                || m.jobs.toggle.is_some()
                || m.jobs.summary.is_some()
                || m.jobs.count.is_some()
                || m.jobs.daemon.is_some()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while busy(self) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
            self.poll_jobs(&ctx);
        }
        assert!(!busy(self), "a daemon call did not end");
    }
}

#[cfg(test)]
impl MultiMonitorApp {
    /// Wait for the daemon call of a quit and carry on with it.
    fn wait_for_quit(&mut self) {
        let ctx = egui::Context::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while self.quit_pending.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
            self.poll_quit(&ctx);
        }
        assert!(self.quit_pending.is_none(), "the quit call did not end");
    }
}

/// What the daemon answered about the capture.
type CaptureReply = Result<crate::standalone::CaptureAnswer, String>;

/// A call made on a worker thread, whose answer the frame loop picks up.
///
/// Every request to the daemon is a round trip over a socket, and over SSH a
/// noticeable one. Made on the frame thread, it froze every window of the
/// app until the answer came.
struct Background<T> {
    answer: std::sync::mpsc::Receiver<T>,
}

impl<T: Send + 'static> Background<T> {
    fn spawn(call: impl FnOnce() -> T + Send + 'static) -> Self {
        let (tx, answer) = std::sync::mpsc::channel();
        // If no thread can be started, the sender is dropped with the
        // closure, and `poll` reports the call as lost.
        let _ = std::thread::Builder::new()
            .name("devserial-daemon-call".into())
            .spawn(move || {
                let _ = tx.send(call());
            });
        Self { answer }
    }

    /// `None` while the call runs; then its answer, or an error when the
    /// worker ended without one.
    fn poll(&self) -> Option<Result<T, String>> {
        match self.answer.try_recv() {
            Ok(answer) => Some(Ok(answer)),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("the request ended without an answer".to_string()))
            }
        }
    }
}

/// Daemon calls of one window that are on their way.
#[derive(Default)]
struct WindowJobs {
    /// A connect or disconnect, and which of the two it is.
    toggle: Option<(bool, Background<Result<(), String>>)>,
    /// The size of the capture, read before the question to clear it opens.
    summary: Option<Background<CaptureReply>>,
    /// The count of lines a deletion would take, read before its question.
    count: Option<PendingCount>,
    /// A question to the daemon about itself, or a change of its period.
    daemon: Option<(DaemonJob, Background<DaemonReply>)>,
}

/// A daemon call made on quit.
struct QuitPending {
    window: usize,
    step: QuitStep,
    answer: Background<DaemonReply>,
}

/// What a quit asked the daemon for.
#[derive(Clone, Copy)]
enum QuitStep {
    /// Stop it, as configured or as answered.
    Stop,
    /// Its state, for the question whether to stop it.
    Ask,
}

/// What the daemon answered about itself.
type DaemonReply = Result<crate::standalone::DaemonView, String>;

/// What a [`WindowJobs::daemon`] call was for.
#[derive(Clone, Copy)]
enum DaemonJob {
    /// Its state, for the dialog; `fill` also puts its period in the field.
    Status { fill: bool },
    /// A new idle period, and whether to save it once the daemon took it.
    SetIdle { timeout: IdleTimeout, save: bool },
}

/// A count of lines to delete on its way, with what its question needs.
struct PendingCount {
    side: crate::standalone::LineSide,
    through: Option<i64>,
    anchor: String,
    answer: Background<CaptureReply>,
}

/// A clear or delete running on a worker thread.
struct CaptureJob {
    kind: CaptureJobKind,
    answer: std::sync::mpsc::Receiver<Result<crate::standalone::CaptureAnswer, String>>,
}

/// What to do with the screen once a [`CaptureJob`] has an answer.
#[derive(Clone, Copy)]
enum CaptureJobKind {
    Clear,
    Delete {
        side: crate::standalone::LineSide,
        through: Option<i64>,
    },
}

/// The filter text as a matcher: `/pattern/` is a regular expression, anything
/// else a case-insensitive substring. One type for stored lines and the open
/// line, so both are judged the same way.
struct LineFilter {
    regex: Option<regex::Regex>,
    lower: String,
}

impl LineFilter {
    fn new(filter: &str) -> Self {
        let is_regex = filter.starts_with('/') && filter.ends_with('/') && filter.len() > 2;
        Self {
            // An invalid pattern falls back to the substring match, as before.
            regex: if is_regex {
                regex::Regex::new(&filter[1..filter.len() - 1]).ok()
            } else {
                None
            },
            lower: filter.to_lowercase(),
        }
    }

    fn matches(&self, payload: &str) -> bool {
        self.regex.as_ref().map_or_else(
            || payload.to_lowercase().contains(&self.lower),
            |r| r.is_match(payload),
        )
    }
}

// --- Helpers ---

fn colorize_label(text: &str, enabled: bool, dark_mode: bool) -> egui::RichText {
    let rich = egui::RichText::new(text).monospace();
    let tone = color::classify(text);
    if enabled && tone != Tone::Plain {
        rich.color(tone_color(tone, dark_mode))
    } else {
        rich.strong()
    }
}

/// A line coloured by the device, laid out as egui draws it.
///
/// Bold has no monospace face of its own here, so it is drawn the way
/// terminals traditionally do: in the strong text colour, and with the bright
/// variant of the eight basic colours.
/// One row of the terminal as segments, its spans placed at their columns.
fn terminal_segments(spans: &[crate::terminal::TermSpan]) -> Vec<crate::control::Segment> {
    let mut out = Vec::with_capacity(spans.len() * 2);
    let mut col = 0usize;
    for span in spans {
        let at = usize::from(span.col);
        if at > col {
            out.push(crate::control::Segment {
                text: " ".repeat(at - col),
                style: crate::control::Style::default(),
            });
            col = at;
        }
        col += span.text.chars().count();
        out.push(crate::control::Segment {
            text: span.text.clone(),
            style: span.style.into(),
        });
    }
    out
}

/// What the keys of one frame send to the device.
///
/// Where Ctrl is the command key, egui turns Ctrl+C and Ctrl+X into copy and
/// cut before they arrive as keys; they are turned back here. A paste is sent
/// as typed text.
fn terminal_input(events: &[egui::Event]) -> Vec<crate::terminal::TermInput> {
    use crate::terminal::{KeyCode as Code, TermInput, TermKey};
    let ctrl_key = |c: char| TermInput::Key {
        key: TermKey {
            ctrl: true,
            ..TermKey::plain(Code::Char(c))
        },
        repeat: None,
    };
    let mut out = Vec::new();
    for event in events {
        match event {
            egui::Event::Text(text) | egui::Event::Paste(text) => {
                out.push(TermInput::Text(text.clone()));
            }
            egui::Event::Copy if !cfg!(target_os = "macos") => out.push(ctrl_key('c')),
            egui::Event::Cut if !cfg!(target_os = "macos") => out.push(ctrl_key('x')),
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                if let Some(input) = terminal_key(*key, *modifiers) {
                    out.push(input);
                }
            }
            _ => {}
        }
    }
    out
}

/// A key pressed in the terminal view, unless it arrives as text instead.
fn terminal_key(key: egui::Key, modifiers: egui::Modifiers) -> Option<crate::terminal::TermInput> {
    use crate::terminal::{KeyCode as Code, TermInput, TermKey};
    let named = match key {
        egui::Key::Enter => Some(Code::Enter),
        egui::Key::Tab => Some(Code::Tab),
        egui::Key::Backspace => Some(Code::Backspace),
        egui::Key::Escape => Some(Code::Escape),
        egui::Key::ArrowUp => Some(Code::Up),
        egui::Key::ArrowDown => Some(Code::Down),
        egui::Key::ArrowLeft => Some(Code::Left),
        egui::Key::ArrowRight => Some(Code::Right),
        egui::Key::Home => Some(Code::Home),
        egui::Key::End => Some(Code::End),
        egui::Key::PageUp => Some(Code::PageUp),
        egui::Key::PageDown => Some(Code::PageDown),
        egui::Key::Insert => Some(Code::Insert),
        egui::Key::Delete => Some(Code::Delete),
        egui::Key::F1 => Some(Code::F(1)),
        egui::Key::F2 => Some(Code::F(2)),
        egui::Key::F3 => Some(Code::F(3)),
        egui::Key::F4 => Some(Code::F(4)),
        egui::Key::F5 => Some(Code::F(5)),
        egui::Key::F6 => Some(Code::F(6)),
        egui::Key::F7 => Some(Code::F(7)),
        egui::Key::F8 => Some(Code::F(8)),
        egui::Key::F9 => Some(Code::F(9)),
        egui::Key::F10 => Some(Code::F(10)),
        egui::Key::F11 => Some(Code::F(11)),
        egui::Key::F12 => Some(Code::F(12)),
        _ => None,
    };
    let code = match named {
        Some(code) => code,
        // A character with Ctrl arrives as a key and no text; without Ctrl
        // it arrives as text, which is sent as such.
        None if modifiers.ctrl => {
            let name = key.symbol_or_name();
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Code::Char(c.to_ascii_lowercase()),
                _ => return None,
            }
        }
        None => return None,
    };
    Some(TermInput::Key {
        key: TermKey {
            code,
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            shift: modifiers.shift,
        },
        repeat: None,
    })
}

fn sgr_job(
    segments: &[crate::control::Segment],
    visuals: &egui::Visuals,
    font_id: &egui::FontId,
) -> egui::text::LayoutJob {
    use crate::control::Color;

    let to_color = |c: Color| {
        let (r, g, b) = c.rgb();
        egui::Color32::from_rgb(r, g, b)
    };
    let mut job = egui::text::LayoutJob::default();
    for segment in segments {
        let style = segment.style;
        let fg = match style.fg {
            Some(Color::Indexed(i)) if style.bold && i < 8 => to_color(Color::Indexed(i + 8)),
            Some(c) => to_color(c),
            None if style.bold => visuals.strong_text_color(),
            None => visuals.text_color(),
        };
        let bg = style.bg.map_or(egui::Color32::TRANSPARENT, to_color);
        let (mut fg, bg) = if style.reverse {
            let back = if bg == egui::Color32::TRANSPARENT {
                visuals.panel_fill
            } else {
                bg
            };
            (back, fg)
        } else {
            (fg, bg)
        };
        if style.dim {
            fg = fg.gamma_multiply(0.6);
        }
        job.append(
            &segment.text,
            0.0,
            egui::TextFormat {
                font_id: font_id.clone(),
                color: fg,
                background: bg,
                italics: style.italic,
                underline: if style.underline {
                    egui::Stroke::new(1.0, fg)
                } else {
                    egui::Stroke::NONE
                },
                ..egui::TextFormat::default()
            },
        );
    }
    job
}

const fn tone_color(tone: Tone, dark_mode: bool) -> egui::Color32 {
    match (tone, dark_mode) {
        (Tone::Muted, true) => egui::Color32::from_rgb(145, 145, 145),
        (Tone::Muted, false) => egui::Color32::from_rgb(100, 100, 100),
        (Tone::Sent | Tone::Event, true) => egui::Color32::from_rgb(100, 205, 245),
        (Tone::Sent | Tone::Event, false) => egui::Color32::from_rgb(0, 95, 155),
        (Tone::Warning, true) => egui::Color32::from_rgb(255, 200, 90),
        (Tone::Warning, false) => egui::Color32::from_rgb(145, 90, 0),
        (Tone::Error, true) => egui::Color32::from_rgb(255, 100, 100),
        (Tone::Error, false) => egui::Color32::from_rgb(175, 35, 35),
        (Tone::Plain, _) => egui::Color32::TRANSPARENT,
    }
}

/// Decode the embedded application icon.
///
/// A broken embedded asset would be a build error, so an unusable icon degrades
/// to no icon instead of taking the window down.
fn load_icon() -> egui::IconData {
    // AppKit reads the layered icon from an .app bundle. eframe's icon setter
    // would replace it with this raster fallback if it received image data.
    #[cfg(target_os = "macos")]
    if std::env::current_exe().is_ok_and(|executable| {
        executable
            .ancestors()
            .any(|path| path.extension() == Some(std::ffi::OsStr::new("app")))
    }) {
        return egui::IconData::default();
    }

    match image::load_from_memory(crate::assets::ICON_PNG) {
        Ok(image) => {
            let image = image.to_rgba8();
            let (width, height) = image.dimensions();
            egui::IconData {
                rgba: image.into_raw(),
                width,
                height,
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "embedded icon could not be decoded");
            egui::IconData {
                rgba: Vec::new(),
                width: 0,
                height: 0,
            }
        }
    }
}

#[cfg(all(test, feature = "esp"))]
mod flash_tests {
    use super::*;

    #[test]
    fn an_erase_needs_no_image() {
        let (path, baud) = check_flash_request("", "", true).expect("erase needs no image");
        assert!(path.is_empty(), "{path:?}");
        assert_eq!(baud, None);
    }

    #[test]
    fn outside_the_sandbox_a_denied_read_is_not_blamed_on_the_sandbox() {
        // The tests do not run in the App Sandbox, so even a path that cannot
        // be opened must not get the hint to use Browse….
        assert!(!crate::paths::in_app_sandbox());
        assert!(!sandbox_denies_read("/nonexistent/firmware.bin"));
        assert!(!sandbox_denies_read("  "));
    }

    #[test]
    fn a_flash_without_an_image_is_refused_before_the_port_is_released() {
        assert!(check_flash_request("   ", "", false).is_err());
    }

    #[test]
    fn a_path_that_names_nothing_is_refused() {
        let err = check_flash_request("/nonexistent/firmware.bin", "", false)
            .expect_err("the file does not exist");
        assert!(err.contains("/nonexistent/firmware.bin"), "got: {err}");
    }

    #[test]
    fn a_directory_is_not_an_image() {
        // `is_file` rather than `exists`: espflash would fail on a directory,
        // and it would fail after the port had already been released.
        assert!(check_flash_request("/tmp", "", false).is_err());
    }

    #[test]
    fn an_existing_file_is_accepted_and_trimmed() {
        let file = std::env::temp_dir().join("devserial_flash_test.bin");
        std::fs::write(&file, b"not really firmware").expect("write the fixture");
        let typed = format!("  {}  ", file.display());
        let (path, baud) = check_flash_request(&typed, "", false).expect("the file exists");
        assert_eq!(path, file.display().to_string());
        assert_eq!(baud, None);
        std::fs::remove_file(&file).ok();
    }

    #[test]
    fn an_empty_baud_leaves_the_choice_to_the_tool() {
        let (_, baud) = check_flash_request("", "   ", true).expect("erase needs no image");
        assert_eq!(baud, None);
    }

    #[test]
    fn a_baud_that_is_not_a_number_is_refused() {
        for text in ["fast", "-1", "0", "115200 baud"] {
            assert!(
                check_flash_request("", text, true).is_err(),
                "'{text}' should be refused"
            );
        }
    }

    #[test]
    fn a_real_baud_is_passed_through() {
        let (_, baud) = check_flash_request("", " 460800 ", true).expect("erase needs no image");
        assert_eq!(baud, Some(460_800));
    }

    #[test]
    fn a_failure_is_reduced_to_the_line_that_explains_it() {
        // Measured output of espflash 4.5.0 against a port that is not an ESP.
        // The first line is a warning about something else entirely.
        let observed = "\
[2026-09-06T08:50:22Z WARN ] Monitor options were provided, but `--monitor/-M` flag isn't set.
[2026-09-06T08:50:22Z INFO ] Serial port: '/dev/cu.Bluetooth-Incoming-Port'
[2026-09-06T08:50:22Z INFO ] Connecting...
Error:   \u{d7} Error while connecting to device
  \u{2570}\u{2500}\u{25b6} Failed to connect to the device
";
        assert_eq!(failure_summary(observed), "Failed to connect to the device");
    }

    #[test]
    fn an_empty_failure_still_says_something() {
        assert_eq!(failure_summary("   \n\n"), "no output");
    }

    #[test]
    fn a_single_line_failure_is_itself() {
        assert_eq!(failure_summary("permission denied"), "permission denied");
    }
}

#[cfg(test)]
mod marker_tests {
    use super::*;

    /// A monitor on an empty buffer, with a switch that always works.
    fn monitor() -> PortMonitorState {
        let toggle: crate::standalone::ToggleConnectFn = Arc::new(|_: bool, _: &PortConfig| Ok(()));
        let mut state = PortMonitorState::new_with_reconfigure(
            "/dev/ttyTEST".to_string(),
            "115200 8N1".to_string(),
            crate::storage::SqliteStorage::open_memory().expect("storage"),
            Vec::new(),
            None,
            None,
            None,
            None,
            Some(toggle),
            None,
        );
        // The first read only finds where the buffer ends. Lines stored after
        // it are the ones a frame shows.
        state.update_lines();
        state
    }

    fn shown(state: &PortMonitorState) -> Vec<&str> {
        state
            .lines
            .iter()
            .map(|line| line.payload.as_str())
            .collect()
    }

    /// A marker is on screen once, not once for each way it could get there.
    #[test]
    fn a_connection_marker_is_shown_once() {
        let mut state = monitor();

        state.toggle_connection();
        state.wait_for_jobs();
        // Two frames, so a second read cannot bring it back either.
        state.update_lines();
        state.update_lines();

        let markers = shown(&state)
            .iter()
            .filter(|payload| payload.contains("PORT DISCONNECTED"))
            .count();
        assert_eq!(markers, 1, "{:?}", shown(&state));

        // Stored once too, which is what an export or another client reads.
        let stored = state.storage.read_lines(1, 100).expect("read");
        assert_eq!(stored.len(), 1, "{stored:?}");
    }

    /// A marker lands after the lines that were stored before it.
    ///
    /// The daemon writes the capture while the window draws, so a line it
    /// stored just before the click has to come first. That is where the
    /// database puts it, and where the copy shown straight away did not.
    #[test]
    fn a_marker_keeps_its_place_among_the_captured_lines() {
        let mut state = monitor();

        state
            .storage
            .insert_lines(&[(1, "captured before the click")])
            .expect("insert");
        state.toggle_connection();
        state.wait_for_jobs();
        state.update_lines();

        assert_eq!(
            shown(&state),
            [
                "captured before the click",
                "━━━ PORT DISCONNECTED: /dev/ttyTEST ━━━"
            ],
        );
    }

    /// A slow daemon does not hold the frame: the switch returns at once,
    /// a second click waits for the first, and the answer lands later.
    #[test]
    fn a_slow_switch_does_not_hold_the_window() {
        let mut state = monitor();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        state.toggle_connect = Some(Arc::new(move |_: bool, _: &PortConfig| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = gate.lock().unwrap().recv();
            Ok(())
        }));
        let was = state.connected;

        state.toggle_connection();
        state.toggle_connection();
        assert_eq!(state.connected, was, "applied before the daemon answered");

        release.send(()).unwrap();
        state.wait_for_jobs();
        assert_eq!(state.connected, !was);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// New lines are judged as they come; dropped lines leave the result.
    #[test]
    fn the_filter_follows_new_and_dropped_lines() {
        let mut state = monitor();
        state.filter = "keep".to_string();
        state.filter_active = true;
        state.rebuild_filter();

        state
            .storage
            .insert_lines(&[(1, "keep a"), (2, "drop"), (3, "KEEP b")])
            .expect("insert");
        state.update_lines();
        let matched = |state: &PortMonitorState| -> Vec<String> {
            state
                .filtered_indices
                .iter()
                .map(|&i| state.lines[i].payload.clone())
                .collect()
        };
        assert_eq!(matched(&state), ["keep a", "KEEP b"]);

        // Fill past the cap: the first lines go, and the indices follow.
        let filler: Vec<(i64, String)> = (0..MAX_DISPLAY_LINES)
            .map(|i| (10 + i64::try_from(i).unwrap(), format!("keep {i}")))
            .collect();
        let rows: Vec<(i64, &str)> = filler.iter().map(|(t, p)| (*t, p.as_str())).collect();
        for chunk in rows.chunks(10_000) {
            state.storage.insert_lines(chunk).expect("insert");
        }
        while state.lines.back().map(|l| l.payload.as_str())
            != Some(&format!("keep {}", MAX_DISPLAY_LINES - 1))
        {
            state.update_lines();
        }
        assert_eq!(state.lines.len(), MAX_DISPLAY_LINES);
        let fresh = {
            let mut fresh = monitor_like(&state);
            fresh.rebuild_filter();
            fresh.filtered_indices
        };
        assert_eq!(state.filtered_indices, fresh);
        assert_eq!(matched(&state).first().map(String::as_str), Some("keep 0"));
    }

    /// The same lines and filter, with the result built from scratch.
    fn monitor_like(state: &PortMonitorState) -> PortMonitorState {
        let mut other = monitor();
        other.lines = state.lines.clone();
        other.filter.clone_from(&state.filter);
        other.filter_active = true;
        other
    }
}

#[cfg(all(test, feature = "rest"))]
mod rest_status_tests {
    use super::{PortMonitorState, RestOperation, rest_indicator_label};
    use crate::protocol::RestState;
    use crate::standalone::{parse_rest_bind, parse_rest_port};

    fn state(listening: bool, port: u16) -> RestState {
        RestState {
            listening,
            bind: "127.0.0.1".to_string(),
            port,
            reason: None,
            token_required: false,
            tls: false,
        }
    }

    #[test]
    fn listening_indicator_includes_the_active_port() {
        assert_eq!(
            rest_indicator_label(Some(&state(true, 8422)), false),
            "REST :8422"
        );
    }

    #[test]
    fn stopped_indicator_is_explicitly_off() {
        assert_eq!(
            rest_indicator_label(Some(&state(false, 9600)), false),
            "REST off"
        );
    }

    #[test]
    fn an_unknown_state_is_not_reported_as_off() {
        assert_eq!(rest_indicator_label(None, false), "REST checking…");
    }

    #[test]
    fn an_unreachable_daemon_is_reported_as_unavailable() {
        assert_eq!(
            rest_indicator_label(Some(&state(true, 8422)), true),
            "REST unavailable"
        );
    }

    #[test]
    fn a_blank_port_uses_the_daemon_configuration() {
        assert_eq!(parse_rest_port("  "), Ok(None));
    }

    #[test]
    fn a_valid_port_is_trimmed_and_parsed() {
        assert_eq!(parse_rest_port(" 8422 "), Ok(Some(8422)));
    }

    #[test]
    fn malformed_zero_and_out_of_range_ports_are_rejected() {
        for text in ["nope", "0", "65536", "-1"] {
            assert!(parse_rest_port(text).is_err(), "'{text}' must be rejected");
        }
    }

    /// An empty address means the configured one, and only an IP literal is
    /// taken. A name is refused here for the reason the daemon refuses it:
    /// resolving it would let a lookup decide whether a token is needed.
    #[test]
    fn the_address_field_takes_an_ip_and_nothing_else() {
        assert_eq!(parse_rest_bind("  "), Ok(None));
        assert_eq!(
            parse_rest_bind(" 0.0.0.0 "),
            Ok(Some(std::net::Ipv4Addr::UNSPECIFIED.into()))
        );
        assert_eq!(
            parse_rest_bind("::1"),
            Ok(Some(std::net::Ipv6Addr::LOCALHOST.into()))
        );
        for text in ["localhost", "devbox.local", "192.168.1", "127.0.0.1:9600"] {
            assert!(parse_rest_bind(text).is_err(), "'{text}' must be rejected");
        }
    }

    /// A token typed into the window does not reach a log through `{:?}`.
    #[test]
    fn a_rest_request_does_not_print_its_token() {
        let request = crate::standalone::RestRequest::Enable {
            bind: Some("0.0.0.0".to_string()),
            port: Some(9600),
            token: Some("s3cret-token".to_string()),
        };
        let printed = format!("{request:?}");
        assert!(!printed.contains("s3cret-token"), "{printed}");
        assert!(printed.contains("<redacted>"), "{printed}");
        assert!(printed.contains("0.0.0.0"), "{printed}");
    }

    #[test]
    fn a_stale_status_reply_cannot_replace_a_newer_rest_state() {
        let directory = tempfile::tempdir().unwrap();
        let storage =
            crate::storage::SqliteStorage::open(&directory.path().join("capture.db")).unwrap();
        let mut monitor = PortMonitorState::new(
            "test".to_string(),
            "test".to_string(),
            storage,
            Vec::new(),
            None,
        );
        let ctx = eframe::egui::Context::default();
        monitor.rest_next_sync = std::time::Instant::now() + std::time::Duration::from_secs(60);
        monitor.rest_sync_generation = 2;
        monitor.rest_state = Some(state(true, 8422));

        let (sender, receiver) = std::sync::mpsc::channel();
        monitor.rest_sync_receiver = Some(receiver);
        monitor.rest_sync_operation = Some(RestOperation::Status);
        sender
            .send((1, RestOperation::Status, Ok(state(false, 9600))))
            .unwrap();
        monitor.refresh_rest(&ctx, false);
        assert_eq!(monitor.rest_state.as_ref().unwrap().port, 8422);
        assert!(monitor.rest_state.as_ref().unwrap().listening);

        let (sender, receiver) = std::sync::mpsc::channel();
        monitor.rest_sync_receiver = Some(receiver);
        monitor.rest_sync_operation = Some(RestOperation::Status);
        sender
            .send((2, RestOperation::Status, Ok(state(false, 9600))))
            .unwrap();
        monitor.refresh_rest(&ctx, false);
        assert!(!monitor.rest_state.as_ref().unwrap().listening);
    }
}

#[cfg(test)]
mod quit_tests {
    use super::*;
    use crate::config::OnQuit;
    use crate::standalone::DaemonRequest;

    fn app(on_quit: OnQuit) -> (MultiMonitorApp, Arc<std::sync::Mutex<Vec<DaemonRequest>>>) {
        let (control, asked) = crate::standalone::fake_daemon_control(true);
        let mut window = PortMonitorState::new(
            "/dev/ttyTEST".to_string(),
            "115200 8N1".to_string(),
            crate::storage::SqliteStorage::open_memory().expect("storage"),
            Vec::new(),
            None,
        );
        window.daemon = Some(control);
        window.on_quit = on_quit;
        let app = MultiMonitorApp {
            monitors: vec![window],
            commands: std::sync::mpsc::channel().1,
            open_ports: Arc::new(std::sync::Mutex::new(Vec::new())),
            _socket_server: None,
            icon_texture: None,
            config_dialog: PortConfigDialogState::new(),
            connect_view_height: 0.0,
            grown_for_monitor: false,
            last_zoom: 1.0,
            touch_scale: 1.0,
            touch_scale_saved: 1.0,
            pinch: PinchTracker::default(),
            quit_question: None,
            quit_pending: None,
            quit_resolved: false,
            skill_offer: None,
            skill_result: None,
        };
        (app, asked)
    }

    /// #114: closing the last window leaves, stops or asks, as set.
    #[test]
    fn closing_the_last_window_follows_the_setting() {
        let (mut keep, asked) = app(OnQuit::Keep);
        keep.begin_quit(0);
        keep.wait_for_quit();
        assert!(keep.quit_resolved && !keep.monitors[0].is_open);
        assert_eq!(*asked.lock().unwrap(), Vec::<DaemonRequest>::new());

        let (mut stop, asked) = app(OnQuit::Stop);
        stop.begin_quit(0);
        stop.wait_for_quit();
        assert!(stop.quit_resolved);
        assert_eq!(*asked.lock().unwrap(), vec![DaemonRequest::Stop]);

        let (mut ask, asked) = app(OnQuit::Ask);
        ask.begin_quit(0);
        ask.wait_for_quit();
        assert!(!ask.quit_resolved, "asking must keep the window open");
        assert!(ask.monitors[0].is_open);
        assert!(ask.quit_question.is_some());
        assert_eq!(*asked.lock().unwrap(), vec![DaemonRequest::Status]);
    }

    /// A choice saved by another window counts at quit time.
    #[test]
    fn a_choice_saved_elsewhere_wins_over_the_windows_copy() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("devserial.toml");
        crate::config::save_daemon_settings(&file, None, Some(OnQuit::Keep)).expect("save");
        let (mut app, asked) = app(OnQuit::Ask);
        app.monitors[0].config_file = Some(file);
        app.begin_quit(0);
        app.wait_for_quit();
        assert!(app.quit_resolved, "the saved 'keep' should have answered");
        assert_eq!(*asked.lock().unwrap(), Vec::<DaemonRequest>::new());
    }

    /// "Remember my answer" saves it, so the next quit does not ask. Without
    /// the tick nothing is saved.
    #[test]
    fn remembering_the_answer_saves_the_setting() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("devserial.toml");

        let (mut once, _) = app(OnQuit::Ask);
        once.monitors[0].config_file = Some(file.clone());
        once.begin_quit(0);
        once.wait_for_quit();
        once.answer_quit(false);
        once.wait_for_quit();
        assert!(once.quit_resolved);
        assert!(!file.exists(), "an answer without the tick was saved");

        let (mut remembered, asked) = app(OnQuit::Ask);
        remembered.monitors[0].config_file = Some(file.clone());
        remembered.begin_quit(0);
        remembered.wait_for_quit();
        remembered
            .quit_question
            .as_mut()
            .expect("question")
            .remember = true;
        remembered.answer_quit(false);
        remembered.wait_for_quit();
        assert!(remembered.quit_resolved);
        assert_eq!(*asked.lock().unwrap(), vec![DaemonRequest::Status]);
        assert_eq!(crate::config::saved_on_quit(&file), Some(OnQuit::Keep));

        let (mut next, asked) = app(OnQuit::Ask);
        next.monitors[0].config_file = Some(file);
        next.begin_quit(0);
        next.wait_for_quit();
        assert!(next.quit_resolved, "the remembered answer did not count");
        assert_eq!(*asked.lock().unwrap(), Vec::<DaemonRequest>::new());
    }

    /// #114: the Daemon dialog changes the running daemon, and "Save as
    /// default" also writes the file. A period without a unit goes nowhere.
    #[test]
    fn the_daemon_dialog_applies_and_saves_the_idle_period() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("devserial.toml");
        let (mut app, asked) = app(OnQuit::Ask);
        let window = &mut app.monitors[0];
        window.config_file = Some(file.clone());

        window.daemon_idle = "30".to_string();
        window.apply_daemon_idle(true);
        window.wait_for_jobs();
        assert_eq!(*asked.lock().unwrap(), Vec::<DaemonRequest>::new());
        assert!(!file.exists(), "a period without a unit was saved");

        window.daemon_idle = "30m".to_string();
        window.apply_daemon_idle(false);
        window.wait_for_jobs();
        assert_eq!(*asked.lock().unwrap(), vec![DaemonRequest::SetIdle(1800)]);
        assert!(!file.exists(), "applying alone must not save");

        window.apply_daemon_idle(true);
        window.wait_for_jobs();
        assert_eq!(
            *asked.lock().unwrap(),
            vec![DaemonRequest::SetIdle(1800), DaemonRequest::SetIdle(1800)]
        );
        assert_eq!(crate::config::saved_idle(&file).as_deref(), Some("30m"));
    }

    /// #124: the agent skill offer installs, remembers a no, or asks again
    /// next time.
    #[test]
    fn the_skill_offer_installs_remembers_or_waits() {
        use crate::agent_skill::{Offer, sandbox_agent};
        let dir = tempfile::tempdir().expect("dir");
        let (mut app, _) = app(OnQuit::Ask);

        app.skill_offer = Offer::for_agent(sandbox_agent(dir.path(), &[".claude"]));
        app.answer_skill_offer(None);
        assert!(app.skill_offer.is_none() && app.skill_result.is_none());
        let again = Offer::for_agent(sandbox_agent(dir.path(), &[]));
        assert!(again.is_some(), "later did not ask again");

        app.skill_offer = again;
        app.answer_skill_offer(Some(false));
        assert!(
            app.skill_result
                .as_deref()
                .is_some_and(|text| text.contains("Not offered again")),
            "{:?}",
            app.skill_result
        );
        assert!(Offer::for_agent(sandbox_agent(dir.path(), &[])).is_none());

        app.skill_offer = Offer::for_agent(sandbox_agent(dir.path(), &[".codex"]));
        app.answer_skill_offer(Some(true));
        assert!(
            dir.path()
                .join("home/.agents/skills/devserial/SKILL.md")
                .exists()
        );
    }

    /// Cmd+Q asks once, even with several windows open, and the answer
    /// closes all of them.
    #[test]
    fn quitting_from_the_menu_asks_once_and_closes_every_window() {
        let (mut app, asked) = app(OnQuit::Ask);
        let mut second = PortMonitorState::new(
            "/dev/ttyOTHER".to_string(),
            "115200 8N1".to_string(),
            crate::storage::SqliteStorage::open_memory().expect("storage"),
            Vec::new(),
            None,
        );
        second.daemon = app.monitors[0].daemon.clone();
        app.monitors.push(second);

        assert!(!app.quit_from_menu(), "asking must not close yet");
        assert!(!app.quit_from_menu(), "a second Cmd+Q while asking");
        app.wait_for_quit();
        assert!(!app.quit_from_menu(), "a second Cmd+Q must not ask again");
        assert_eq!(*asked.lock().unwrap(), vec![DaemonRequest::Status]);
        assert!(app.monitors.iter().all(|m| m.is_open));

        app.resolve_quit(app.quit_question.as_ref().expect("question").window);
        assert!(app.monitors.iter().all(|m| !m.is_open));
    }

    /// With the setting decided, Cmd+Q asks nothing and closes once the
    /// daemon has stopped.
    #[test]
    fn quitting_from_the_menu_without_asking_closes_at_once() {
        let (mut app, asked) = app(OnQuit::Stop);
        app.quit_from_menu();
        assert!(app.quit_question.is_none());
        app.wait_for_quit();
        assert!(app.quit_resolved);
        assert!(!app.monitors[0].is_open);
        assert_eq!(*asked.lock().unwrap(), vec![DaemonRequest::Stop]);
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;

    /// The font family a label's text is laid out in.
    fn family_of(text: impl Into<egui::WidgetText>) -> egui::FontFamily {
        let text = text.into();
        let mut family = None;
        egui::__run_test_ui(|ui| {
            let galley = text
                .clone()
                .into_galley(ui, None, f32::INFINITY, egui::TextStyle::Body);
            family = galley
                .job
                .sections
                .first()
                .map(|section| section.format.font_id.family.clone());
        });
        family.expect("the text has a section")
    }

    /// The stamp is in the font of the row after it. In a proportional face,
    /// as the system font is on macOS, its width depends on its digits and the
    /// text behind it shifts from row to row.
    #[test]
    fn the_timestamp_is_set_in_the_monospaced_font() {
        assert_eq!(
            family_of(timestamp_text("21:04:31.101", None)),
            egui::FontFamily::Monospace
        );
        assert_eq!(
            family_of(timestamp_text("21:04:31.101", Some(egui::Color32::GRAY))),
            egui::FontFamily::Monospace
        );
        // Counter-probe: the plain label this replaces is proportional, so the
        // check can tell the two apart.
        assert_eq!(family_of("21:04:31.101"), egui::FontFamily::Proportional);
    }

    /// A screen reader is given the words of a label, not the symbol before
    /// them, and a label without one is left as it is.
    #[test]
    fn a_spoken_label_has_no_leading_symbol() {
        assert_eq!(spoken_label("\u{25b6}  Try the demo"), "Try the demo");
        assert_eq!(
            spoken_label("🔌 Connect / Open Port"),
            "Connect / Open Port"
        );
        assert_eq!(spoken_label("Open port"), "Open port");
        assert_eq!(spoken_label("Cancel"), "Cancel");
    }

    /// A narrow screen drops the milliseconds and nothing else; a wide one,
    /// and a stamp too short to cut, are shown as they are.
    #[test]
    fn a_narrow_screen_shows_the_time_to_the_second() {
        assert_eq!(shown_time_of_day("21:04:31.101", true), "21:04:31");
        assert_eq!(shown_time_of_day("21:04:31.101", false), "21:04:31.101");
        assert_eq!(shown_time_of_day("21:04", true), "21:04");
    }
}

#[cfg(test)]
mod signal_tests {
    use super::*;

    #[test]
    fn a_click_asserts_a_line_that_is_not_known_to_be_high() {
        assert_eq!(SignalLine::Unknown.after_click(), SignalLine::High);
        assert_eq!(SignalLine::Low.after_click(), SignalLine::High);
        // Counter-probe: a line known to be high is released.
        assert_eq!(SignalLine::High.after_click(), SignalLine::Low);
    }

    #[test]
    fn the_hover_text_says_what_the_window_knows() {
        assert!(signal_hint("DTR", SignalLine::High).contains("asserted"));
        assert!(signal_hint("DTR", SignalLine::Low).contains("released"));
        let unknown = signal_hint("RTS", SignalLine::Unknown);
        assert!(unknown.contains("cannot be read back"), "{unknown}");
        assert!(unknown.starts_with("RTS:"), "{unknown}");
    }

    fn window() -> PortMonitorState {
        PortMonitorState::new(
            "test".to_string(),
            "test".to_string(),
            crate::storage::SqliteStorage::open_memory().expect("storage"),
            Vec::new(),
            None,
        )
    }

    /// A macro drives the lines itself, so the window stops claiming a state.
    #[test]
    fn a_macro_makes_the_lines_unknown() {
        let mut monitor = window();
        assert_eq!(monitor.dtr_state, SignalLine::Unknown);
        monitor.dtr_state = SignalLine::High;
        monitor.rts_state = SignalLine::Low;
        monitor.run_macro("reset");
        assert_eq!(monitor.dtr_state, SignalLine::Unknown);
        assert_eq!(monitor.rts_state, SignalLine::Unknown);
    }

    /// Padding that makes a button taller than a row, as the window's is
    /// (`configure_style` gives 8 by 4 and the text adds to it). The test
    /// harness lays text out with no size, so the padding alone has to do it.
    /// With the default padding a button is as high as a row, and the fault
    /// does not show.
    fn app_button_padding(ui: &mut egui::Ui) {
        ui.spacing_mut().button_padding = egui::vec2(8.0, 12.0);
    }

    /// The indicator is level with the middle of the button, and in front of
    /// it, in every state. The counter-probe is the layout it had before: a
    /// square of its own in a row of the minimum height, which is not.
    #[test]
    fn the_indicator_is_centred_on_the_button() {
        for state in [SignalLine::Unknown, SignalLine::Low, SignalLine::High] {
            let mut placed = None;
            egui::__run_test_ui(|ui| {
                app_button_padding(ui);
                placed = Some(signal_control_at(ui, "DTR", state));
            });
            let placed = placed.unwrap();
            let off = (placed.led.center().y - placed.button.center().y).abs();
            assert!(off < 0.5, "{state:?}: {off} points off the button's middle");
            assert!(placed.led.right() <= placed.button.left(), "{state:?}");
        }

        let mut old = None;
        egui::__run_test_ui(|ui| {
            app_button_padding(ui);
            ui.horizontal(|ui| {
                let (led, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                let button = ui.button("DTR").rect;
                old = Some((led, button));
            });
        });
        let (led, button) = old.unwrap();
        assert!(
            (led.center().y - button.center().y).abs() > 0.5,
            "the old layout was already centred here, so this test shows nothing: {led:?} {button:?}"
        );
    }

    /// The control draws a button and an indicator, in every state, and a
    /// click reports once.
    #[test]
    fn the_control_is_drawn_in_every_state() {
        for state in [SignalLine::Unknown, SignalLine::Low, SignalLine::High] {
            let mut clicked = true;
            egui::__run_test_ui(|ui| {
                clicked = signal_control(ui, "DTR", state);
            });
            assert!(!clicked, "nothing was clicked in {state:?}");
        }
    }
}

#[cfg(test)]
mod clear_capture_tests {
    use super::*;
    use crate::standalone::{CaptureRequest, fake_capture_control};

    fn window(
        lines: u64,
        fail: bool,
    ) -> (PortMonitorState, Arc<std::sync::Mutex<Vec<CaptureRequest>>>) {
        let (control, asked) = fake_capture_control(lines, fail);
        let mut monitor = PortMonitorState::new(
            "/dev/ttyTEST".to_string(),
            "115200 8N1".to_string(),
            crate::storage::SqliteStorage::open_memory().expect("storage"),
            Vec::new(),
            None,
        );
        monitor.capture = Some(control);
        monitor.push_display_line(DisplayLine {
            timestamp: "12:00:00.000".to_string(),
            timestamp_ns: 1,
            payload: "kept?".to_string(),
            is_sent: false,
            id: None,
        });
        (monitor, asked)
    }

    #[test]
    fn the_question_reads_the_capture_and_proposes_a_copy() {
        let (mut monitor, asked) = window(42, false);
        monitor.open_clear_capture();
        monitor.wait_for_jobs();
        let question = monitor.clear_capture.as_ref().expect("a question");
        assert!(matches!(question.summary, Ok((42, _))));
        assert!(
            question.archive,
            "the copy is on unless the user turns it off"
        );
        assert_eq!(*asked.lock().unwrap(), vec![CaptureRequest::Summary]);

        // Cancelling deletes nothing and keeps the display.
        monitor.cancel_clear_capture();
        assert!(monitor.clear_capture.is_none());
        assert_eq!(*asked.lock().unwrap(), vec![CaptureRequest::Summary]);
        assert_eq!(monitor.lines.len(), 1);
    }

    #[test]
    fn confirming_asks_for_the_copy_the_box_says() {
        for archive in [true, false] {
            let (mut monitor, asked) = window(42, false);
            monitor.open_clear_capture();
            monitor.wait_for_jobs();
            monitor.clear_capture.as_mut().unwrap().archive = archive;
            monitor.confirm_clear_capture();
            monitor.wait_for_jobs();
            assert_eq!(
                *asked.lock().unwrap(),
                vec![CaptureRequest::Summary, CaptureRequest::Clear { archive }]
            );
            assert!(monitor.clear_capture.is_none());
            assert!(monitor.lines.is_empty(), "the display is emptied too");
            let status = monitor.settings_status.clone().expect("a status");
            assert!(
                !status.1 && status.0.starts_with("Cleared 42 lines"),
                "{status:?}"
            );
            // One marker in the capture says what happened.
            let stored = monitor.storage.read_lines(1, 10).expect("lines");
            assert_eq!(stored.len(), 1, "{stored:?}");
            assert!(stored[0].payload.contains("CAPTURE CLEARED (42 lines"));
        }
    }

    #[test]
    fn a_refusal_is_reported_and_the_display_stays() {
        let (mut monitor, _) = window(42, true);
        monitor.open_clear_capture();
        monitor.wait_for_jobs();
        monitor.confirm_clear_capture();
        monitor.wait_for_jobs();
        let status = monitor.settings_status.clone().expect("a status");
        assert!(status.1 && status.0.contains("failed"), "{status:?}");
        assert_eq!(
            monitor.lines.len(),
            1,
            "a failed clear must not empty the view"
        );
        assert_eq!(monitor.storage.read_lines(1, 10).expect("lines").len(), 0);
    }

    #[test]
    fn without_a_daemon_no_question_opens() {
        let (mut monitor, asked) = window(42, false);
        monitor.capture = None;
        monitor.open_clear_capture();
        monitor.wait_for_jobs();
        assert!(monitor.clear_capture.is_none());
        assert!(monitor.settings_status.as_ref().is_some_and(|s| s.1));
        assert!(asked.lock().unwrap().is_empty());
    }

    /// Every state of the question draws, and drawing does not decide anything.
    #[test]
    fn the_question_draws_for_a_full_an_empty_and_an_unreadable_capture() {
        for summary in [Ok((42, 1680)), Ok((0, 0)), Err("no answer".to_string())] {
            let (mut monitor, asked) = window(42, false);
            monitor.clear_capture = Some(ClearCaptureQuestion {
                summary,
                archive: true,
            });
            let ctx = egui::Context::default();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                monitor.render_clear_capture(ui.ctx());
            });
            output.textures_delta.clear();
            assert!(
                monitor.clear_capture.is_some(),
                "drawing closed the question"
            );
            assert!(asked.lock().unwrap().is_empty(), "drawing asked the daemon");
        }
    }
}

#[cfg(test)]
mod find_tests {
    use super::*;

    /// Whether the shortcut sees this key press, in a frame of its own.
    fn pressed(modifiers: egui::Modifiers, key: egui::Key) -> bool {
        let mut raw = egui::RawInput::default();
        // The frame's modifiers come from this event, not from the key's.
        raw.events.push(egui::Event::ModifiersChanged(modifiers));
        raw.events.push(egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        });
        let mut seen = false;
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(raw, |ui| {
            seen = ui.input(filter_shortcut_pressed);
        });
        // Nothing paints here, so the frame's textures are not wanted.
        output.textures_delta.clear();
        seen
    }

    #[test]
    fn cmd_f_is_the_shortcut_and_nothing_near_it() {
        let command = egui::Modifiers::COMMAND;
        assert!(pressed(command, egui::Key::F));
        // Counter-probes: F alone, another key with Cmd, and Cmd with Shift or
        // Alt (other shortcuts) are not it.
        assert!(!pressed(egui::Modifiers::NONE, egui::Key::F));
        assert!(!pressed(command, egui::Key::G));
        assert!(!pressed(command | egui::Modifiers::SHIFT, egui::Key::F));
        assert!(!pressed(command | egui::Modifiers::ALT, egui::Key::F));
    }

    /// The field takes the cursor and its text is selected, so that typing
    /// replaces it. A field that was not asked is left alone.
    #[test]
    fn the_filter_field_takes_the_cursor_with_its_text_selected() {
        let id = egui::Id::unique("filter-under-test");
        let other = egui::Id::unique("another-field");
        let ctx = egui::Context::default();
        let mut text = "grep me".to_string();
        let mut other_text = String::new();
        let frame = |text: &mut String, other_text: &mut String| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.add(egui::TextEdit::singleline(text).id(id));
                ui.add(egui::TextEdit::singleline(other_text).id(other));
            });
            output.textures_delta.clear();
        };
        // The first frames create the fields and their state.
        frame(&mut text, &mut other_text);
        frame(&mut text, &mut other_text);
        assert!(!ctx.memory(|memory| memory.has_focus(id)));

        focus_text_field(&ctx, id, &text);
        frame(&mut text, &mut other_text);
        frame(&mut text, &mut other_text);
        assert!(ctx.memory(|memory| memory.has_focus(id)), "no focus");
        assert!(!ctx.memory(|memory| memory.has_focus(other)));
        let range = egui::TextEdit::load_state(&ctx, id)
            .and_then(|state| state.cursor.char_range())
            .expect("a cursor");
        assert_eq!(
            range,
            egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(7)),
            "the text should be selected from start to end"
        );
    }
}

#[cfg(test)]
mod delete_lines_tests {
    use super::*;
    use crate::standalone::{CaptureRequest, LineSide, fake_capture_control};

    type Asked = Arc<std::sync::Mutex<Vec<CaptureRequest>>>;

    /// A window showing lines 1 to 6 of a capture, the last seen being 6.
    fn window(fail: bool) -> (PortMonitorState, Asked) {
        let (control, asked) = fake_capture_control(10, fail);
        let mut monitor = PortMonitorState::new(
            "/dev/ttyTEST".to_string(),
            "115200 8N1".to_string(),
            crate::storage::SqliteStorage::open_memory().expect("storage"),
            Vec::new(),
            None,
        );
        monitor.capture = Some(control);
        for id in 1..=6 {
            monitor.push_display_line(DisplayLine {
                timestamp: "12:00:00.000".to_string(),
                timestamp_ns: id,
                payload: format!("line {id}"),
                is_sent: false,
                id: Some(id),
            });
        }
        monitor.last_id = 6;
        (monitor, asked)
    }

    fn ids(monitor: &PortMonitorState) -> Vec<Option<i64>> {
        monitor.lines.iter().map(|line| line.id).collect()
    }

    #[test]
    fn the_question_counts_first_and_proposes_a_copy() {
        let (mut monitor, asked) = window(false);
        monitor.open_delete_lines(LineSide::Above(4), "12:00:00.000 line 4".to_string());
        monitor.wait_for_jobs();
        let question = monitor.delete_lines.as_ref().expect("a question");
        assert!(matches!(question.count, Ok(5)), "{:?}", question.count);
        assert!(
            question.archive,
            "the copy is on unless the user turns it off"
        );
        // Only a count was asked, and nothing was deleted or copied.
        assert_eq!(
            *asked.lock().unwrap(),
            vec![CaptureRequest::Delete {
                side: LineSide::Above(4),
                through: None,
                archive: false,
                dry_run: true,
            }]
        );
        monitor.cancel_delete_lines();
        assert!(monitor.delete_lines.is_none());
        assert_eq!(monitor.lines.len(), 6);
    }

    /// Below a line the deletion ends at the last line this window had seen.
    #[test]
    fn below_a_line_ends_at_the_last_line_seen() {
        let (mut monitor, asked) = window(false);
        monitor.open_delete_lines(LineSide::Below(2), "x".to_string());
        monitor.wait_for_jobs();
        assert_eq!(
            asked.lock().unwrap()[0],
            CaptureRequest::Delete {
                side: LineSide::Below(2),
                through: Some(6),
                archive: false,
                dry_run: true,
            }
        );
        // A line that arrived after the question opened is not taken: the
        // display keeps it even though its id is below the bound's side.
        monitor.push_display_line(DisplayLine {
            timestamp: "12:00:01.000".to_string(),
            timestamp_ns: 7,
            payload: "arrived later".to_string(),
            is_sent: false,
            id: Some(7),
        });
        monitor.confirm_delete_lines();
        monitor.wait_for_jobs();
        assert_eq!(ids(&monitor), vec![Some(1), Some(2), Some(7)]);
    }

    #[test]
    fn confirming_deletes_with_the_copy_the_box_says_and_trims_the_display() {
        for archive in [true, false] {
            let (mut monitor, asked) = window(false);
            // A line that is only on screen has no id and stays.
            monitor.push_display_line(DisplayLine {
                timestamp: "12:00:00.500".to_string(),
                timestamp_ns: 0,
                payload: ">> sent".to_string(),
                is_sent: true,
                id: None,
            });
            monitor.open_delete_lines(LineSide::Above(4), "x".to_string());
            monitor.wait_for_jobs();
            monitor.delete_lines.as_mut().unwrap().archive = archive;
            monitor.confirm_delete_lines();
            monitor.wait_for_jobs();
            assert_eq!(
                asked.lock().unwrap().last().copied(),
                Some(CaptureRequest::Delete {
                    side: LineSide::Above(4),
                    through: None,
                    archive,
                    dry_run: false,
                })
            );
            assert!(monitor.delete_lines.is_none());
            // Lines 4, 5 and 6 stay, and so does the line with no id.
            assert_eq!(ids(&monitor), vec![Some(4), Some(5), Some(6), None]);
            let status = monitor.settings_status.clone().expect("a status");
            assert!(
                !status.1 && status.0.starts_with("Deleted 5 lines"),
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_refusal_is_reported_and_the_display_stays() {
        let (mut monitor, _) = window(true);
        monitor.open_delete_lines(LineSide::Above(4), "x".to_string());
        monitor.wait_for_jobs();
        monitor.confirm_delete_lines();
        monitor.wait_for_jobs();
        let status = monitor.settings_status.clone().expect("a status");
        assert!(status.1 && status.0.contains("failed"), "{status:?}");
        assert_eq!(
            monitor.lines.len(),
            6,
            "a failed deletion must not trim the view"
        );
    }

    #[test]
    fn without_a_daemon_no_question_opens() {
        let (mut monitor, asked) = window(false);
        monitor.capture = None;
        monitor.open_delete_lines(LineSide::Above(4), "x".to_string());
        monitor.wait_for_jobs();
        assert!(monitor.delete_lines.is_none());
        assert!(monitor.settings_status.as_ref().is_some_and(|s| s.1));
        assert!(asked.lock().unwrap().is_empty());
    }

    #[test]
    fn the_question_draws_for_a_count_none_and_an_error() {
        for count in [Ok(5), Ok(0), Err("no answer".to_string())] {
            let (mut monitor, asked) = window(false);
            monitor.delete_lines = Some(DeleteLinesQuestion {
                side: LineSide::Below(2),
                through: Some(6),
                anchor: "12:00:00.000 line 2".to_string(),
                count,
                archive: true,
            });
            let ctx = egui::Context::default();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                monitor.render_delete_lines(ui.ctx());
            });
            output.textures_delta.clear();
            assert!(
                monitor.delete_lines.is_some(),
                "drawing closed the question"
            );
            assert!(asked.lock().unwrap().is_empty(), "drawing asked the daemon");
        }
    }
}

#[cfg(test)]
mod terminal_view_tests {
    use super::*;
    use crate::terminal::encode_input;

    fn bytes(events: &[egui::Event]) -> Vec<u8> {
        encode_input(&terminal_input(events), false).expect("it encodes")
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn typed_text_and_named_keys_reach_the_device() {
        let events = [
            egui::Event::Text("ls".to_string()),
            key(egui::Key::Enter, egui::Modifiers::NONE),
            key(egui::Key::ArrowLeft, egui::Modifiers::NONE),
            key(egui::Key::C, egui::Modifiers::CTRL),
            // A letter without Ctrl comes as text as well; the key alone is
            // not sent twice.
            key(egui::Key::A, egui::Modifiers::NONE),
        ];
        assert_eq!(bytes(&events), b"ls\r\x1b[D\x03");
    }

    #[test]
    fn copy_is_ctrl_c_where_ctrl_is_the_command_key() {
        let sent = bytes(&[egui::Event::Copy]);
        if cfg!(target_os = "macos") {
            assert_eq!(sent, b"");
        } else {
            assert_eq!(sent, [3]);
        }
    }

    #[test]
    fn a_row_puts_each_span_at_its_column() {
        let span = |col, text: &str| crate::terminal::TermSpan {
            col,
            text: text.to_string(),
            style: crate::terminal::TermStyle::default(),
        };
        let text: String = terminal_segments(&[span(1, "ab"), span(4, "c")])
            .iter()
            .map(|segment| segment.text.as_str())
            .collect();
        assert_eq!(text, " ab c");
    }
}

#[cfg(test)]
mod pinch_tests {
    use super::PinchTracker;
    use eframe::egui;

    const NATIVE: f32 = 2.0;

    /// One frame: touch events at positions in pixels, turned into points the
    /// way egui-winit does, with the zoom factor egui had before the frame.
    fn frame(
        ctx: &egui::Context,
        tracker: &mut PinchTracker,
        scale: f32,
        touches: &[(u64, egui::TouchPhase, f32)],
    ) -> Option<f32> {
        let to_points = ctx.zoom_factor() * NATIVE;
        let mut input = egui::RawInput::default();
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(NATIVE);
        for &(id, phase, x) in touches {
            input.events.push(egui::Event::Touch {
                device_id: egui::TouchDeviceId(1),
                id: egui::TouchId(id),
                phase,
                pos: egui::pos2(x / to_points, 100.0 / to_points),
                force: None,
            });
        }
        let mut result = None;
        let mut output = ctx.run_ui(input, |ui| result = tracker.update(ui.ctx(), scale));
        output.textures_delta.clear();
        result
    }

    #[test]
    fn the_scale_follows_the_spread_of_the_fingers_across_a_zoom_change() {
        use egui::TouchPhase::{End, Move, Start};
        let ctx = egui::Context::default();
        let mut tracker = PinchTracker::default();

        // Two fingers 200 pixels apart: no pinch yet.
        assert_eq!(
            frame(
                &ctx,
                &mut tracker,
                1.0,
                &[(1, Start, 100.0), (2, Start, 300.0)]
            ),
            Some(1.0)
        );
        // Spreading past the threshold starts the pinch without a jump.
        assert_eq!(
            frame(&ctx, &mut tracker, 1.0, &[(2, Move, 400.0)]),
            Some(1.0)
        );
        // From 300 to 450 pixels apart, the first finger held still: 1.5.
        let scale = frame(&ctx, &mut tracker, 1.0, &[(2, Move, 550.0)]).unwrap();
        assert!((scale - 1.5).abs() < 1e-4, "{scale}");

        // The interface grows; the fingers do not move. The size stays put,
        // although the still finger's position in points is now stale.
        ctx.set_zoom_factor(1.5);
        let _ = frame(&ctx, &mut tracker, scale, &[]);
        let still = frame(&ctx, &mut tracker, scale, &[]).unwrap();
        assert!((still - 1.5).abs() < 1e-4, "{still}");

        // From 300 to 600 pixels apart, measured at the new zoom: 2.0.
        let wider = frame(&ctx, &mut tracker, still, &[(2, Move, 700.0)]).unwrap();
        assert!((wider - 2.0).abs() < 1e-4, "{wider}");

        // Lifting a finger ends the pinch.
        assert_eq!(frame(&ctx, &mut tracker, wider, &[(2, End, 700.0)]), None);
    }

    #[test]
    fn two_resting_fingers_do_not_change_the_size() {
        use egui::TouchPhase::{Move, Start};
        let ctx = egui::Context::default();
        let mut tracker = PinchTracker::default();
        frame(
            &ctx,
            &mut tracker,
            1.3,
            &[(1, Start, 100.0), (2, Start, 300.0)],
        );
        // Three percent wider is within the threshold.
        assert_eq!(
            frame(&ctx, &mut tracker, 1.3, &[(2, Move, 306.0)]),
            Some(1.3)
        );
    }
}

#[cfg(test)]
mod send_history_ui_tests {
    use super::*;

    /// Bytes the window wrote to the port.
    #[derive(Clone, Default)]
    struct Port(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Port {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A window over a port that has sent three commands, `df -h` last.
    fn window() -> (PortMonitorState, Port) {
        let storage = crate::storage::SqliteStorage::open_memory().expect("storage");
        for command in ["uname -a", "ls", "df -h"] {
            storage.append_send_history(command).unwrap();
        }
        let history = storage.load_send_history(500).unwrap();
        let mut monitor = PortMonitorState::new(
            "demo".to_string(),
            "115200 8N1".to_string(),
            storage,
            history,
            None,
        );
        let port = Port::default();
        monitor.writer = Some(Arc::new(std::sync::Mutex::new(Box::new(port.clone()))));
        (monitor, port)
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> Vec<egui::Event> {
        vec![
            egui::Event::ModifiersChanged(modifiers),
            egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers,
            },
        ]
    }

    /// Draw the whole window for one frame with these events.
    fn frame(ctx: &egui::Context, monitor: &mut PortMonitorState, events: Vec<egui::Event>) {
        let raw = egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| monitor.render_ui(ui, None));
        output.textures_delta.clear();
    }

    fn input_focused(ctx: &egui::Context, monitor: &PortMonitorState) -> bool {
        let id = egui::Id::unique(format!("input_text_{}", monitor.view_key()));
        ctx.memory(|memory| memory.has_focus(id))
    }

    fn history_key(ctx: &egui::Context) -> Vec<egui::Event> {
        if ctx.os().is_mac() {
            key(
                egui::Key::Y,
                egui::Modifiers::MAC_CMD | egui::Modifiers::COMMAND,
            )
        } else {
            key(
                egui::Key::H,
                egui::Modifiers::CTRL | egui::Modifiers::COMMAND,
            )
        }
    }

    #[test]
    fn the_shortcuts_are_the_keys_and_nothing_near_them() {
        let pressed = |events: Vec<egui::Event>, apple: bool| {
            let ctx = egui::Context::default();
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut seen = (false, false);
            let mut output = ctx.run_ui(raw, |ui| {
                seen = (
                    ui.input(input_shortcut_pressed),
                    ui.input(|i| history_shortcut_pressed(i, apple)),
                );
            });
            output.textures_delta.clear();
            seen
        };
        let command = egui::Modifiers::COMMAND;
        assert_eq!(pressed(key(egui::Key::L, command), true), (true, false));
        assert_eq!(pressed(key(egui::Key::Y, command), true), (false, true));
        assert_eq!(pressed(key(egui::Key::H, command), false), (false, true));
        // Ctrl+Y is redo off Apple systems, and Cmd+H hides the app on them.
        assert_eq!(pressed(key(egui::Key::Y, command), false), (false, false));
        assert_eq!(pressed(key(egui::Key::H, command), true), (false, false));
        assert_eq!(
            pressed(key(egui::Key::L, egui::Modifiers::NONE), true),
            (false, false)
        );
        assert_eq!(
            pressed(key(egui::Key::L, command | egui::Modifiers::SHIFT), true),
            (false, false)
        );
    }

    #[test]
    fn the_send_field_takes_the_cursor_on_its_key() {
        let (mut monitor, _) = window();
        monitor.input = "half typed".to_string();
        let ctx = egui::Context::default();
        frame(&ctx, &mut monitor, Vec::new());
        assert!(!input_focused(&ctx, &monitor));
        frame(
            &ctx,
            &mut monitor,
            key(egui::Key::L, egui::Modifiers::COMMAND),
        );
        frame(&ctx, &mut monitor, Vec::new());
        assert!(
            input_focused(&ctx, &monitor),
            "the send field has no cursor"
        );
        assert_eq!(monitor.input, "half typed", "the text was lost");
    }

    /// Off Apple systems Ctrl is the command key: while the terminal holds the
    /// keyboard, Ctrl+L and Ctrl+H belong to the device.
    #[test]
    fn the_terminal_keeps_ctrl_l_and_ctrl_h_off_apple_systems() {
        for (os, taken) in [
            (egui::os::OperatingSystem::Windows, false),
            (egui::os::OperatingSystem::Mac, true),
        ] {
            let (mut monitor, _) = window();
            monitor.terminal_focused = true;
            let ctx = egui::Context::default();
            ctx.set_os(os);
            let command = egui::Modifiers::COMMAND;
            let history = if os.is_mac() {
                egui::Key::Y
            } else {
                egui::Key::H
            };
            let mut events = key(egui::Key::L, command);
            events.extend(key(history, command));
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| monitor.poll_input_shortcuts(ui));
            output.textures_delta.clear();
            assert_eq!(monitor.focus_input, taken, "{os:?}");
            assert_eq!(monitor.history_popup.is_some(), taken, "{os:?}");
        }
    }

    #[test]
    fn the_history_opens_newest_first_and_a_search_narrows_it() {
        let (mut monitor, _) = window();
        let ctx = egui::Context::default();
        frame(&ctx, &mut monitor, Vec::new());
        frame(&ctx, &mut monitor, history_key(&ctx));
        let popup = monitor.history_popup.as_ref().expect("the list is open");
        let commands: Vec<_> = popup.entries.iter().map(|e| e.command.as_str()).collect();
        assert_eq!(commands, ["df -h", "ls", "uname -a"]);

        frame(
            &ctx,
            &mut monitor,
            vec![egui::Event::Text("UNA".to_string())],
        );
        assert_eq!(monitor.history_popup.as_ref().unwrap().query, "UNA");
        frame(
            &ctx,
            &mut monitor,
            key(egui::Key::Enter, egui::Modifiers::NONE),
        );
        assert!(monitor.history_popup.is_none(), "Enter left the list open");
        assert_eq!(monitor.input, "uname -a");
        frame(&ctx, &mut monitor, Vec::new());
        assert!(
            input_focused(&ctx, &monitor),
            "the send field has no cursor"
        );
    }

    #[test]
    fn reconnect_does_not_send_an_offline_draft() {
        let (mut monitor, port) = window();
        monitor.connected = false;
        monitor.input = "reset".into();
        monitor.send_input();
        assert_eq!(monitor.input, "reset");
        assert!(
            monitor
                .send_event(&MonitorEvent::Break { duration_ms: None })
                .is_err()
        );
        monitor.finish_toggle(true, Ok(()));
        assert_eq!(*port.0.lock().unwrap(), Vec::<u8>::new());
        assert_eq!(monitor.history.last().map(String::as_str), Some("df -h"));
    }

    #[test]
    fn cmd_enter_sends_the_chosen_command_at_once() {
        let (mut monitor, port) = window();
        let ctx = egui::Context::default();
        frame(&ctx, &mut monitor, Vec::new());
        frame(&ctx, &mut monitor, history_key(&ctx));
        frame(
            &ctx,
            &mut monitor,
            key(egui::Key::ArrowDown, egui::Modifiers::NONE),
        );
        assert_eq!(monitor.history_popup.as_ref().unwrap().selected, 1);
        frame(
            &ctx,
            &mut monitor,
            key(egui::Key::Enter, egui::Modifiers::COMMAND),
        );
        assert!(monitor.history_popup.is_none());
        assert_eq!(*port.0.lock().unwrap(), b"ls\r");
        assert!(monitor.input.is_empty(), "the send field kept the command");
        assert_eq!(monitor.history.last().map(String::as_str), Some("ls"));
    }

    #[test]
    fn the_answer_to_a_password_prompt_is_sent_but_not_kept_or_shown() {
        let (mut monitor, port) = window();
        monitor.push_display_line(DisplayLine {
            timestamp: "12:00:00.000".to_string(),
            timestamp_ns: 1,
            payload: "Password: ".to_string(),
            is_sent: false,
            id: Some(1),
        });
        monitor.input = "hunter2".to_string();
        monitor.send_input();
        assert_eq!(*port.0.lock().unwrap(), b"hunter2\r");
        assert_eq!(monitor.history, ["uname -a", "ls", "df -h"]);
        assert_eq!(
            monitor.storage.load_send_history(10).unwrap(),
            ["uname -a", "ls", "df -h"]
        );
        let echo = monitor.lines.back().expect("the echo");
        assert!(echo.is_sent);
        assert_eq!(echo.payload, "\u{2022}".repeat(7));
    }

    #[test]
    fn escape_closes_and_deleting_reaches_the_storage_and_the_arrows() {
        let (mut monitor, _) = window();
        let ctx = egui::Context::default();
        frame(&ctx, &mut monitor, Vec::new());
        frame(&ctx, &mut monitor, history_key(&ctx));
        frame(
            &ctx,
            &mut monitor,
            key(egui::Key::Escape, egui::Modifiers::NONE),
        );
        assert!(monitor.history_popup.is_none());

        monitor.toggle_history_popup();
        monitor.apply_history_action(HistoryAction::Delete("ls".to_string()));
        assert_eq!(monitor.history, ["uname -a", "df -h"]);
        assert_eq!(
            monitor.storage.load_send_history(10).unwrap(),
            ["uname -a", "df -h"]
        );
        assert_eq!(monitor.history_popup.as_ref().unwrap().entries.len(), 2);
        monitor.apply_history_action(HistoryAction::Clear);
        assert_eq!(monitor.history, Vec::<String>::new());
        assert_eq!(
            monitor.storage.load_send_history(10).unwrap(),
            Vec::<String>::new()
        );
    }
}

#[cfg(test)]
mod audit_fix_tests {
    use super::*;

    /// Bytes the window wrote to the port.
    #[derive(Clone, Default)]
    struct Port(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Port {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn window() -> (PortMonitorState, Port) {
        let mut monitor = PortMonitorState::new(
            "demo".to_string(),
            "115200 8N1".to_string(),
            crate::storage::SqliteStorage::open_memory().expect("storage"),
            Vec::new(),
            None,
        );
        let port = Port::default();
        monitor.writer = Some(Arc::new(std::sync::Mutex::new(Box::new(port.clone()))));
        (monitor, port)
    }

    #[test]
    fn only_the_focused_window_takes_a_menu_request() {
        assert!(owns_menu_request(true, true, false));
        assert!(!owns_menu_request(false, true, true));
        assert!(!owns_menu_request(false, true, false));
        // No window reports focus: the root window answers.
        assert!(owns_menu_request(false, false, true));
        assert!(!owns_menu_request(false, false, false));
    }

    #[test]
    fn the_open_line_is_filtered_like_the_stored_lines() {
        let plain = LineFilter::new("login");
        assert!(plain.matches("Login:"));
        assert!(!plain.matches("password"));

        let pattern = LineFilter::new("/^Log.n:$/");
        assert!(pattern.matches("Login:"));
        assert!(!pattern.matches("login:"));
        assert!(!pattern.matches("Login: x"));

        // A pattern that does not compile is a plain substring again.
        let broken = LineFilter::new("/(/");
        assert!(broken.matches("a /(/ b"));
    }

    #[test]
    fn what_is_typed_is_sent_as_typed() {
        let (mut monitor, port) = window();
        monitor.input = "  ls  ".to_string();
        monitor.send_input();
        let mut expected = b"  ls  ".to_vec();
        expected.extend_from_slice(monitor.line_ending.suffix());
        assert_eq!(*port.0.lock().unwrap(), expected);
        assert_eq!(monitor.history, ["  ls  "]);

        // Hex is still recognised behind a space.
        port.0.lock().unwrap().clear();
        monitor.input = " 0x41 42 ".to_string();
        monitor.send_input();
        assert_eq!(*port.0.lock().unwrap(), [0x41, 0x42]);

        // Blank input is sent as an empty line and not remembered.
        port.0.lock().unwrap().clear();
        monitor.input = "   ".to_string();
        monitor.send_input();
        assert_eq!(monitor.history, ["  ls  ", " 0x41 42 "]);
    }

    #[test]
    fn a_new_window_starts_after_the_highest_id() {
        let (mut monitor, _) = window();
        // Ids 10 to 12 are what is left after an older part was trimmed, so
        // the count (3) is below the last id.
        let lines: Vec<_> = (10..=12)
            .map(|id| crate::storage::StoredLine {
                id,
                timestamp_ns: id,
                payload: format!("line {id}"),
            })
            .collect();
        monitor.storage.insert_with_ids(&lines).expect("insert");
        monitor.update_lines();
        assert!(monitor.lines.is_empty(), "{:?}", monitor.lines.len());
        assert_eq!(monitor.last_id, 12);
    }

    #[test]
    fn dialogs_leave_the_keys_to_the_send_field_and_the_terminal() {
        let (monitor, _) = window();
        let ctx = egui::Context::default();
        assert!(monitor.dialog_keys_live(&ctx));

        let input = egui::Id::unique(format!("input_text_{}", monitor.view_key()));
        ctx.memory_mut(|m| m.request_focus(input));
        assert!(!monitor.dialog_keys_live(&ctx));

        let other = egui::Id::unique("a field of the dialog");
        ctx.memory_mut(|m| m.request_focus(other));
        assert!(monitor.dialog_keys_live(&ctx));
    }

    #[test]
    fn a_window_the_user_closed_is_not_open() {
        let child = std::process::Command::new("true").spawn().expect("spawn");
        let mut handle = MonitorHandle {
            child,
            shutdown: Arc::new(AtomicBool::new(false)),
        };
        handle.child.wait().expect("wait");
        assert!(!handle.is_open());
        assert_ne!(handle.id(), 0);
    }
}

#[derive(Default)]
struct Interruption {
    started: Option<std::time::Instant>,
    gap: Option<u64>,
}
impl Interruption {
    fn observe(&mut self, healthy: bool) {
        if !healthy {
            self.started.get_or_insert_with(std::time::Instant::now);
        } else if let Some(start) = self.started.take() {
            self.gap = Some(start.elapsed().as_secs().max(1));
        }
    }
}

pub(crate) fn connection_advice(reason: &str) -> &'static str {
    let text = reason.to_ascii_lowercase();
    if text.contains("host key") || text.contains("pairing") {
        "Verify the host identity and pairing on the other computer."
    } else if text.contains("busy") || text.contains("already open") {
        "Close the other app using this port, then try again."
    } else if text.contains("permission") || text.contains("access denied") {
        "Check device access permissions and whether another app holds the port."
    } else if text.contains("not open")
        || text.contains("not found")
        || text.contains("no such file")
    {
        "Check the device path and daemon. Refresh the list and reopen the port."
    } else {
        "Check that devserial is running on the selected computer and the connection is available."
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    #[test]
    fn hotplug_never_retargets_a_port() {
        let mut picker = PortConfigDialogState::new();
        picker.scan_at = Some(std::time::Instant::now());
        picker.update_devices(vec!["Bluetooth".into()], &[]);
        assert_eq!(picker.effective_port(), "");
        assert_eq!(picker.arrivals, Vec::<String>::new());
        picker.update_devices(vec!["Bluetooth".into(), "COM7".into()], &[]);
        assert!(picker.arrivals.contains(&"COM7".to_owned()));
        picker.selected_port = "COM7".into();
        picker.custom_port = "COM1".into();
        picker.update_devices(vec!["COM8".into()], &[]);
        assert_eq!(picker.effective_port(), "");
        assert_eq!(picker.removed.as_deref(), Some("COM7"));
    }
    #[test]
    fn loss_and_recovery_keep_a_gap_until_acknowledged() {
        let mut state = Interruption::default();
        for healthy in [true, false, false, true, true] {
            state.observe(healthy);
        }
        assert!(state.gap.is_some());
        assert!(state.started.is_none());
        assert!(connection_advice("Device busy").contains("other app"));
        assert!(connection_advice("permission denied").contains("permissions"));
    }
}

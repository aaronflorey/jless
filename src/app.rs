use std::fs::File;
use std::io;
use std::io::Stdout;
use std::io::Write;
use std::ops::ControlFlow;

#[cfg(feature = "clipboard")]
use arboard::{Clipboard, Error};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    self, disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use rustyline::config::{Behavior, Config};
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::Editor;

use crate::flatjson;
use crate::follow::FollowEvent;
use crate::input::Key;
use crate::input::MouseButton::{Left, WheelDown, WheelUp};
use crate::input::MouseEvent::Press;
use crate::input::TuiEvent;
use crate::input::TuiEvent::{KeyEvent, MouseEvent, WinChEvent};
use crate::jsonstringunescaper::{safe_unescape_json_string, UnescapeError};
use crate::lineprinter::js_identifier;
use crate::options::{DataFormat, Opt};
use crate::query;
use crate::screenwriter::{MessageSeverity, ScreenWriter};
use crate::search::{JumpDirection, SearchDirection, SearchState};
use crate::types::TTYDimensions;
use crate::viewer::{Action, JsonViewer, Mode};

pub struct App {
    viewer: JsonViewer,
    screen_writer: ScreenWriter,
    input_data: String,
    data_format: DataFormat,
    // Set while `viewer` shows the results of a query instead of the input.
    query: Option<ActiveQuery>,
    // The filter as last entered, valid or not, so that it can be corrected.
    last_filter: String,
    input_state: InputState,
    input_buffer: Vec<u8>,
    input_filename: String,
    search_state: SearchState,
    message: Option<(String, MessageSeverity)>,
    message_persistent: bool,
    mouse_capture_enabled: bool,
    #[cfg(test)]
    redraw_count: usize,
    #[cfg(feature = "clipboard")]
    clipboard_context: Result<Clipboard, Error>,
}

struct ActiveQuery {
    filter: String,
    input_viewer: JsonViewer,
}

// State to determine how to process the next event input.
//
// The default state accepts most commands, and also buffers
// number inputs to provide a count for movement commands.
//
// Other commands require a combination of (non-numeric) key
// presses. When one of these commands is partially inputted,
// pressing a key not part of the combination will cancel
// the combination command, and no action will be performed.
#[derive(PartialEq)]
enum InputState {
    Default,
    PendingPCommand,
    PendingYCommand,
    PendingZCommand,
    ShowingKeybindingHelp,
    WaitingForAnyKeyPress,
}

// Various things that can be copied/printed.
#[derive(Copy, Clone)]
enum ContentTarget {
    PrettyPrintedValue,
    OneLineValue,
    String,
    Key,
    DotPath,
    BracketPath,
    QueryPath,
}

#[derive(Copy, Clone)]
enum WriteFormat {
    Json,
    #[cfg(feature = "sexp")]
    Sexp,
}

enum Command {
    Quit,
    Help,
    Goto(String),
    Fold(String),
    Query(String),
    SetShowLineNumber(Option<bool>),
    SetShowRelativeLineNumber(Option<bool>),
    SetMouseCapture(Option<bool>),
    WriteFile {
        filename: String,
        overwrite_existing: bool,
        write_format: WriteFormat,
    },
    Unknown,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum HistoryDirection {
    Back,
    Forward,
}

// Help contents that we pipe to less.
const HELP: &str = std::include_str!("./jless.help");

pub const MAX_BUFFER_SIZE: usize = 9;
const BELL: &str = "\x07";

impl App {
    pub fn new(
        opt: &Opt,
        data: String,
        data_format: DataFormat,
        input_filename: String,
        stdout: Stdout,
    ) -> Result<App, String> {
        let flatjson = match Self::parse_input(data.clone(), data_format) {
            Ok(flatjson) => flatjson,
            Err(err) => return Err(format!("Unable to parse input: {err:?}")),
        };

        let mut viewer = JsonViewer::new(flatjson, opt.mode);
        viewer.scrolloff_setting = opt.scrolloff;

        let rl_config = Config::builder().behavior(Behavior::PreferTerm).build();
        let screen_writer = ScreenWriter::init(
            opt,
            stdout,
            Editor::<(), DefaultHistory>::with_config(rl_config).unwrap(),
            TTYDimensions::default(),
        );

        Ok(App {
            viewer,
            screen_writer,
            input_data: data,
            data_format,
            query: None,
            last_filter: String::new(),
            input_state: InputState::Default,
            input_buffer: vec![],
            input_filename,
            search_state: SearchState::empty(),
            message: None,
            message_persistent: false,
            mouse_capture_enabled: true,
            #[cfg(test)]
            redraw_count: 0,
            #[cfg(feature = "clipboard")]
            clipboard_context: Clipboard::new(),
        })
    }

    fn parse_input(data: String, data_format: DataFormat) -> Result<flatjson::FlatJson, String> {
        match data_format {
            DataFormat::Json => flatjson::parse_top_level_json(data),
            DataFormat::Yaml => flatjson::parse_top_level_yaml(data),
        }
    }

    pub fn run(&mut self, input: Box<dyn Iterator<Item = io::Result<TuiEvent>>>) {
        self.run_with_terminal_size(input, || terminal::size().unwrap());
    }

    fn run_with_terminal_size<F>(
        &mut self,
        input: Box<dyn Iterator<Item = io::Result<TuiEvent>>>,
        mut terminal_size: F,
    ) where
        F: FnMut() -> (u16, u16),
    {
        let dimensions = TTYDimensions::from_size(terminal_size());
        self.viewer.dimensions = dimensions.without_status_bar();
        self.screen_writer.dimensions = dimensions;
        self.draw_screen();

        let mut consecutive_errors = 0u32;
        for event in input {
            let event = match event {
                Ok(event) => {
                    consecutive_errors = 0;
                    event
                }
                Err(io_error) => {
                    consecutive_errors += 1;
                    self.set_error_message(format!("Error: {io_error}"));
                    self.draw_status_bar();
                    // Yield so we don't spin at 100% CPU and so the terminal
                    // has time to draw the error message instead of
                    // flickering. After a small burst of errors, give up
                    // and exit so the user is not trapped in a frozen UI.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    if consecutive_errors > 20 {
                        break;
                    }
                    continue;
                }
            };

            let event = match event {
                TuiEvent::Follow(follow_event) => {
                    self.handle_follow_event(follow_event);
                    self.draw_screen();
                    self.clear_message_after_draw();
                    continue;
                }
                event => event,
            };

            // This state trumps everything else. We won't do anything until the user
            // hits a key, then we will redraw the screen and return to the default input
            // state. (We ignore the actual value of the key they press.)
            if self.input_state == InputState::WaitingForAnyKeyPress {
                if matches!(event, KeyEvent(_)) {
                    self.restore_tui();
                    self.input_state = InputState::Default;
                    self.draw_screen();
                    self.message = None;
                    self.message_persistent = false;
                }
                continue;
            }

            if self.input_state == InputState::ShowingKeybindingHelp {
                if matches!(event, WinChEvent) {
                    let dimensions = TTYDimensions::from_size(terminal_size());
                    self.screen_writer.dimensions = dimensions;
                    self.viewer.perform_action(Action::ResizeViewerDimensions(
                        dimensions.without_status_bar(),
                    ));
                    self.draw_screen();
                } else {
                    self.input_state = InputState::Default;
                    self.draw_screen();
                    self.message = None;
                    self.message_persistent = false;
                }
                continue;
            }

            // If the user hits Ctrl-z, we don't modify state at all, just send SIGSTOP to
            // ourself, then loop around and process the next input.
            if matches!(event, KeyEvent(Key::Ctrl('z'))) {
                // Restore terminal prior to suspending.
                let _ = disable_raw_mode();
                let _ = execute!(
                    self.screen_writer.stdout,
                    DisableMouseCapture,
                    LeaveAlternateScreen,
                    Show
                );
                unsafe {
                    libc::kill(0, libc::SIGSTOP);
                }
                // Re-enable all the terminal settings.
                let _ = enable_raw_mode();
                self.restore_tui();
                self.draw_screen();
                continue;
            }

            // When "actively" searching, we want to show highlighted search terms.
            // We consider someone "actively" searching immediately after the start
            // of a search, and while they navigate between matches using n/N.
            //
            // Once the user moves the focused row via another input, we will no longer
            // consider them actively searching. (So scrolling, as long as it doesn't
            // result in the cursor moving, does not stop the "active" search.)
            //
            // If a user expands a node that contained a search match, then we want
            // the next jump to go to that match inside the container. To handle this
            // we'll also stop considering the search active if the collapsed state
            // of the focused row changes.
            let mut jumped_to_search_match = false;
            let focused_row_before = self.viewer.focused_row;
            let previous_collapsed_state_of_focused_row =
                self.viewer.flatjson[focused_row_before].is_collapsed();

            let action = match event {
                // Put this first so the current input state doesn't get reset
                // when resizing the window.
                WinChEvent => {
                    let dimensions = TTYDimensions::from_size(terminal_size());
                    self.screen_writer.dimensions = dimensions;
                    Some(Action::ResizeViewerDimensions(
                        dimensions.without_status_bar(),
                    ))
                }
                // Handle special input states:
                // p commands:
                event if self.input_state == InputState::PendingPCommand => {
                    let content_target = match event {
                        KeyEvent(Key::Char('p')) => Some(ContentTarget::PrettyPrintedValue),
                        KeyEvent(Key::Char('v')) => Some(ContentTarget::OneLineValue),
                        KeyEvent(Key::Char('s')) => Some(ContentTarget::String),
                        KeyEvent(Key::Char('k')) => Some(ContentTarget::Key),
                        KeyEvent(Key::Char('P')) => Some(ContentTarget::DotPath),
                        KeyEvent(Key::Char('b')) => Some(ContentTarget::BracketPath),
                        KeyEvent(Key::Char('q')) => Some(ContentTarget::QueryPath),
                        _ => None,
                    };

                    self.input_buffer.clear();

                    if let Some(content_target) = content_target {
                        if self.print_content(content_target) {
                            self.input_state = InputState::WaitingForAnyKeyPress;
                            continue;
                        }
                    }

                    self.input_state = InputState::Default;

                    None
                }
                // y commands:
                event if self.input_state == InputState::PendingYCommand => {
                    let content_target = match event {
                        KeyEvent(Key::Char('y')) => Some(ContentTarget::PrettyPrintedValue),
                        KeyEvent(Key::Char('v')) => Some(ContentTarget::OneLineValue),
                        KeyEvent(Key::Char('s')) => Some(ContentTarget::String),
                        KeyEvent(Key::Char('k')) => Some(ContentTarget::Key),
                        KeyEvent(Key::Char('p')) => Some(ContentTarget::DotPath),
                        KeyEvent(Key::Char('b')) => Some(ContentTarget::BracketPath),
                        KeyEvent(Key::Char('q')) => Some(ContentTarget::QueryPath),
                        _ => None,
                    };

                    if let Some(content_target) = content_target {
                        self.copy_content(content_target);
                    }

                    self.input_state = InputState::Default;
                    self.input_buffer.clear();

                    None
                }
                // z commands:
                event if self.input_state == InputState::PendingZCommand => {
                    let z_action = match event {
                        KeyEvent(Key::Char('t')) => Some(Action::MoveFocusedLineToTop),
                        KeyEvent(Key::Char('z')) => Some(Action::MoveFocusedLineToCenter),
                        KeyEvent(Key::Char('b')) => Some(Action::MoveFocusedLineToBottom),
                        _ => None,
                    };

                    self.input_state = InputState::Default;
                    self.input_buffer.clear();

                    z_action
                }
                // These inputs quit.
                KeyEvent(Key::Ctrl('c') | Key::Char('q')) => break,
                // Show the help page
                KeyEvent(Key::F(1)) => {
                    self.input_state = InputState::ShowingKeybindingHelp;
                    None
                }
                KeyEvent(Key::Esc) => {
                    self.input_buffer.clear();
                    self.search_state.set_no_longer_actively_searching();
                    None
                }
                // These inputs may be buffered.
                KeyEvent(Key::Char(ch @ '0'..='9')) => {
                    if ch == '0' && self.input_buffer.is_empty() {
                        Some(Action::FocusFirstSibling)
                    } else {
                        self.buffer_input(ch as u8);
                        None
                    }
                }
                KeyEvent(Key::Char('p')) => {
                    self.input_state = InputState::PendingPCommand;
                    self.input_buffer.clear();
                    self.buffer_input(b'p');
                    None
                }
                KeyEvent(Key::Char('y')) => {
                    self.input_state = InputState::PendingYCommand;
                    self.input_buffer.clear();
                    self.buffer_input(b'y');

                    None
                }
                KeyEvent(Key::Char('z')) => {
                    self.input_state = InputState::PendingZCommand;
                    self.input_buffer.clear();
                    self.buffer_input(b'z');
                    None
                }
                // These inputs always clear the input_buffer (but may use its current contents).
                KeyEvent(key) => {
                    let action = match key {
                        // These interpret the input buffer as a number.
                        Key::Up | Key::Char('k') | Key::Ctrl('p') | Key::Backspace => {
                            let lines = self.parse_input_buffer_as_number();
                            Some(Action::MoveUp(lines))
                        }
                        Key::Down | Key::Char('j') | Key::Ctrl('n') | Key::Char('\n') => {
                            let lines = self.parse_input_buffer_as_number();
                            Some(Action::MoveDown(lines))
                        }
                        Key::Ctrl('e') => {
                            let lines = self.parse_input_buffer_as_number();
                            Some(Action::ScrollDown(lines))
                        }
                        Key::Ctrl('y') => {
                            let lines = self.parse_input_buffer_as_number();
                            Some(Action::ScrollUp(lines))
                        }
                        Key::Ctrl('d') => {
                            let maybe_distance = self.maybe_parse_input_buffer_as_number();
                            Some(Action::JumpDown(maybe_distance))
                        }
                        Key::Ctrl('u') => {
                            let maybe_distance = self.maybe_parse_input_buffer_as_number();
                            Some(Action::JumpUp(maybe_distance))
                        }
                        Key::Ctrl('b') | Key::PageUp => {
                            let count = self.parse_input_buffer_as_number();
                            Some(Action::PageUp(count))
                        }
                        Key::Ctrl('f') | Key::PageDown => {
                            let count = self.parse_input_buffer_as_number();
                            Some(Action::PageDown(count))
                        }
                        Key::Char('K') => {
                            let lines = self.parse_input_buffer_as_number();
                            Some(Action::FocusPrevSibling(lines))
                        }
                        Key::Char('J') => {
                            let lines = self.parse_input_buffer_as_number();
                            Some(Action::FocusNextSibling(lines))
                        }
                        Key::Char('n') => {
                            let count = self.parse_input_buffer_as_number();
                            jumped_to_search_match = true;
                            self.jump_to_search_match(JumpDirection::Next, count)
                        }
                        Key::Char('N') => {
                            let count = self.parse_input_buffer_as_number();
                            jumped_to_search_match = true;
                            self.jump_to_search_match(JumpDirection::Prev, count)
                        }
                        key if Self::history_direction(key).is_some() => {
                            let direction = Self::history_direction(key).unwrap();
                            let available = match direction {
                                HistoryDirection::Back => self.viewer.go_back(),
                                HistoryDirection::Forward => self.viewer.go_forward(),
                            };
                            if !available {
                                let message = match direction {
                                    HistoryDirection::Back => "No previous location",
                                    HistoryDirection::Forward => "No next location",
                                };
                                self.set_warning_message(message.to_string());
                            }
                            None
                        }
                        Key::Char('g') => match self.maybe_parse_input_buffer_as_number() {
                            None => Some(Action::FocusTop),
                            Some(n) => Some(Action::JumpTo {
                                line: n - 1,
                                make_visible: false,
                            }),
                        },
                        Key::Char('G') => match self.maybe_parse_input_buffer_as_number() {
                            None => Some(Action::FocusBottom),
                            Some(n) => Some(Action::JumpTo {
                                line: n - 1,
                                make_visible: true,
                            }),
                        },
                        Key::Char('.') => {
                            let count = self.parse_input_buffer_as_number();
                            self.screen_writer
                                .scroll_focused_line_right(&self.viewer, count);
                            None
                        }
                        Key::Char(',') => {
                            let count = self.parse_input_buffer_as_number();
                            self.screen_writer
                                .scroll_focused_line_left(&self.viewer, count);
                            None
                        }
                        Key::Char('/') => {
                            let count = self.parse_input_buffer_as_number();
                            let action = self
                                .get_search_input_and_start_search(SearchDirection::Forward, count);
                            jumped_to_search_match = action.is_some();
                            action
                        }
                        Key::Char('?') => {
                            let count = self.parse_input_buffer_as_number();
                            let action = self
                                .get_search_input_and_start_search(SearchDirection::Reverse, count);
                            jumped_to_search_match = action.is_some();
                            action
                        }
                        Key::Char('*') => {
                            let count = self.parse_input_buffer_as_number();
                            let action =
                                self.start_object_key_search(SearchDirection::Forward, count);
                            jumped_to_search_match = action.is_some();
                            action
                        }
                        Key::Char('#') => {
                            let count = self.parse_input_buffer_as_number();
                            let action =
                                self.start_object_key_search(SearchDirection::Reverse, count);
                            jumped_to_search_match = action.is_some();
                            action
                        }
                        Key::Char('|') => {
                            let last_filter = self.last_filter.clone();
                            if let Some(filter) = self.readline("| ", &last_filter, "query") {
                                self.run_query(filter.trim());
                            }
                            None
                        }
                        // These ignore the input buffer
                        Key::Char('w') => Some(Action::MoveDownUntilDepthChange),
                        Key::Char('b') => Some(Action::MoveUpUntilDepthChange),
                        Key::Left | Key::Char('h') => Some(Action::MoveLeft),
                        Key::Right | Key::Char('l') => Some(Action::MoveRight),
                        Key::Char('H') => Some(Action::FocusParent),
                        Key::Char('c') => Some(Action::CollapseNodeAndSiblings),
                        Key::Char('C') => Some(Action::DeepCollapseNodeAndSiblings),
                        Key::Char('e') => Some(Action::ExpandNodeAndSiblings),
                        Key::Char('E') => Some(Action::DeepExpandNodeAndSiblings),
                        Key::Char(' ') => Some(Action::ToggleCollapsed),
                        Key::Char('^') => Some(Action::FocusFirstSibling),
                        Key::Char('$') => Some(Action::FocusLastSibling),
                        Key::Home => Some(Action::FocusTop),
                        Key::End => Some(Action::FocusBottom),
                        Key::Char('%') => Some(Action::FocusMatchingPair),
                        Key::Char('m') => Some(Action::ToggleMode),
                        Key::Char('d') => {
                            match self.viewer.decode_focused_string() {
                                Ok(_) => {
                                    // Search matches are byte offsets into the
                                    // text buffer, which the decode just changed,
                                    // so they're now stale.
                                    self.search_state.invalidate();
                                    self.set_info_message("Decoded JSON string".to_string());
                                }
                                Err(err) => {
                                    self.set_error_message(format!("Unable to decode: {err}"));
                                }
                            }
                            None
                        }
                        Key::Char('r') => {
                            crate::screenwriter::toggle_line_number_mode(
                                &mut self.screen_writer.show_line_numbers,
                                &mut self.screen_writer.show_relative_line_numbers,
                            );
                            None
                        }
                        Key::Char('<') => {
                            self.screen_writer
                                .decrease_indentation_level(self.viewer.flatjson.2 as u16);
                            None
                        }
                        Key::Char('>') => {
                            self.screen_writer.increase_indentation_level();
                            None
                        }
                        Key::Char(';') => {
                            self.screen_writer
                                .scroll_focused_line_to_an_end(&self.viewer);
                            None
                        }
                        Key::Char(':') => {
                            if let Some(command) = self.readline(":", "", "command") {
                                match Self::parse_command(&command) {
                                    Command::Quit => break,
                                    Command::Help => {
                                        self.show_help();
                                        None
                                    }
                                    Command::Goto(path) => {
                                        if path.is_empty() {
                                            self.set_warning_message(
                                                "Usage: :goto <path>".to_string(),
                                            );
                                            None
                                        } else if let Some(line) =
                                            self.viewer.flatjson.find_index_by_path(&path)
                                        {
                                            Some(Action::JumpTo {
                                                line,
                                                make_visible: true,
                                            })
                                        } else {
                                            self.set_warning_message(format!(
                                                "No matching path: {path}"
                                            ));
                                            None
                                        }
                                    }
                                    Command::Fold(depth) => match depth.trim().parse::<usize>() {
                                        Ok(depth) => {
                                            self.viewer.fold(depth);
                                            None
                                        }
                                        Err(_) => {
                                            self.set_warning_message(if depth.trim().is_empty() {
                                                "Usage: :fold <non-negative-depth>".to_string()
                                            } else {
                                                format!("Invalid fold depth: {depth}")
                                            });
                                            None
                                        }
                                    },
                                    Command::Query(filter) => {
                                        if filter.is_empty() && self.query.is_none() {
                                            self.set_warning_message(
                                                "Usage: :query <jq filter>".to_string(),
                                            );
                                        } else {
                                            self.run_query(&filter);
                                        }
                                        None
                                    }
                                    Command::SetShowLineNumber(Some(new_val)) => {
                                        self.screen_writer.show_line_numbers = new_val;
                                        None
                                    }
                                    Command::SetShowLineNumber(None) => {
                                        self.screen_writer.show_line_numbers =
                                            !self.screen_writer.show_line_numbers;
                                        None
                                    }
                                    Command::SetShowRelativeLineNumber(Some(new_val)) => {
                                        self.screen_writer.show_relative_line_numbers = new_val;
                                        None
                                    }
                                    Command::SetShowRelativeLineNumber(None) => {
                                        self.screen_writer.show_relative_line_numbers =
                                            !self.screen_writer.show_relative_line_numbers;
                                        None
                                    }
                                    Command::SetMouseCapture(new_value) => {
                                        let enabled =
                                            new_value.unwrap_or(!self.mouse_capture_enabled);
                                        self.set_mouse_capture(enabled);
                                        None
                                    }
                                    Command::WriteFile {
                                        filename,
                                        overwrite_existing,
                                        write_format,
                                    } => {
                                        self.write_contents_to_file(
                                            filename,
                                            overwrite_existing,
                                            write_format,
                                        );
                                        None
                                    }
                                    Command::Unknown => {
                                        self.set_warning_message(format!(
                                            "Unknown command: {command}"
                                        ));
                                        None
                                    }
                                }
                            } else {
                                None
                            }
                        }
                        _ => {
                            eprint!("{BELL}\r");
                            None
                        }
                    };

                    self.input_buffer.clear();

                    action
                }
                MouseEvent(me) => {
                    self.input_buffer.clear();

                    match me {
                        Press(Left, _, h) => {
                            // Ignore clicks on status bar or below.
                            if h > self.screen_writer.dimensions.without_status_bar().height {
                                continue;
                            } else {
                                Some(Action::Click(h))
                            }
                        }
                        Press(WheelUp, _, _) => Some(Action::ScrollUp(3)),
                        Press(WheelDown, _, _) => Some(Action::ScrollDown(3)),
                    }
                }
                TuiEvent::Unknown(event) => {
                    self.set_error_message(format!("Unknown terminal event: {event}"));
                    None
                }
                TuiEvent::Follow(_) => unreachable!("follow events are handled above"),
            };

            if let Some(action) = action {
                self.viewer.perform_action(action);
            }

            if jumped_to_search_match {
                self.screen_writer.scroll_line_to_search_match(
                    &self.viewer,
                    self.search_state.current_match_range(),
                );
            } else {
                // Check whether we're still actively searching. If the cursor moves,
                // we're no longer actively searching. If the focused row was expanded
                // or collapsed, we're still searching, but there's no longer a current
                // match.
                if focused_row_before != self.viewer.focused_row {
                    self.search_state.set_no_longer_actively_searching();
                } else if previous_collapsed_state_of_focused_row
                    != self.viewer.flatjson[focused_row_before].is_collapsed()
                {
                    self.search_state
                        .set_matches_visible_if_actively_searching();
                }
            }

            self.draw_screen();
            self.clear_message_after_draw();
        }
    }

    fn handle_follow_event(&mut self, event: FollowEvent) {
        match event {
            FollowEvent::Batch(batch) => {
                if let Err(error) = self.append_follow_batch(&batch) {
                    self.set_persistent_error_message(format!(
                        "Unable to ingest JSON value: {error}"
                    ));
                }
            }
            FollowEvent::Eof => {}
            FollowEvent::Error(error) => self.set_persistent_error_message(error),
        }
    }

    fn append_follow_batch(&mut self, batch: &str) -> Result<(), String> {
        let mut input_data = self.input_data.clone();
        input_data.push_str(batch);

        let flatjson = Self::parse_input(input_data.clone(), DataFormat::Json)?;
        self.input_data = input_data;

        let input_viewer = match &mut self.query {
            Some(query) => &mut query.input_viewer,
            None => &mut self.viewer,
        };
        let follow_bottom = input_viewer.is_at_bottom();
        input_viewer.replace_document(flatjson, follow_bottom);

        if let Some(query) = &self.query {
            let filter = query.filter.clone();
            if let Some(results) = self.query_results(&filter) {
                let follow_bottom = self.viewer.is_at_bottom();
                self.viewer.replace_document(results, follow_bottom);
            }
        }
        self.screen_writer.clear_document_state();
        self.search_state.invalidate();
        Ok(())
    }

    // Shows the results of running `filter` on the input, or the input itself
    // if `filter` is empty.
    fn run_query(&mut self, filter: &str) {
        self.last_filter = filter.to_string();
        if filter.is_empty() {
            self.close_query();
            return;
        }
        let Some(results) = self.query_results(filter) else {
            return;
        };

        let mut results_viewer = JsonViewer::new(results, self.viewer.mode);
        results_viewer.dimensions = self.viewer.dimensions;
        results_viewer.scrolloff_setting = self.viewer.scrolloff_setting;
        let previous_viewer = std::mem::replace(&mut self.viewer, results_viewer);

        let input_viewer = match self.query.take() {
            Some(query) => query.input_viewer,
            None => previous_viewer,
        };
        self.query = Some(ActiveQuery {
            filter: filter.to_string(),
            input_viewer,
        });
        self.screen_writer.clear_document_state();
        self.search_state.invalidate();
    }

    fn close_query(&mut self) {
        let Some(query) = self.query.take() else {
            return;
        };
        let results_viewer = std::mem::replace(&mut self.viewer, query.input_viewer);

        // The window and the mode may have changed while the input was hidden.
        self.viewer
            .perform_action(Action::ResizeViewerDimensions(results_viewer.dimensions));
        if self.viewer.mode != results_viewer.mode {
            self.viewer.perform_action(Action::ToggleMode);
        }
        self.screen_writer.clear_document_state();
        self.search_state.invalidate();
    }

    // Returns None if there is nothing to show. Problems are reported in the
    // status bar, also when they occur after the first results.
    fn query_results(&mut self, filter: &str) -> Option<flatjson::FlatJson> {
        let input_viewer = self
            .query
            .as_ref()
            .map_or(&self.viewer, |query| &query.input_viewer);
        let text = match self.data_format {
            // Includes strings that were decoded with `d`.
            DataFormat::Json => &input_viewer.flatjson.1,
            // The viewer's text for YAML is not escaped, so it can't be read back.
            DataFormat::Yaml => &self.input_data,
        };

        let mut results = String::new();
        let outcome = query::run(filter, text, self.data_format, |json| {
            results.push_str(&json);
            results.push('\n');
            ControlFlow::Continue(())
        });

        if let Err(err) = outcome {
            self.set_error_message(err);
        } else if results.is_empty() {
            self.set_warning_message("Query returned no results".to_string());
        }
        if results.is_empty() {
            return None;
        }

        match flatjson::parse_top_level_json(results) {
            Ok(flatjson) => Some(flatjson),
            Err(err) => {
                self.set_error_message(format!("Unable to show query results: {err}"));
                None
            }
        }
    }

    fn display_name(&self) -> String {
        match &self.query {
            Some(query) => format!("{} | {}", self.input_filename, query.filter),
            None => self.input_filename.clone(),
        }
    }

    pub fn restore_terminal(&mut self) {
        let _ = execute!(
            self.screen_writer.stdout,
            Show,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
    }

    fn restore_tui(&mut self) {
        let _ = execute!(self.screen_writer.stdout, Hide, EnterAlternateScreen);
        self.apply_mouse_capture_setting();
    }

    fn set_mouse_capture(&mut self, enabled: bool) {
        self.mouse_capture_enabled = enabled;
        self.apply_mouse_capture_setting();

        let message = if enabled {
            "Mouse capture enabled"
        } else {
            "Mouse capture disabled; use terminal selection to copy text"
        };
        self.set_info_message(message.to_string());
    }

    fn apply_mouse_capture_setting(&mut self) {
        if self.mouse_capture_enabled {
            let _ = execute!(self.screen_writer.stdout, EnableMouseCapture);
        } else {
            let _ = execute!(self.screen_writer.stdout, DisableMouseCapture);
        }
    }

    fn draw_screen(&mut self) {
        #[cfg(test)]
        {
            self.redraw_count += 1;
        }
        let display_name = self.display_name();
        self.screen_writer.print(
            &self.viewer,
            &self.input_buffer,
            &display_name,
            &self.search_state,
            &self.message,
            self.input_state == InputState::ShowingKeybindingHelp,
        );
    }

    fn draw_status_bar(&mut self) {
        let display_name = self.display_name();
        self.screen_writer.print_status_bar(
            &self.viewer,
            &self.input_buffer,
            &display_name,
            &self.search_state,
            &self.message,
        );
    }

    fn set_info_message(&mut self, s: String) {
        self.message_persistent = false;
        self.message = Some((s, MessageSeverity::Info));
    }

    fn set_warning_message(&mut self, s: String) {
        self.message_persistent = false;
        self.message = Some((s, MessageSeverity::Warn));
    }

    fn set_error_message(&mut self, s: String) {
        self.message_persistent = false;
        self.message = Some((s, MessageSeverity::Error));
    }

    fn set_persistent_error_message(&mut self, s: String) {
        self.message_persistent = true;
        self.message = Some((s, MessageSeverity::Error));
    }

    fn clear_message_after_draw(&mut self) {
        if !self.message_persistent {
            self.message = None;
        }
    }

    // Get user input via a readline prompt. May fail to return input if
    // the user deliberately cancels the prompt via Ctrl-C or Ctrl-D, or
    // if an actual error occurs, in which case an error message is set.
    fn readline(&mut self, prompt: &str, initial: &str, purpose: &str) -> Option<String> {
        // Rustyline reads terminal input directly while raw mode is disabled.
        // Disable mouse capture as well so mouse motion sequences are not
        // interpreted as characters in the prompt.
        let _ = execute!(self.screen_writer.stdout, DisableMouseCapture);
        let result = self.screen_writer.get_command(prompt, initial);
        self.apply_mouse_capture_setting();

        match result {
            Ok(s) => Some(s),
            // User hit Ctrl-C or Ctrl-D to cancel prompt
            Err(ReadlineError::Interrupted) | Err(ReadlineError::Eof) => None,
            Err(err) => {
                self.set_error_message(format!("Error getting {purpose}: {err}"));
                None
            }
        }
    }

    fn buffer_input(&mut self, ch: u8) {
        // Don't buffer leading 0s.
        if self.input_buffer.is_empty() && ch == b'0' {
            return;
        }

        if self.input_buffer.len() >= MAX_BUFFER_SIZE {
            self.input_buffer.rotate_left(1);
            self.input_buffer.pop();
        }
        self.input_buffer.push(ch);
    }

    fn maybe_parse_input_buffer_as_number(&mut self) -> Option<usize> {
        let n = str::parse::<usize>(std::str::from_utf8(&self.input_buffer).unwrap());
        self.input_buffer.clear();
        n.ok()
    }

    fn parse_input_buffer_as_number(&mut self) -> usize {
        self.maybe_parse_input_buffer_as_number().unwrap_or(1)
    }

    fn get_search_input_and_start_search(
        &mut self,
        direction: SearchDirection,
        jumps: usize,
    ) -> Option<Action> {
        let prompt_str = match direction {
            SearchDirection::Forward => "/",
            SearchDirection::Reverse => "?",
        };

        let search_term = self.readline(prompt_str, "", "search input")?;

        // In vim, /<CR> or ?<CR> is a longcut for repeating the previous search.
        if search_term.is_empty() {
            // This will actually set the direction of a search going forward.
            self.search_state.direction = direction;
            self.jump_to_search_match(JumpDirection::Next, jumps)
        } else {
            if self.initialize_search(direction, search_term) {
                if !self.search_state.any_matches() {
                    self.set_warning_message(self.search_state.no_matches_message());
                    None
                } else {
                    self.jump_to_search_match(JumpDirection::Next, jumps)
                }
            } else {
                None
            }
        }
    }

    fn initialize_search(&mut self, direction: SearchDirection, search_term: String) -> bool {
        match SearchState::initialize_search(search_term, &self.viewer.flatjson.1, direction) {
            Ok(ss) => {
                self.search_state = ss;
                true
            }
            Err(err_message) => {
                self.set_error_message(err_message);
                false
            }
        }
    }

    fn start_object_key_search(
        &mut self,
        direction: SearchDirection,
        jumps: usize,
    ) -> Option<Action> {
        if self.initialize_object_key_search(direction) {
            self.jump_to_search_match(JumpDirection::Next, jumps)
        } else {
            let message = match direction {
                SearchDirection::Forward => "Must be focused on Object key to use '*'",
                SearchDirection::Reverse => "Must be focused on Object key to use '#'",
            };
            self.set_warning_message(message.to_string());
            None
        }
    }

    fn initialize_object_key_search(&mut self, direction: SearchDirection) -> bool {
        if let Some(key_range) = &self.viewer.flatjson[self.viewer.focused_row].key_range {
            // Note key_range already includes quotes around key.
            let object_key = format!("{}: ", &self.viewer.flatjson.1[key_range.clone()]);
            self.initialize_search(direction, object_key)
        } else {
            false
        }
    }

    fn jump_to_search_match(
        &mut self,
        jump_direction: JumpDirection,
        jumps: usize,
    ) -> Option<Action> {
        if !self.search_state.ever_searched {
            self.set_info_message("Type / to search".to_string());
            return None;
        } else if !self.search_state.any_matches() {
            self.set_warning_message(self.search_state.no_matches_message());
            return None;
        }

        let destination = self.search_state.jump_to_match(
            self.viewer.focused_row,
            &self.viewer.flatjson,
            jump_direction,
            jumps,
        );
        Some(Action::JumpTo {
            line: destination,
            make_visible: false,
        })
    }

    fn parse_command(command: &str) -> Command {
        let mut parts = command.trim_start().splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("");
        let argument = parts.next().unwrap_or("").trim_start();

        match name {
            "h" | "help" if argument.is_empty() => Command::Help,
            "q" | "quit" | "quit()" | "exit" | "exit()" if argument.is_empty() => Command::Quit,
            "goto" => Command::Goto(argument.to_string()),
            "fold" => Command::Fold(argument.to_string()),
            "query" => Command::Query(argument.trim_end().to_string()),
            "set" => match argument.split_whitespace().collect::<Vec<_>>().as_slice() {
                [arg] => match *arg {
                    "number" => Command::SetShowLineNumber(Some(true)),
                    "number!" => Command::SetShowLineNumber(None),
                    "nonumber" => Command::SetShowLineNumber(Some(false)),
                    "relativenumber" => Command::SetShowRelativeLineNumber(Some(true)),
                    "relativenumber!" => Command::SetShowRelativeLineNumber(None),
                    "norelativenumber" => Command::SetShowRelativeLineNumber(Some(false)),
                    "mouse" => Command::SetMouseCapture(Some(true)),
                    "mouse!" => Command::SetMouseCapture(None),
                    "nomouse" => Command::SetMouseCapture(Some(false)),
                    _ => Command::Unknown,
                },
                _ => Command::Unknown,
            },
            "w" | "write" => match argument.split_whitespace().collect::<Vec<_>>().as_slice() {
                [filename] => Command::WriteFile {
                    filename: filename.to_string(),
                    overwrite_existing: false,
                    write_format: WriteFormat::Json,
                },
                _ => Command::Unknown,
            },
            "w!" | "write!" => match argument.split_whitespace().collect::<Vec<_>>().as_slice() {
                [filename] => Command::WriteFile {
                    filename: filename.to_string(),
                    overwrite_existing: true,
                    write_format: WriteFormat::Json,
                },
                _ => Command::Unknown,
            },
            #[cfg(feature = "sexp")]
            "ws" | "writesexp" => {
                match argument.split_whitespace().collect::<Vec<_>>().as_slice() {
                    [filename] => Command::WriteFile {
                        filename: filename.to_string(),
                        overwrite_existing: false,
                        write_format: WriteFormat::Sexp,
                    },
                    _ => Command::Unknown,
                }
            }
            #[cfg(feature = "sexp")]
            "ws!" | "writesexp!" => {
                match argument.split_whitespace().collect::<Vec<_>>().as_slice() {
                    [filename] => Command::WriteFile {
                        filename: filename.to_string(),
                        overwrite_existing: true,
                        write_format: WriteFormat::Sexp,
                    },
                    _ => Command::Unknown,
                }
            }
            _ => Command::Unknown,
        }
    }

    fn history_direction(key: Key) -> Option<HistoryDirection> {
        match key {
            Key::Char('[') => Some(HistoryDirection::Back),
            Key::Char(']') => Some(HistoryDirection::Forward),
            _ => None,
        }
    }

    fn show_help(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.screen_writer.stdout,
            LeaveAlternateScreen,
            DisableMouseCapture,
            Show
        );
        let help = HELP.replacen(
            "jless - a terminal JSON viewer",
            &format!(
                "jless {} - a terminal JSON viewer",
                env!("CARGO_PKG_VERSION")
            ),
            1,
        );
        let child = std::process::Command::new("less")
            .arg("-r")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::inherit())
            .spawn();

        match child {
            Ok(mut child) => {
                if let Some(ref mut stdin) = child.stdin {
                    let _ = stdin.write(help.as_bytes());
                    let _ = stdin.flush();
                }
                let _ = child.wait();
            }
            Err(err) => {
                self.set_error_message(format!("Error piping help documentation to less: {err}"));
            }
        }

        let _ = enable_raw_mode();
        self.restore_tui();
    }

    fn get_content_target_data(&self, content_target: ContentTarget) -> Result<String, String> {
        let json = &self.viewer.flatjson.1;
        let focused_row_index = self.viewer.focused_row;
        let focused_row = &self.viewer.flatjson[focused_row_index];

        let data = match content_target {
            ContentTarget::PrettyPrintedValue if focused_row.is_container() => self
                .viewer
                .flatjson
                .pretty_printed_value(focused_row_index)
                .unwrap(),
            ContentTarget::PrettyPrintedValue | ContentTarget::OneLineValue => {
                let range = focused_row.range.clone();
                json[range].to_string()
            }
            ContentTarget::String => {
                if !focused_row.is_string() {
                    return Err("Current value is not a string".to_string());
                }

                let range = focused_row.range.clone();
                let quoteless_range = (range.start + 1)..(range.end - 1);
                let string_value = &json[quoteless_range];

                match safe_unescape_json_string(string_value) {
                    Ok(unescaped) => unescaped,
                    Err(err) => {
                        return Err(format!("{err}"));
                    }
                }
            }
            ContentTarget::Key => {
                let Some(key_range) = &focused_row.key_range else {
                    return Err("No object key to copy".to_string());
                };

                let quoteless_range = (key_range.start + 1)..(key_range.end - 1);

                // Don't copy quotes in Data mode.
                if self.viewer.mode == Mode::Data
                    && js_identifier().is_match(&json[quoteless_range.clone()])
                {
                    json[quoteless_range].to_string()
                } else {
                    json[key_range.clone()].to_string()
                }
            }
            ct @ (ContentTarget::DotPath
            | ContentTarget::BracketPath
            | ContentTarget::QueryPath) => {
                let path_type = match ct {
                    ContentTarget::DotPath => flatjson::PathType::Dot,
                    ContentTarget::BracketPath => flatjson::PathType::Bracket,
                    ContentTarget::QueryPath => flatjson::PathType::Query,
                    _ => unreachable!(),
                };

                self.viewer
                    .flatjson
                    .build_path_to_node(path_type, focused_row_index)?
            }
        };

        Ok(data)
    }

    fn copy_content(&mut self, content_target: ContentTarget) {
        match self.get_content_target_data(content_target) {
            Ok(content) => {
                let focused_row = &self.viewer.flatjson[self.viewer.focused_row];

                let content_type = match content_target {
                    ContentTarget::PrettyPrintedValue if focused_row.is_container() => {
                        "pretty-printed value"
                    }
                    ContentTarget::PrettyPrintedValue | ContentTarget::OneLineValue => "value",
                    ContentTarget::String => "string contents",
                    ContentTarget::Key => "key",
                    ContentTarget::DotPath => "path",
                    ContentTarget::BracketPath => "bracketed path",
                    ContentTarget::QueryPath => "query path",
                };

                #[cfg(feature = "clipboard")]
                {
                    let native_result = match &mut self.clipboard_context {
                        Ok(clipboard) => clipboard
                            .set_text(content.as_str())
                            .map_err(|err| err.to_string()),
                        Err(err) => Err(err.to_string()),
                    };

                    match native_result {
                        Ok(()) => {
                            self.set_info_message(format!("Copied {content_type} to clipboard"));
                        }
                        Err(native_err) => match self.screen_writer.write_osc52(content.as_str()) {
                            Ok(()) => self.set_info_message(format!(
                                "Sent {content_type} to terminal clipboard via OSC 52"
                            )),
                            Err(osc_err) => self.set_error_message(format!(
                                "Unable to copy {content_type} via OSC 52 terminal clipboard: {osc_err} (native clipboard failed: {native_err})"
                            )),
                        },
                    }
                }
                #[cfg(not(feature = "clipboard"))]
                {
                    match self.screen_writer.write_osc52(content.as_str()) {
                        Ok(()) => self.set_info_message(format!(
                            "Sent {content_type} to terminal clipboard via OSC 52"
                        )),
                        Err(err) => self.set_error_message(format!(
                            "Unable to copy {content_type} via OSC 52 terminal clipboard: {err}"
                        )),
                    }
                }
            }
            Err(err) => self.set_warning_message(err),
        }
    }

    fn print_content(&mut self, content_target: ContentTarget) -> bool {
        match self.get_content_target_data(content_target) {
            Ok(content) => {
                if matches!(content_target, ContentTarget::String) {
                    let _ = disable_raw_mode();
                    let _ = execute!(
                        self.screen_writer.stdout,
                        LeaveAlternateScreen,
                        DisableMouseCapture,
                        Show
                    );

                    let pager_succeeded = match std::process::Command::new("less")
                        .arg("-r")
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::inherit())
                        .spawn()
                    {
                        Ok(mut child) => {
                            let wrote_content = match child.stdin.as_mut() {
                                Some(stdin) => {
                                    stdin.write_all(content.as_bytes()).is_ok()
                                        && stdin.flush().is_ok()
                                }
                                None => false,
                            };

                            let exited_successfully =
                                child.wait().map(|status| status.success()).unwrap_or(false);
                            wrote_content && exited_successfully
                        }
                        Err(_) => false,
                    };

                    if pager_succeeded {
                        let _ = enable_raw_mode();
                        self.restore_tui();
                        return false;
                    }

                    // Fall through to the direct print-and-wait behavior if less
                    // cannot be started or does not exit successfully.
                }

                // Exit raw mode so that the terminal interprets newlines as usual.
                let _ = disable_raw_mode();
                // Go to the main screen so that the text will persist after exiting.
                let _ = execute!(
                    self.screen_writer.stdout,
                    LeaveAlternateScreen,
                    DisableMouseCapture,
                    Show,
                    Clear(ClearType::All),
                    MoveTo(0, 0)
                );
                let _ = write!(
                    self.screen_writer.stdout,
                    "{content}\n\nPress any key to continue."
                );
                let _ = self.screen_writer.stdout.flush();
                // Go back to raw mode so we can immediately get key presses.
                let _ = enable_raw_mode();
                true
            }
            Err(err) => {
                self.set_warning_message(err);
                false
            }
        }
    }

    fn write_contents_to_file(
        &mut self,
        filename: String,
        overwrite_existing: bool,
        write_format: WriteFormat,
    ) {
        let mut file_open_options = File::options();
        file_open_options
            .read(true)
            .write(true)
            .create_new(!overwrite_existing);

        match file_open_options.open(&filename) {
            Err(err) => match err.kind() {
                io::ErrorKind::AlreadyExists => self
                    .set_error_message(format!("{filename} already exists (add ! to overwrite)")),
                _ => self.set_error_message(format!("Error opening file for writing: {err}")),
            },
            Ok(mut file) => {
                let file_contents: Result<String, UnescapeError> = match write_format {
                    WriteFormat::Json => Ok(self.viewer.flatjson.pretty_printed()),
                    #[cfg(feature = "sexp")]
                    WriteFormat::Sexp => self.viewer.flatjson.sexp_string(),
                };

                match file_contents {
                    Err(err) => {
                        self.set_error_message(format!("Error formatting file contents: {err}"))
                    }
                    Ok(file_contents) => match file.write_all(file_contents.as_bytes()) {
                        Ok(()) => self.set_info_message(format!("{filename} written")),
                        Err(err) => self.set_error_message(format!("Error writing file: {err}")),
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{App, Command, ContentTarget, HistoryDirection};
    use crate::follow::FollowEvent;
    use crate::input::{Key, TuiEvent};
    use crate::options::DataFormat;
    use crate::search::{SearchDirection, SearchState};
    use crate::viewer::{Action, Mode};
    use clap::Parser;

    #[test]
    fn parse_mouse_capture_commands() {
        assert!(matches!(
            App::parse_command("set mouse"),
            Command::SetMouseCapture(Some(true))
        ));
        assert!(matches!(
            App::parse_command("set nomouse"),
            Command::SetMouseCapture(Some(false))
        ));
        assert!(matches!(
            App::parse_command("set mouse!"),
            Command::SetMouseCapture(None)
        ));
        assert!(matches!(
            App::parse_command("set nomouse!"),
            Command::Unknown
        ));
    }

    #[test]
    fn parse_navigation_command_tails_without_splitting_paths() {
        assert!(matches!(
            App::parse_command(r#"goto input["key with spaces!"]"#),
            Command::Goto(path) if path == r#"input["key with spaces!"]"#
        ));
        assert!(matches!(
            App::parse_command("fold 12"),
            Command::Fold(depth) if depth == "12"
        ));
        assert!(matches!(App::parse_command("goto"), Command::Goto(path) if path.is_empty()));
        assert!(matches!(App::parse_command("fold -1"), Command::Fold(depth) if depth == "-1"));
    }

    #[test]
    fn history_keys_map_to_the_expected_direction() {
        assert_eq!(
            App::history_direction(crate::input::Key::Char('[')),
            Some(HistoryDirection::Back)
        );
        assert_eq!(
            App::history_direction(crate::input::Key::Char(']')),
            Some(HistoryDirection::Forward)
        );
        assert_eq!(App::history_direction(crate::input::Key::Char('j')), None);
    }

    #[test]
    fn string_content_is_unescaped_before_printing_or_paging() {
        let opt = crate::options::Opt::parse_from(["jless"]);
        let app = App::new(
            &opt,
            r#""line\n\tvalue""#.to_string(),
            crate::options::DataFormat::Json,
            "STDIN".to_string(),
            std::io::stdout(),
        )
        .unwrap();

        assert_eq!(
            app.get_content_target_data(ContentTarget::String).unwrap(),
            "line\n\tvalue"
        );
    }

    #[test]
    fn follow_batches_refresh_without_moving_focus_after_navigation() {
        let opt = crate::options::Opt::parse_from(["jless"]);
        let mut app = App::new(
            &opt,
            "1\n".to_string(),
            crate::options::DataFormat::Json,
            "STDIN".to_string(),
            std::io::stdout(),
        )
        .unwrap();

        let events = [
            TuiEvent::Follow(FollowEvent::Batch("2\n".to_string())),
            TuiEvent::KeyEvent(Key::Char('g')),
            TuiEvent::Follow(FollowEvent::Batch("3\n".to_string())),
        ];
        for event in events {
            match event {
                TuiEvent::Follow(event) => app.handle_follow_event(event),
                TuiEvent::KeyEvent(Key::Char('g')) => {
                    app.viewer.perform_action(crate::viewer::Action::FocusTop)
                }
                _ => unreachable!(),
            }
        }

        assert_eq!(app.input_data, "1\n2\n3\n");
        assert_eq!(app.viewer.focused_row, 0);
        assert_eq!(app.viewer.flatjson.0.len(), 3);
    }

    #[test]
    fn event_loop_dispatches_follow_and_terminal_events_without_waiting() {
        let opt = crate::options::Opt::parse_from(["jless"]);
        let mut app = App::new(
            &opt,
            "1\n".to_string(),
            crate::options::DataFormat::Json,
            "STDIN".to_string(),
            std::io::stdout(),
        )
        .unwrap();

        let events = [
            Ok(TuiEvent::Follow(FollowEvent::Batch("2\n".to_string()))),
            Ok(TuiEvent::KeyEvent(Key::Char('g'))),
            Ok(TuiEvent::MouseEvent(crate::input::MouseEvent::Press(
                crate::input::MouseButton::WheelUp,
                1,
                1,
            ))),
            Ok(TuiEvent::WinChEvent),
            Ok(TuiEvent::Follow(FollowEvent::Batch("3\n".to_string()))),
            Ok(TuiEvent::Follow(FollowEvent::Eof)),
            Ok(TuiEvent::KeyEvent(Key::Char('q'))),
        ];
        let mut sizes = [(80, 24), (100, 30)].into_iter();
        app.run_with_terminal_size(Box::new(events.into_iter()), || {
            sizes.next().unwrap_or((100, 30))
        });

        assert_eq!(app.input_data, "1\n2\n3\n");
        assert_eq!(app.viewer.focused_row, 0);
        assert_eq!(app.viewer.flatjson.0.len(), 3);
        assert_eq!(app.screen_writer.dimensions.width, 100);
        assert_eq!(app.viewer.dimensions.width, 100);
        assert_eq!(app.redraw_count, 7);
    }

    #[test]
    fn follow_error_keeps_accepted_values_and_persists_in_status() {
        let opt = crate::options::Opt::parse_from(["jless"]);
        let mut app = App::new(
            &opt,
            "1\n".to_string(),
            crate::options::DataFormat::Json,
            "STDIN".to_string(),
            std::io::stdout(),
        )
        .unwrap();

        app.handle_follow_event(FollowEvent::Batch("2\n".to_string()));
        app.handle_follow_event(FollowEvent::Error("invalid JSON input".to_string()));

        assert_eq!(app.viewer.flatjson.0.len(), 2);
        assert_eq!(
            app.message.as_ref().map(|(message, _)| message.as_str()),
            Some("invalid JSON input")
        );
        assert!(app.message_persistent);
        app.clear_message_after_draw();
        assert!(app.message.is_some());
    }

    #[test]
    fn follow_eof_leaves_the_populated_viewer_available() {
        let opt = crate::options::Opt::parse_from(["jless"]);
        let mut app = App::new(
            &opt,
            "1\n2\n".to_string(),
            crate::options::DataFormat::Json,
            "STDIN".to_string(),
            std::io::stdout(),
        )
        .unwrap();

        app.handle_follow_event(FollowEvent::Eof);

        assert_eq!(app.viewer.flatjson.0.len(), 2);
        assert_eq!(app.viewer.focused_row, 0);
    }

    fn app_showing(data: &str, data_format: DataFormat) -> App {
        let opt = crate::options::Opt::parse_from(["jless"]);
        App::new(
            &opt,
            data.to_string(),
            data_format,
            "input".to_string(),
            std::io::stdout(),
        )
        .unwrap()
    }

    fn message(app: &App) -> &str {
        app.message.as_ref().map_or("", |(message, _)| message)
    }

    #[test]
    fn query_replaces_the_view_and_closing_it_restores_the_input_position() {
        let mut app = app_showing(
            r#"{"users": [{"name": "a", "age": 1}, {"name": "b", "age": 2}]}"#,
            DataFormat::Json,
        );
        app.viewer.perform_action(Action::MoveDown(3));
        let focused_row = app.viewer.focused_row;

        app.run_query(".users[] | select(.age > 1)");
        assert_eq!(app.viewer.flatjson.1, r#"{ "name": "b", "age": 2 }"#);
        assert_eq!(app.viewer.focused_row, 0);

        // Another query starts from the input again, not from the results.
        app.run_query(".users | length");
        assert_eq!(app.viewer.flatjson.1, "2");

        app.viewer.perform_action(Action::ToggleMode);
        app.run_query("");
        assert!(app.viewer.flatjson.1.contains("users"));
        assert_eq!(app.viewer.focused_row, focused_row);
        assert!(app.viewer.mode == Mode::Line);
        assert!(app.query.is_none());
    }

    #[test]
    fn query_without_results_keeps_the_current_view() {
        let mut app = app_showing(r#"{"a": [1, "x"]}"#, DataFormat::Json);

        app.run_query("empty");
        assert_eq!(message(&app), "Query returned no results");
        app.run_query(".a |");
        assert!(message(&app).contains("Invalid filter"));
        assert!(app.query.is_none());

        // Results from before an error are shown together with the error.
        app.message = None;
        app.run_query(".a[] | . - 1");
        assert_eq!(app.viewer.flatjson.1, "0");
        assert!(app.message.is_some());
    }

    #[test]
    fn query_sees_decoded_strings_and_unescaped_yaml() {
        let mut app = app_showing(r#""{\"a\": 5}""#, DataFormat::Json);
        app.viewer.decode_focused_string().unwrap();
        app.run_query(".a");
        assert_eq!(app.viewer.flatjson.1, "5");

        let mut app = app_showing(r#"a: 'say "hi"'"#, DataFormat::Yaml);
        app.run_query(".a");
        assert_eq!(app.viewer.flatjson.1, r#""say \"hi\"""#);
    }

    #[test]
    fn follow_batches_update_query_results_and_the_hidden_input() {
        let mut app = app_showing("1\n2\n", DataFormat::Json);
        app.run_query("select(. > 1)");

        app.handle_follow_event(FollowEvent::Batch("3\n".to_string()));

        assert_eq!(app.viewer.flatjson.1, "2\n3");
        app.run_query("");
        assert_eq!(app.viewer.flatjson.1, "1\n2\n3");
    }

    #[test]
    fn replacing_follow_document_invalidates_navigation_and_search_state() {
        let opt = crate::options::Opt::parse_from(["jless"]);
        let mut app = App::new(
            &opt,
            "1\n2\n3\n".to_string(),
            crate::options::DataFormat::Json,
            "STDIN".to_string(),
            std::io::stdout(),
        )
        .unwrap();

        app.viewer.back_history.push(0);
        app.viewer.forward_history.push(1);
        app.search_state = SearchState::initialize_search(
            "2".to_string(),
            &app.viewer.flatjson.1,
            SearchDirection::Forward,
        )
        .unwrap();
        assert!(app.search_state.any_matches());

        app.handle_follow_event(FollowEvent::Batch("4\n".to_string()));

        assert!(app.viewer.back_history.is_empty());
        assert!(app.viewer.forward_history.is_empty());
        assert!(!app.search_state.any_matches());
        assert!(!app.search_state.showing_matches());
    }
}

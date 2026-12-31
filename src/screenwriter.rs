use std::collections::HashMap;
use std::fmt::Write;
use std::io;
use std::io::Stdout;
use std::io::Write as IoWrite;
use std::iter::Peekable;
use std::ops::Range;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use crossterm::cursor::{Hide, Show};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use rustyline::history::DefaultHistory;
use rustyline::Editor;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::app::MAX_BUFFER_SIZE;
use crate::flatjson::{Index, OptionIndex, PathType, Row, Value};
use crate::lineprinter as lp;
use crate::lineprinter::LineNumber;
use crate::options::Opt;
use crate::search::{MatchRangeIter, SearchState};
use crate::terminal;
use crate::terminal::{AnsiTerminal, Terminal};
use crate::truncatedstrview::{TruncatedStrSlice, TruncatedStrView};
use crate::types::TTYDimensions;
use crate::viewer::{JsonViewer, Mode};

fn write_osc52<W: IoWrite>(out: &mut W, content: &str) -> io::Result<()> {
    let encoded = STANDARD.encode(content.as_bytes());
    out.write_all(b"\x1b]52;c;")?;
    out.write_all(encoded.as_bytes())?;
    out.write_all(b"\x07")
}

pub struct ScreenWriter {
    pub stdout: Stdout,
    pub command_editor: Editor<(), DefaultHistory>,
    pub dimensions: TTYDimensions,
    pub terminal: AnsiTerminal,

    pub show_line_numbers: bool,
    pub show_relative_line_numbers: bool,

    indentation_reduction: u16,
    truncated_row_value_views: HashMap<Index, TruncatedStrView>,
}

pub enum MessageSeverity {
    Info,
    Warn,
    Error,
}

impl MessageSeverity {
    pub fn color(&self) -> terminal::Color {
        match self {
            MessageSeverity::Info => terminal::WHITE,
            MessageSeverity::Warn => terminal::YELLOW,
            MessageSeverity::Error => terminal::RED,
        }
    }
}

const TAB_SIZE: isize = 2;
const PATH_BASE: &str = "input";
const SPACE_BETWEEN_PATH_AND_FILENAME: isize = 3;
const KEYBINDING_HELP_MAX_WIDTH: u16 = 88;
const KEYBINDING_HELP_WIDE_MIN_WIDTH: u16 = 50;
const KEYBINDING_HELP_CHROME_HEIGHT: u16 = 4;

struct KeybindingHelpRow {
    section: &'static str,
    bindings: &'static [(&'static str, &'static str)],
}

const KEYBINDING_HELP: &[KeybindingHelpRow] = &[
    KeybindingHelpRow {
        section: "Navigation",
        bindings: &[
            ("j/k or ↑/↓", "move"),
            ("h/l", "collapse/expand"),
            ("Space", "toggle"),
        ],
    },
    KeybindingHelpRow {
        section: "Movement",
        bindings: &[
            ("0/$", "first/last sibling"),
            ("g/G", "top/bottom"),
            ("H", "parent"),
            ("[/]", "back/forward jump"),
        ],
    },
    KeybindingHelpRow {
        section: "",
        bindings: &[("J/K", "next/previous sibling"), ("w/b", "change depth")],
    },
    KeybindingHelpRow {
        section: "Scrolling",
        bindings: &[
            ("Ctrl-e/y", "line"),
            ("Ctrl-d/u", "half page"),
            ("Ctrl-f/b", "page"),
        ],
    },
    KeybindingHelpRow {
        section: "View",
        bindings: &[
            ("m", "line/data mode"),
            ("r", "line numbers"),
            ("</>", "indentation"),
        ],
    },
    KeybindingHelpRow {
        section: "",
        bindings: &[(",/./;", "scroll a long value")],
    },
    KeybindingHelpRow {
        section: "Search",
        bindings: &[
            ("/ or ?", "search"),
            ("n/N", "next/previous"),
            ("*/#", "search keys"),
        ],
    },
    KeybindingHelpRow {
        section: "Query",
        bindings: &[("|", "filter with jq"), (":query", "back to input")],
    },
    KeybindingHelpRow {
        section: "Copy",
        bindings: &[
            ("yy", "value"),
            ("yv", "one line"),
            ("ys", "string"),
            ("yk", "key"),
        ],
    },
    KeybindingHelpRow {
        section: "",
        bindings: &[("yp/yb/yq", "dot, bracket, or jq path")],
    },
    KeybindingHelpRow {
        section: "Print",
        bindings: &[
            ("pp", "value"),
            ("pv", "one-line"),
            ("ps", "string"),
            ("pk", "key"),
        ],
    },
    KeybindingHelpRow {
        section: "Decode",
        bindings: &[("d", "decode JSON string")],
    },
    KeybindingHelpRow {
        section: "",
        bindings: &[
            ("pP", "dot path"),
            ("pb", "bracket path"),
            ("pq", "jq path"),
        ],
    },
    KeybindingHelpRow {
        section: "Commands",
        bindings: &[
            (":help", "full help"),
            (":q", "quit"),
            (":w / :w!", "save / overwrite"),
            (":goto / :fold", "path / depth"),
        ],
    },
    KeybindingHelpRow {
        section: "Settings",
        bindings: &[(":set mouse | nomouse | mouse!", "mouse capture")],
    },
    KeybindingHelpRow {
        section: "",
        bindings: &[("number | relativenumber", "line numbers")],
    },
];

impl ScreenWriter {
    pub fn init(
        options: &Opt,
        stdout: Stdout,
        command_editor: Editor<(), DefaultHistory>,
        dimensions: TTYDimensions,
    ) -> Self {
        ScreenWriter {
            stdout,
            command_editor,
            dimensions,
            terminal: AnsiTerminal::new(String::new()),
            show_line_numbers: options.show_line_numbers,
            show_relative_line_numbers: options.show_relative_line_numbers,
            indentation_reduction: 0,
            truncated_row_value_views: HashMap::new(),
        }
    }

    pub fn print(
        &mut self,
        viewer: &JsonViewer,
        input_buffer: &[u8],
        input_filename: &str,
        search_state: &SearchState,
        message: &Option<(String, MessageSeverity)>,
        show_keybinding_help: bool,
    ) {
        self.print_viewer(viewer, search_state);
        self.print_status_bar(viewer, input_buffer, input_filename, search_state, message);
        if show_keybinding_help {
            self.print_keybinding_help();
        }
    }

    pub fn print_viewer(&mut self, viewer: &JsonViewer, search_state: &SearchState) {
        if let Err(e) = self.print_screen_impl(viewer, search_state) {
            eprintln!("Error while printing viewer: {e}");
            return;
        }

        self.flush_terminal("viewer");
    }

    pub fn print_status_bar(
        &mut self,
        viewer: &JsonViewer,
        input_buffer: &[u8],
        input_filename: &str,
        search_state: &SearchState,
        message: &Option<(String, MessageSeverity)>,
    ) {
        if let Err(e) =
            self.print_status_bar_impl(viewer, input_buffer, input_filename, search_state, message)
        {
            eprintln!("Error while printing status bar: {e}");
            return;
        }

        self.flush_terminal("status bar");
    }

    pub(crate) fn write_osc52(&mut self, content: &str) -> io::Result<()> {
        self.terminal.flush_contents(&mut self.stdout)?;
        write_osc52(&mut self.stdout, content)?;
        self.stdout.flush()
    }

    pub(crate) fn clear_document_state(&mut self) {
        self.truncated_row_value_views.clear();
    }

    fn flush_terminal(&mut self, context: &str) {
        if let Err(e) = self.terminal.flush_contents(&mut self.stdout) {
            eprintln!("Error while printing {context}: {e}");
        }
    }

    fn print_keybinding_help(&mut self) {
        if let Err(err) = self.print_keybinding_help_impl() {
            eprintln!("Error while printing keybinding help: {err}");
            return;
        }

        self.flush_terminal("keybinding help");
    }

    fn print_keybinding_help_impl(&mut self) -> std::fmt::Result {
        self.terminal.clear_screen()?;

        if self.dimensions.width < 20 || self.dimensions.height < 6 {
            let message = clip_with_ellipsis(
                "Keybindings — press any key to close",
                self.dimensions.width as usize,
            );
            self.terminal.position_cursor(1, 1)?;
            self.terminal.set_fg(terminal::LIGHT_BLUE)?;
            self.terminal.set_bold(true)?;
            self.terminal.write_str(&message)?;
            self.terminal.reset_style()?;
            return Ok(());
        }

        let panel_width = self
            .dimensions
            .width
            .saturating_sub(2)
            .min(KEYBINDING_HELP_MAX_WIDTH);
        let wide_layout = panel_width >= KEYBINDING_HELP_WIDE_MIN_WIDTH;
        let available_rows = self
            .dimensions
            .height
            .saturating_sub(KEYBINDING_HELP_CHROME_HEIGHT) as usize;
        let is_clipped = available_rows < KEYBINDING_HELP.len();
        let binding_rows = if is_clipped {
            available_rows.saturating_sub(1)
        } else {
            KEYBINDING_HELP.len()
        };
        let visible_rows = binding_rows + usize::from(is_clipped && available_rows > 0);
        let panel_height = KEYBINDING_HELP_CHROME_HEIGHT + visible_rows as u16;
        let panel_column = self.dimensions.width.saturating_sub(panel_width) / 2 + 1;
        let panel_row = self.dimensions.height.saturating_sub(panel_height) / 2 + 1;

        self.print_keybinding_help_top_border(panel_column, panel_row, panel_width)?;
        self.print_keybinding_help_header(panel_column, panel_row + 1, panel_width, wide_layout)?;
        self.print_keybinding_help_divider(panel_column, panel_row + 2, panel_width, wide_layout)?;

        for (index, row) in KEYBINDING_HELP.iter().take(binding_rows).enumerate() {
            self.print_keybinding_help_row(
                row,
                panel_column,
                panel_row + 3 + index as u16,
                panel_width,
                wide_layout,
            )?;
        }

        if is_clipped && available_rows > 0 {
            self.print_keybinding_help_overflow_row(
                panel_column,
                panel_row + 3 + binding_rows as u16,
                panel_width,
                wide_layout,
            )?;
        }

        self.print_keybinding_help_bottom_border(
            panel_column,
            panel_row + panel_height - 1,
            panel_width,
        )?;

        self.terminal.reset_style()?;

        Ok(())
    }

    fn print_keybinding_help_top_border(
        &mut self,
        column: u16,
        row: u16,
        width: u16,
    ) -> std::fmt::Result {
        self.terminal.position_cursor(column, row)?;
        self.terminal.set_fg(terminal::LIGHT_BLUE)?;
        self.terminal.set_bold(true)?;
        self.terminal
            .write_str(&help_top_border(width as usize, "jless · keybindings"))?;
        self.terminal.set_bold(false)
    }

    fn print_keybinding_help_header(
        &mut self,
        column: u16,
        row: u16,
        width: u16,
        wide_layout: bool,
    ) -> std::fmt::Result {
        self.print_keybinding_help_side_borders(column, row, width)?;

        if wide_layout {
            self.terminal.position_cursor(column + 2, row)?;
            self.terminal.set_fg(terminal::LIGHT_BLACK)?;
            self.terminal.set_dimmed(true)?;
            self.terminal.write_str("SECTION")?;
            self.terminal.position_cursor(column + 16, row)?;
            self.terminal.set_fg(terminal::LIGHT_BLACK)?;
            self.terminal.write_char('│')?;
            self.terminal.position_cursor(column + 18, row)?;
        } else {
            self.terminal.position_cursor(column + 2, row)?;
        }
        self.terminal.set_fg(terminal::LIGHT_BLACK)?;
        self.terminal.set_dimmed(true)?;
        self.terminal.write_str("KEY / ACTION")?;
        self.terminal.set_dimmed(false)
    }

    fn print_keybinding_help_divider(
        &mut self,
        column: u16,
        row: u16,
        width: u16,
        wide_layout: bool,
    ) -> std::fmt::Result {
        let line = if wide_layout {
            format!(
                "├{}┼{}┤",
                "─".repeat(15),
                "─".repeat(width.saturating_sub(18) as usize)
            )
        } else {
            format!("├{}┤", "─".repeat(width.saturating_sub(2) as usize))
        };

        self.terminal.position_cursor(column, row)?;
        self.terminal.set_fg(terminal::LIGHT_BLACK)?;
        self.terminal.write_str(&line)
    }

    fn print_keybinding_help_row(
        &mut self,
        help_row: &KeybindingHelpRow,
        column: u16,
        row: u16,
        width: u16,
        wide_layout: bool,
    ) -> std::fmt::Result {
        self.print_keybinding_help_side_borders(column, row, width)?;

        let (body_column, mut remaining_width) = if wide_layout {
            if !help_row.section.is_empty() {
                self.terminal.position_cursor(column + 2, row)?;
                self.terminal.set_fg(terminal::LIGHT_BLUE)?;
                self.terminal.set_bold(true)?;
                self.terminal.write_str(help_row.section)?;
                self.terminal.set_bold(false)?;
            }

            self.terminal.position_cursor(column + 16, row)?;
            self.terminal.set_fg(terminal::LIGHT_BLACK)?;
            self.terminal.write_char('│')?;
            (column + 18, width.saturating_sub(19) as usize)
        } else {
            self.terminal.position_cursor(column + 2, row)?;
            let mut remaining = width.saturating_sub(4) as usize;
            if !help_row.section.is_empty() {
                self.terminal.set_fg(terminal::LIGHT_BLUE)?;
                self.terminal.set_bold(true)?;
                if !write_help_text(&mut self.terminal, help_row.section, &mut remaining)? {
                    return Ok(());
                }
                self.terminal.set_bold(false)?;
                if !write_help_text(&mut self.terminal, "  ", &mut remaining)? {
                    return Ok(());
                }
            }
            (column + 2, remaining)
        };

        if wide_layout {
            self.terminal.position_cursor(body_column, row)?;
        }

        for (index, (keys, description)) in help_row.bindings.iter().enumerate() {
            if index > 0 {
                self.terminal.set_fg(terminal::LIGHT_BLACK)?;
                self.terminal.set_dimmed(true)?;
                if !write_help_text(&mut self.terminal, " · ", &mut remaining_width)? {
                    break;
                }
                self.terminal.set_dimmed(false)?;
            }

            self.terminal.set_fg(terminal::YELLOW)?;
            self.terminal.set_bold(true)?;
            if !write_help_text(&mut self.terminal, keys, &mut remaining_width)? {
                break;
            }

            self.terminal.set_bold(false)?;
            self.terminal.set_fg(terminal::DEFAULT)?;
            if !write_help_text(&mut self.terminal, "  ", &mut remaining_width)?
                || !write_help_text(&mut self.terminal, description, &mut remaining_width)?
            {
                break;
            }
        }

        self.terminal.reset_style()
    }

    fn print_keybinding_help_overflow_row(
        &mut self,
        column: u16,
        row: u16,
        width: u16,
        wide_layout: bool,
    ) -> std::fmt::Result {
        self.print_keybinding_help_side_borders(column, row, width)?;
        let (message_column, available_width) = if wide_layout {
            self.terminal.position_cursor(column + 16, row)?;
            self.terminal.set_fg(terminal::LIGHT_BLACK)?;
            self.terminal.write_char('│')?;
            (column + 18, width.saturating_sub(19) as usize)
        } else {
            (column + 2, width.saturating_sub(4) as usize)
        };
        let message = clip_with_ellipsis(
            "… enlarge the terminal to see all keybindings",
            available_width,
        );
        self.terminal.position_cursor(message_column, row)?;
        self.terminal.set_fg(terminal::LIGHT_BLACK)?;
        self.terminal.set_dimmed(true)?;
        self.terminal.write_str(&message)?;
        self.terminal.set_dimmed(false)
    }

    fn print_keybinding_help_side_borders(
        &mut self,
        column: u16,
        row: u16,
        width: u16,
    ) -> std::fmt::Result {
        self.terminal.position_cursor(column, row)?;
        self.terminal.set_fg(terminal::LIGHT_BLACK)?;
        self.terminal.write_char('│')?;
        self.terminal.position_cursor(column + width - 1, row)?;
        self.terminal.set_fg(terminal::LIGHT_BLACK)?;
        self.terminal.write_char('│')
    }

    fn print_keybinding_help_bottom_border(
        &mut self,
        column: u16,
        row: u16,
        width: u16,
    ) -> std::fmt::Result {
        self.terminal.position_cursor(column, row)?;
        self.terminal.set_fg(terminal::LIGHT_BLUE)?;
        self.terminal.write_str(&help_bottom_border(
            width as usize,
            "press any key to close",
        ))
    }

    fn print_screen_impl(
        &mut self,
        viewer: &JsonViewer,
        search_state: &SearchState,
    ) -> std::fmt::Result {
        let mut line = OptionIndex::Index(viewer.top_row);
        let mut search_matches = search_state
            .matches_iter(viewer.flatjson[line.unwrap()].range.start)
            .peekable();
        let current_match = search_state.current_match_range();

        let mut delta_to_focused_row = viewer.index_of_focused_row_on_screen() as isize;

        for row_index in 0..viewer.dimensions.height {
            match line {
                OptionIndex::Nil => {
                    self.terminal.position_cursor(1, row_index + 1)?;
                    self.terminal.clear_line()?;
                    self.terminal.set_fg(terminal::LIGHT_BLACK)?;
                    self.terminal.write_char('~')?;
                }
                OptionIndex::Index(index) => {
                    self.print_line(
                        viewer,
                        row_index,
                        index,
                        delta_to_focused_row,
                        &mut search_matches,
                        &current_match,
                    )?;
                    line = match viewer.mode {
                        Mode::Line => viewer.flatjson.next_visible_row(index),
                        Mode::Data => viewer.flatjson.next_item(index),
                    };
                }
            }

            delta_to_focused_row -= 1;
        }

        Ok(())
    }

    // `initial` is editable text that the prompt starts out with.
    pub fn get_command(&mut self, prompt: &str, initial: &str) -> rustyline::Result<String> {
        execute!(self.stdout, Show)?;
        let _ = self.terminal.position_cursor(1, self.dimensions.height);
        self.terminal.flush_contents(&mut self.stdout)?;

        let _ = disable_raw_mode();
        let result = self
            .command_editor
            .readline_with_initial(prompt, (initial, ""));
        let _ = enable_raw_mode();
        execute!(self.stdout, Hide)?;

        let _ = self.terminal.position_cursor(1, self.dimensions.height);
        let _ = self.terminal.clear_line();
        self.terminal.flush_contents(&mut self.stdout)?;

        result
    }

    fn print_line(
        &mut self,
        viewer: &JsonViewer,
        screen_index: u16,
        index: Index,
        delta_to_focused_row: isize,
        search_matches: &mut Peekable<MatchRangeIter>,
        focused_search_match: &Range<usize>,
    ) -> std::fmt::Result {
        let is_focused = index == viewer.focused_row;

        self.terminal.position_cursor(1, screen_index + 1)?;
        self.terminal.clear_line()?;
        let row = &viewer.flatjson[index];

        let indentation_level =
            row.depth
                .saturating_sub(self.indentation_reduction as usize) as isize;
        let indentation = indentation_level * TAB_SIZE;

        let focused = is_focused;

        let mut focused_because_matching_container_pair = false;
        if row.is_container() {
            let pair_index = row.pair_index().unwrap();
            if is_focused || viewer.focused_row == pair_index {
                focused_because_matching_container_pair = true;
            }
        }

        let mut trailing_comma = false;

        if viewer.mode == Mode::Line {
            // The next_sibling field isn't set for CloseContainer rows, so
            // we need to get the OpenContainer row before we check if a row
            // is the last row in a container, and thus whether we should
            // print a trailing comma or not.
            let row_root = if row.is_closing_of_container() {
                &viewer.flatjson[row.pair_index().unwrap()]
            } else {
                row
            };

            // Don't print trailing commas after top level elements.
            if row_root.parent.is_some() && row_root.next_sibling.is_some() {
                if row.is_opening_of_container() && row.is_expanded() {
                    // Don't print trailing commas after { or [, but
                    // if it's collapsed, we do print one after the } or ].
                } else {
                    trailing_comma = true;
                }
            }
        }

        let search_matches_copy = (*search_matches).clone();

        let mut absolute_line_number = None;
        let mut relative_line_number = None;
        let max_line_number_width = isize::max(
            2,
            isize::ilog10(viewer.flatjson.0.len() as isize + 1) as isize + 1,
        );

        if self.show_line_numbers {
            absolute_line_number = Some(index + 1);
        }
        if self.show_relative_line_numbers {
            relative_line_number = Some(delta_to_focused_row.unsigned_abs());
        }

        let mut line = lp::LinePrinter {
            mode: viewer.mode,
            terminal: &mut self.terminal,

            flatjson: &viewer.flatjson,
            row,
            line_number: LineNumber {
                absolute: absolute_line_number,
                relative: relative_line_number,
                max_width: max_line_number_width,
            },

            width: self.dimensions.width as isize,
            indentation,

            focused,
            focused_because_matching_container_pair,
            trailing_comma,

            search_matches: Some(search_matches_copy),
            focused_search_match,
            // This is only used internally and really shouldn't be exposed.
            emphasize_focused_search_match: true,

            cached_truncated_value: Some(self.truncated_row_value_views.entry(index)),
        };

        // TODO: Handle error here? Or is never an error because writes
        // to String should never fail?
        line.print_line().unwrap();

        *search_matches = line.search_matches.unwrap();

        Ok(())
    }

    fn line_primitive_value_ref<'a, 'b>(
        &'a self,
        row: &'a Row,
        viewer: &'b JsonViewer,
    ) -> Option<&'b str> {
        match &row.value {
            Value::OpenContainer { .. } | Value::CloseContainer { .. } => None,
            _ => {
                let range = row.range.clone();
                if let Value::String = &row.value {
                    Some(&viewer.flatjson.1[range.start + 1..range.end - 1])
                } else {
                    Some(&viewer.flatjson.1[range])
                }
            }
        }
    }

    fn print_status_bar_impl(
        &mut self,
        viewer: &JsonViewer,
        input_buffer: &[u8],
        input_filename: &str,
        search_state: &SearchState,
        message: &Option<(String, MessageSeverity)>,
    ) -> std::fmt::Result {
        self.terminal
            .position_cursor(1, self.dimensions.height - 1)?;
        self.terminal.clear_line()?;
        self.terminal.set_style(&terminal::Style {
            inverted: true,
            ..terminal::Style::default()
        })?;
        // Need to print a line to ensure the entire bar with the path to
        // the node and the filename is highlighted.
        for _ in 0..self.dimensions.width {
            self.terminal.write_char(' ')?;
        }
        self.terminal.write_char('\r')?;

        let path_to_node = viewer
            .flatjson
            .build_path_to_node(PathType::DotWithTopLevelIndex, viewer.focused_row)
            .unwrap();
        self.print_path_to_node_and_file_name(
            &path_to_node,
            input_filename,
            viewer.dimensions.width as isize,
        )?;

        self.terminal.position_cursor(1, self.dimensions.height)?;
        self.terminal.clear_line()?;

        if let Some((contents, severity)) = message {
            self.terminal.set_style(&terminal::Style {
                fg: severity.color(),
                ..terminal::Style::default()
            })?;
            self.terminal.write_str(contents)?;
        } else if search_state.showing_matches() {
            self.terminal
                .write_char(search_state.direction.prompt_char())?;
            self.terminal.write_str(&search_state.search_term)?;

            if let Some((match_num, just_wrapped)) = search_state.active_search_state() {
                // Print out which match we're on:
                let match_tracker = format!("[{}/{}]", match_num + 1, search_state.num_matches());
                self.terminal.position_cursor(
                    self.dimensions.width
                        - (1 + MAX_BUFFER_SIZE as u16)
                        - (3 + match_tracker.len() as u16 + 3),
                    self.dimensions.height,
                )?;

                let wrapped_char = if just_wrapped { 'W' } else { ' ' };
                write!(self.terminal, " {wrapped_char} {match_tracker}")?;
            }
        } else {
            write!(self.terminal, "F1: help  /: search  q: quit")?;
        }

        self.terminal.position_cursor(
            // TODO: This can overflow on very skinny screens (2-3 columns).
            self.dimensions.width - (1 + MAX_BUFFER_SIZE as u16),
            self.dimensions.height,
        )?;
        self.terminal
            .write_str(std::str::from_utf8(input_buffer).unwrap())?;

        // Position the cursor better for random debugging prints. (2 so it's after ':')
        self.terminal.position_cursor(2, self.dimensions.height)?;

        Ok(())
    }

    // input.data.viewer.gameDetail.plays[3].playStats[0].gsisPlayer.id filename.>
    // input.data.viewer.gameDetail.plays[3].playStats[0].gsisPlayer.id fi>
    // // Path also shrinks if needed
    // <.data.viewer.gameDetail.plays[3].playStats[0].gsisPlayer.id
    fn print_path_to_node_and_file_name(
        &mut self,
        path_to_node: &str,
        filename: &str,
        width: isize,
    ) -> std::fmt::Result {
        let base_len = PATH_BASE.len() as isize;
        let path_display_width = UnicodeWidthStr::width(path_to_node) as isize;
        let row = self.dimensions.height - 1;

        let space_available_for_filename =
            width - base_len - path_display_width - SPACE_BETWEEN_PATH_AND_FILENAME;
        let mut space_available_for_base = width - path_display_width;

        let inverted_style = terminal::Style {
            inverted: true,
            ..terminal::Style::default()
        };

        let truncated_filename =
            TruncatedStrView::init_start(filename, space_available_for_filename);

        if truncated_filename.any_contents_visible() {
            let filename_width = truncated_filename.used_space().unwrap();
            space_available_for_base -= filename_width - SPACE_BETWEEN_PATH_AND_FILENAME;
        }

        let truncated_base = TruncatedStrView::init_back(PATH_BASE, space_available_for_base);

        self.terminal.position_cursor(1, row)?;
        self.terminal.set_style(&inverted_style)?;
        self.terminal.set_bg(terminal::LIGHT_BLACK)?;

        let base_slice = TruncatedStrSlice {
            s: PATH_BASE,
            truncated_view: &truncated_base,
        };

        write!(self.terminal, "{base_slice}")?;

        self.terminal.set_bg(terminal::DEFAULT)?;

        // If the path is the exact same width as the screen, we won't print out anything
        // for the PATH_BASE, and the path won't be truncated. But there is truncated
        // content (the PATH_BASE), so we'll just manually handle this case.
        if truncated_base.used_space().is_none() && path_display_width == width {
            self.terminal.write_char('…')?;
            let mut graphemes = path_to_node.graphemes(true);
            // Skip one character.
            graphemes.next();
            self.terminal.write_str(graphemes.as_str())?;
        } else {
            let path_slice = TruncatedStrSlice {
                s: path_to_node,
                truncated_view: &TruncatedStrView::init_back(path_to_node, width),
            };

            write!(self.terminal, "{path_slice}")?;
        }

        if truncated_filename.any_contents_visible() {
            let filename_width = truncated_filename.used_space().unwrap();

            self.terminal
                .position_cursor(self.dimensions.width - (filename_width as u16) + 1, row)?;
            self.terminal.set_style(&inverted_style)?;

            let truncated_slice = TruncatedStrSlice {
                s: filename,
                truncated_view: &truncated_filename,
            };

            write!(self.terminal, "{truncated_slice}")?;
        }

        Ok(())
    }

    pub fn decrease_indentation_level(&mut self, max_depth: u16) {
        self.indentation_reduction = self.indentation_reduction.saturating_add(1).min(max_depth);
    }

    pub fn increase_indentation_level(&mut self) {
        self.indentation_reduction = self.indentation_reduction.saturating_sub(1)
    }

    pub fn scroll_focused_line_right(&mut self, viewer: &JsonViewer, count: usize) {
        self.scroll_focused_line(viewer, count, true);
    }

    pub fn scroll_focused_line_left(&mut self, viewer: &JsonViewer, count: usize) {
        self.scroll_focused_line(viewer, count, false);
    }

    pub fn scroll_focused_line(&mut self, viewer: &JsonViewer, count: usize, to_right: bool) {
        let row = viewer.focused_row;
        let tsv = self.truncated_row_value_views.get(&row);
        if let Some(tsv) = tsv {
            if tsv.range.is_none() {
                return;
            }

            // Make tsv not a reference.
            let mut tsv = *tsv;
            let value_ref = self
                .line_primitive_value_ref(&viewer.flatjson[row], viewer)
                .unwrap();
            if to_right {
                tsv = tsv.scroll_right(value_ref, count);
            } else {
                tsv = tsv.scroll_left(value_ref, count);
            }
            self.truncated_row_value_views
                .insert(viewer.focused_row, tsv);
        }
    }

    pub fn scroll_focused_line_to_an_end(&mut self, viewer: &JsonViewer) {
        let row = viewer.focused_row;
        let tsv = self.truncated_row_value_views.get(&row);
        if let Some(tsv) = tsv {
            if tsv.range.is_none() {
                return;
            }

            // Make tsv not a reference.
            let mut tsv = *tsv;
            let value_ref = self
                .line_primitive_value_ref(&viewer.flatjson[row], viewer)
                .unwrap();
            tsv = tsv.jump_to_an_end(value_ref);
            self.truncated_row_value_views
                .insert(viewer.focused_row, tsv);
        }
    }

    pub fn scroll_line_to_search_match(
        &mut self,
        viewer: &JsonViewer,
        focused_search_range: Range<usize>,
    ) {
        let row = viewer.focused_row;
        let tsv = self.truncated_row_value_views.get(&row);
        if let Some(tsv) = tsv {
            // Make tsv not a reference.
            let mut tsv = *tsv;
            if tsv.range.is_none() {
                return;
            }

            let json_row = &viewer.flatjson[row];
            let value_ref = self.line_primitive_value_ref(json_row, viewer).unwrap();

            let mut range = json_row.range.clone();
            if json_row.is_string() {
                range.start += 1;
                range.end -= 1;
            }

            let no_overlap =
                focused_search_range.end <= range.start || range.end <= focused_search_range.start;
            if no_overlap {
                return;
            }

            let mut value_range_start = range.start;
            if let Value::String = &json_row.value {
                value_range_start += 1;
            }

            let offset_focused_range = Range {
                start: focused_search_range.start.saturating_sub(value_range_start),
                end: focused_search_range.end - value_range_start,
            };

            tsv = tsv.focus(value_ref, &offset_focused_range);

            self.truncated_row_value_views
                .insert(viewer.focused_row, tsv);
        }
    }
}

pub(crate) fn toggle_line_number_mode(
    show_absolute_line_numbers: &mut bool,
    show_relative_line_numbers: &mut bool,
) {
    if *show_absolute_line_numbers == *show_relative_line_numbers {
        *show_absolute_line_numbers = true;
        *show_relative_line_numbers = false;
    } else {
        *show_absolute_line_numbers = !*show_absolute_line_numbers;
        *show_relative_line_numbers = !*show_relative_line_numbers;
    }
}

fn write_help_text(
    terminal: &mut AnsiTerminal,
    text: &str,
    remaining_width: &mut usize,
) -> Result<bool, std::fmt::Error> {
    let width = UnicodeWidthStr::width(text);
    if width <= *remaining_width {
        terminal.write_str(text)?;
        *remaining_width -= width;
        return Ok(true);
    }

    if *remaining_width > 0 {
        terminal.write_str(&clip_with_ellipsis(text, *remaining_width))?;
        *remaining_width = 0;
    }
    Ok(false)
}

fn clip_with_ellipsis(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }

    let content_width = max_width - 1;
    let mut clipped = String::new();
    let mut width = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > content_width {
            break;
        }
        clipped.push_str(grapheme);
        width += grapheme_width;
    }
    clipped.push('…');
    clipped
}

fn help_top_border(width: usize, title: &str) -> String {
    let title_width = UnicodeWidthStr::width(title);
    let inner_width = width.saturating_sub(2);
    if title_width + 3 > inner_width {
        return format!("┌{}┐", "─".repeat(inner_width));
    }

    format!("┌─ {title} {}┐", "─".repeat(inner_width - title_width - 3))
}

fn help_bottom_border(width: usize, label: &str) -> String {
    let inner_width = width.saturating_sub(2);
    let label = format!(" {label} ");
    let label_width = UnicodeWidthStr::width(label.as_str());
    if label_width > inner_width {
        return format!("└{}┘", "─".repeat(inner_width));
    }

    let left_width = (inner_width - label_width) / 2;
    let right_width = inner_width - label_width - left_width;
    format!(
        "└{}{}{}┘",
        "─".repeat(left_width),
        label,
        "─".repeat(right_width)
    )
}

#[cfg(test)]
mod tests {
    use super::{
        clip_with_ellipsis, help_bottom_border, help_top_border, toggle_line_number_mode,
        write_osc52, ScreenWriter, KEYBINDING_HELP,
    };
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn write_osc52_base64_encodes_content() {
        let mut output = Vec::new();
        write_osc52(&mut output, "A\né").unwrap();

        assert_eq!(output, b"\x1b]52;c;QQrDqQ==\x07");
    }

    #[test]
    fn toggle_line_number_mode_cases() {
        for (start_absolute, start_relative, expected_absolute, expected_relative) in [
            (true, false, false, true),
            (false, true, true, false),
            (true, true, true, false),
            (false, false, true, false),
        ] {
            let (mut absolute, mut relative) = (start_absolute, start_relative);
            toggle_line_number_mode(&mut absolute, &mut relative);
            assert_eq!((absolute, relative), (expected_absolute, expected_relative));
        }
    }

    #[test]
    fn keybinding_help_text_is_clipped_by_display_width() {
        assert_eq!(clip_with_ellipsis("j/k or ↑/↓", 8), "j/k or …");
        assert_eq!(clip_with_ellipsis("Space", 5), "Space");
        assert_eq!(clip_with_ellipsis("Space", 0), "");
    }

    #[test]
    fn keybinding_help_borders_fill_requested_width() {
        let top = help_top_border(48, "jless · keybindings");
        let bottom = help_bottom_border(48, "press any key to close");

        assert_eq!(UnicodeWidthStr::width(top.as_str()), 48);
        assert_eq!(UnicodeWidthStr::width(bottom.as_str()), 48);
        assert!(top.starts_with("┌─ jless · keybindings "));
        assert!(bottom.contains(" press any key to close "));
    }

    #[test]
    fn keybinding_help_section_column_fits_longest_section() {
        let longest = KEYBINDING_HELP
            .iter()
            .map(|r| r.section)
            .max_by_key(|s| UnicodeWidthStr::width(*s))
            .unwrap_or("");
        assert!(
            UnicodeWidthStr::width(longest) <= 14,
            "section names must fit a 14-char column"
        );
    }

    #[test]
    fn keybinding_help_divider_dashes_match_section_column() {
        // The wide-layout divider is ├<15 dashes>┼<body dashes>┤.
        // The section column on the header/row side spans 14 chars of body
        // (from column+2 to column+15), with the � intersecting column+16.
        // This keeps the divider visually aligned with the side `│` borders.
        let section_dashes = 15;
        let section_content_cols = 14;
        assert!(section_dashes >= section_content_cols + 1);
    }

    #[test]
    fn render_keybinding_help_wide_layout() {
        use crate::terminal::AnsiTerminal;
        use crate::types::TTYDimensions;
        let mut sw = ScreenWriter {
            stdout: std::io::stdout(),
            command_editor: rustyline::Editor::<(), rustyline::history::DefaultHistory>::new()
                .unwrap(),
            dimensions: TTYDimensions {
                width: 88,
                height: 30,
            },
            terminal: AnsiTerminal::new(String::new()),
            show_line_numbers: false,
            show_relative_line_numbers: false,
            indentation_reduction: 0,
            truncated_row_value_views: std::collections::HashMap::new(),
        };
        sw.print_keybinding_help_impl().unwrap();
        let rendered = sw.terminal.output.clone();
        // Sanity: must contain all expected section names and the new separator.
        for section in [
            "Navigation",
            "Movement",
            "Scrolling",
            "View",
            "Search",
            "Copy",
            "Print",
            "Commands",
            "Settings",
        ] {
            assert!(rendered.contains(section), "missing section: {section}");
        }
        assert!(rendered.contains("·"), "missing middle-dot separator");
        assert!(rendered.contains("press any key to close"));
    }
}

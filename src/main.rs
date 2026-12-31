// I don't like this rule because it changes the semantic
// structure of the code.
#![allow(clippy::collapsible_else_if)]
// Sometimes "x >= y + 1" is semantically clearer than "x > y"
#![allow(clippy::int_plus_one)]

use std::fs::File;
use std::io;
use std::io::IsTerminal;
use std::io::Read;
use std::path::Path;

use clap::Parser;
use crossterm::cursor::{Hide, Show};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};

mod app;
mod flatjson;
mod follow;
mod highlighting;
mod input;
mod jsonparser;
mod jsonstringunescaper;
mod jsontokenizer;
mod lineprinter;
mod mcp;
mod options;
mod query;
mod screenwriter;
mod search;
mod terminal;
mod truncatedstrview;
mod types;
mod viewer;
mod yamlparser;

use app::App;
use options::{DataFormat, Opt};

fn main() {
    let opt = Opt::parse();

    if opt.mcp {
        if let Err(err) = mcp::run(io::stdin().lock(), io::stdout().lock()) {
            eprintln!("MCP server error: {err}");
            std::process::exit(1);
        }
        return;
    }

    if opt.follow {
        if let Err(err) = run_follow(&opt) {
            eprintln!("{err}");
            std::process::exit(1);
        }
        return;
    }

    let (input_string, input_filename, input_is_stdin) = match get_input_and_filename(&opt) {
        Ok(input_and_filename) => input_and_filename,
        Err(err) => {
            eprintln!("Unable to get input: {err}");
            std::process::exit(1);
        }
    };

    let data_format = match determine_data_format(
        opt.data_format(),
        &input_filename,
        &input_string,
        input_is_stdin,
    ) {
        Ok(data_format) => data_format,
        Err(err) => {
            eprintln!("Unable to parse input: {err:?}");
            std::process::exit(1);
        }
    };

    if !should_start_tui(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    ) {
        print_pretty_printed_input(input_string, data_format);
        std::process::exit(0);
    }

    enable_raw_mode().unwrap();
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture, Hide).unwrap();

    let mut app = match App::new(&opt, input_string, data_format, input_filename, stdout) {
        Ok(jl) => jl,
        Err(err) => {
            let mut stdout = io::stdout();
            let _ = execute!(stdout, Show, DisableMouseCapture, LeaveAlternateScreen);
            let _ = disable_raw_mode();
            eprintln!("{err}");
            std::process::exit(1);
        }
    };

    app.run(Box::new(input::get_input()));
    app.restore_terminal();
}

fn run_follow(opt: &Opt) -> Result<(), String> {
    validate_follow_options(opt, std::io::stdin().is_terminal())?;
    let input_path = opt.input.as_deref().filter(|path| path.as_os_str() != "-");

    if std::io::stdout().is_terminal() {
        run_follow_tui(opt, input_path)
    } else {
        match input_path {
            Some(path) => follow::run_file(path, std::io::stdout().lock()),
            None => follow::run(std::io::stdin().lock(), std::io::stdout().lock()),
        }
    }
}

fn run_follow_tui(opt: &Opt, input_path: Option<&Path>) -> Result<(), String> {
    enable_raw_mode().map_err(|err| format!("Unable to enable raw mode: {err}"))?;
    let mut stdout = io::stdout();
    if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture, Hide) {
        let _ = disable_raw_mode();
        return Err(format!("Unable to initialize terminal: {err}"));
    }

    let input_filename = input_path
        .map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "STDIN".to_string());
    let receiver = match input_path {
        Some(path) => follow::spawn_file(path),
        None => follow::spawn(std::io::stdin()),
    };
    let mut events = input::get_input_with_stream(receiver);
    let initial_data = match wait_for_initial_follow_batch(&mut events) {
        Ok(Some(data)) => data,
        Ok(None) => {
            restore_terminal(&mut stdout);
            return Ok(());
        }
        Err(error) => {
            restore_terminal(&mut stdout);
            return Err(error);
        }
    };

    let mut app = match App::new(opt, initial_data, DataFormat::Json, input_filename, stdout) {
        Ok(app) => app,
        Err(error) => {
            let mut stdout = io::stdout();
            restore_terminal(&mut stdout);
            return Err(error);
        }
    };

    app.run(Box::new(events));
    app.restore_terminal();
    Ok(())
}

fn wait_for_initial_follow_batch<I>(events: &mut I) -> Result<Option<String>, String>
where
    I: Iterator<Item = io::Result<input::TuiEvent>>,
{
    loop {
        match events.next() {
            Some(Ok(input::TuiEvent::Follow(follow::FollowEvent::Batch(batch)))) => {
                return Ok(Some(batch));
            }
            Some(Ok(input::TuiEvent::Follow(follow::FollowEvent::Error(error)))) => {
                return Err(error);
            }
            Some(Ok(input::TuiEvent::Follow(follow::FollowEvent::Eof))) => {
                return Err("No complete JSON value received before stdin EOF".to_string());
            }
            Some(Ok(input::TuiEvent::KeyEvent(input::Key::Ctrl('c'))))
            | Some(Ok(input::TuiEvent::KeyEvent(input::Key::Char('q')))) => return Ok(None),
            // There is no viewer to update yet. App::run queries the current
            // terminal size when the first batch creates it, so do not buffer
            // ordinary navigation or resize events from this phase.
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(format!("Error reading terminal: {error}")),
            None => return Err("Follow input stopped before a JSON value arrived".to_string()),
        }
    }
}

fn restore_terminal(stdout: &mut io::Stdout) {
    let _ = execute!(stdout, Show, DisableMouseCapture, LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

fn validate_follow_options(opt: &Opt, stdin_is_terminal: bool) -> Result<(), String> {
    if opt.yaml {
        return Err("--follow only supports JSON input; remove --yaml".to_string());
    }

    if stdin_is_terminal
        && opt
            .input
            .as_ref()
            .is_none_or(|path| path.as_os_str() == "-")
    {
        return Err(
            "--follow requires a file or piped stdin (omit the input filename or use '-')"
                .to_string(),
        );
    }

    Ok(())
}

fn should_start_tui(_stdin_is_terminal: bool, stdout_is_terminal: bool) -> bool {
    stdout_is_terminal
}

fn print_pretty_printed_input(input: String, data_format: DataFormat) {
    // Don't try to pretty print YAML input; just pass it through.
    if data_format == DataFormat::Yaml {
        print!("{input}");
        return;
    }

    let flatjson = match flatjson::parse_top_level_json(input) {
        Ok(flatjson) => flatjson,
        Err(err) => {
            eprintln!("Unable to parse input: {err:?}");
            std::process::exit(1);
        }
    };

    print!("{}", flatjson.pretty_printed());
}

fn get_input_and_filename(opt: &Opt) -> io::Result<(String, String, bool)> {
    let mut input_string = String::new();

    let (filename, input_is_stdin) = match &opt.input {
        None => {
            if std::io::stdin().is_terminal() {
                println!("Missing filename (\"jless --help\" for help)");
                std::process::exit(1);
            }
            io::stdin().read_to_string(&mut input_string)?;
            ("STDIN".to_string(), true)
        }
        Some(path) => {
            if path.as_os_str() == "-" {
                io::stdin().read_to_string(&mut input_string)?;
                ("STDIN".to_string(), true)
            } else {
                File::open(path)?.read_to_string(&mut input_string)?;
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    false,
                )
            }
        }
    };

    Ok((input_string, filename, input_is_stdin))
}

fn determine_data_format(
    format: Option<DataFormat>,
    filename: &str,
    input: &str,
    input_is_stdin: bool,
) -> Result<DataFormat, String> {
    if let Some(format) = format {
        return Ok(format);
    }

    if input_is_stdin {
        // JSON is valid YAML, so try it first.
        let json_error = match flatjson::parse_top_level_json(input.to_owned()) {
            Ok(_) => return Ok(DataFormat::Json),
            Err(err) => err,
        };

        if flatjson::parse_top_level_yaml(input.to_owned()).is_ok() {
            return Ok(DataFormat::Yaml);
        }

        return Err(json_error);
    }

    Ok(
        match std::path::Path::new(filename)
            .extension()
            .and_then(std::ffi::OsStr::to_str)
        {
            Some("yml") | Some("yaml") => DataFormat::Yaml,
            _ => DataFormat::Json,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{
        determine_data_format, should_start_tui, validate_follow_options,
        wait_for_initial_follow_batch,
    };
    use crate::flatjson;
    use crate::follow::FollowEvent;
    use crate::input::{Key, TuiEvent};
    use crate::options::{DataFormat, Opt};
    use clap::Parser;

    #[test]
    fn startup_mode_depends_only_on_stdout_tty() {
        assert!(!should_start_tui(false, false));
        assert!(should_start_tui(false, true));
        assert!(!should_start_tui(true, false));
        assert!(should_start_tui(true, true));
    }

    #[test]
    fn unflagged_stdin_json_is_detected_as_json() {
        assert_eq!(
            determine_data_format(None, "STDIN", r#"{"key":"value"}"#, true),
            Ok(DataFormat::Json)
        );
    }

    #[test]
    fn unflagged_stdin_yaml_is_detected_as_yaml() {
        assert_eq!(
            determine_data_format(None, "STDIN", "key: value", true),
            Ok(DataFormat::Yaml)
        );
    }

    #[test]
    fn explicit_json_and_yaml_override_stdin_detection() {
        assert_eq!(
            determine_data_format(Some(DataFormat::Json), "STDIN", "key: value", true),
            Ok(DataFormat::Json)
        );
        assert_eq!(
            determine_data_format(Some(DataFormat::Yaml), "STDIN", "[", true),
            Ok(DataFormat::Yaml)
        );
    }

    #[test]
    fn named_yaml_file_uses_yaml_format() {
        assert_eq!(
            determine_data_format(None, "input.yaml", r#"{"key":"value"}"#, false),
            Ok(DataFormat::Yaml)
        );
    }

    #[test]
    fn named_unknown_extension_defaults_to_json() {
        assert_eq!(
            determine_data_format(None, "input.txt", "key: value", false),
            Ok(DataFormat::Json)
        );
    }

    #[test]
    fn named_file_called_stdin_is_not_sniffed() {
        assert_eq!(
            determine_data_format(None, "STDIN", "key: value", false),
            Ok(DataFormat::Json)
        );
    }

    #[test]
    fn invalid_stdin_preserves_json_parse_error() {
        let input = "[";
        let json_error = flatjson::parse_top_level_json(input.to_owned()).unwrap_err();

        assert_eq!(
            determine_data_format(None, "STDIN", input, true),
            Err(json_error)
        );
    }

    #[test]
    fn follow_accepts_piped_implicit_and_explicit_stdin() {
        for args in [&["jless", "--follow"][..], &["jless", "--follow", "-"][..]] {
            let opt = Opt::try_parse_from(args).unwrap();
            assert!(validate_follow_options(&opt, false).is_ok());
        }
    }

    #[test]
    fn follow_rejects_terminal_stdin_and_yaml_but_accepts_files() {
        let opt = Opt::try_parse_from(["jless", "--follow"]).unwrap();
        assert!(validate_follow_options(&opt, true)
            .unwrap_err()
            .contains("file or piped stdin"));

        let opt = Opt::try_parse_from(["jless", "--follow", "--yaml"]).unwrap();
        assert!(validate_follow_options(&opt, false)
            .unwrap_err()
            .contains("JSON"));

        let opt = Opt::try_parse_from(["jless", "--follow", "input.json"]).unwrap();
        assert!(validate_follow_options(&opt, false).is_ok());
        assert!(validate_follow_options(&opt, true).is_ok());

        let opt = Opt::try_parse_from(["jless", "--follow", "-"]).unwrap();
        assert!(validate_follow_options(&opt, true)
            .unwrap_err()
            .contains("file or piped stdin"));
        assert!(validate_follow_options(&opt, false).is_ok());
    }

    #[test]
    fn initial_follow_wait_ignores_previewer_events() {
        let mut events = vec![
            Ok(TuiEvent::WinChEvent),
            Ok(TuiEvent::MouseEvent(crate::input::MouseEvent::Press(
                crate::input::MouseButton::WheelDown,
                1,
                1,
            ))),
            Ok(TuiEvent::KeyEvent(Key::Char('g'))),
            Ok(TuiEvent::Follow(FollowEvent::Batch("{}\n".to_string()))),
        ]
        .into_iter();

        assert_eq!(
            wait_for_initial_follow_batch(&mut events),
            Ok(Some("{}\n".to_string()))
        );
    }

    #[test]
    fn initial_follow_viewer_wait_honors_quit_and_interrupt() {
        for event in [
            TuiEvent::KeyEvent(Key::Char('q')),
            TuiEvent::KeyEvent(Key::Ctrl('c')),
        ] {
            let mut events = vec![Ok(event)].into_iter();
            assert_eq!(wait_for_initial_follow_batch(&mut events), Ok(None));
        }
    }
}

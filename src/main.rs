// I don't like this rule because it changes the semantic
// structure of the code.
#![allow(clippy::collapsible_else_if)]
// Sometimes "x >= y + 1" is semantically clearer than "x > y"
#![allow(clippy::int_plus_one)]

use std::fs::File;
use std::io;
use std::io::IsTerminal;
use std::io::Read;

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
mod options;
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
    validate_follow_options(
        opt,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    )?;

    follow::run(std::io::stdin().lock(), std::io::stdout().lock())
}

fn validate_follow_options(
    opt: &Opt,
    stdin_is_terminal: bool,
    stdout_is_terminal: bool,
) -> Result<(), String> {
    if opt.yaml {
        return Err("--follow only supports JSON input; remove --yaml".to_string());
    }

    if let Some(path) = &opt.input {
        if path.as_os_str() != "-" {
            return Err(
                "--follow currently supports stdin only; omit the file or use '-'".to_string(),
            );
        }
    }

    if stdin_is_terminal {
        return Err(
            "--follow requires piped stdin (omit the input filename or use '-')".to_string(),
        );
    }

    if stdout_is_terminal {
        return Err("--follow requires redirected stdout".to_string());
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
    use super::{determine_data_format, should_start_tui, validate_follow_options};
    use crate::flatjson;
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
            assert!(validate_follow_options(&opt, false, false).is_ok());
        }
    }

    #[test]
    fn follow_rejects_terminal_stdin_yaml_files_and_terminal_stdout() {
        let opt = Opt::try_parse_from(["jless", "--follow"]).unwrap();
        assert!(validate_follow_options(&opt, true, false)
            .unwrap_err()
            .contains("piped stdin"));

        let opt = Opt::try_parse_from(["jless", "--follow", "--yaml"]).unwrap();
        assert!(validate_follow_options(&opt, false, false)
            .unwrap_err()
            .contains("JSON"));

        let opt = Opt::try_parse_from(["jless", "--follow", "input.json"]).unwrap();
        assert!(validate_follow_options(&opt, false, false)
            .unwrap_err()
            .contains("stdin"));

        let opt = Opt::try_parse_from(["jless", "--follow"]).unwrap();
        assert!(validate_follow_options(&opt, false, true)
            .unwrap_err()
            .contains("redirected stdout"));
    }
}

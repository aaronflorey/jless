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

    let (input_string, input_filename) = match get_input_and_filename(&opt) {
        Ok(input_and_filename) => input_and_filename,
        Err(err) => {
            eprintln!("Unable to get input: {err}");
            std::process::exit(1);
        }
    };

    let data_format = determine_data_format(opt.data_format(), &input_filename);

    // The TUI on macOS depends on fd 0 remaining the inherited tty so
    // that mio/kqueue can register it. A fresh `/dev/tty` open strips the
    // `O_EVTONLY` flag the kernel attaches to inherited stdio fds, which
    // makes `kevent` reject the fd with EINVAL and freezes the UI. If
    // stdin is not a terminal, we therefore fall back to non-interactive
    // pretty-print rather than entering a TUI we cannot drive.
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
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

fn get_input_and_filename(opt: &Opt) -> io::Result<(String, String)> {
    let mut input_string = String::new();

    let filename = match &opt.input {
        None => {
            if std::io::stdin().is_terminal() {
                println!("Missing filename (\"jless --help\" for help)");
                std::process::exit(1);
            }
            io::stdin().read_to_string(&mut input_string)?;
            "STDIN".to_string()
        }
        Some(path) => {
            if path.as_os_str() == "-" {
                io::stdin().read_to_string(&mut input_string)?;
                "STDIN".to_string()
            } else {
                File::open(path)?.read_to_string(&mut input_string)?;
                path.file_name().unwrap().to_string_lossy().into_owned()
            }
        }
    };

    Ok((input_string, filename))
}

fn determine_data_format(format: Option<DataFormat>, filename: &str) -> DataFormat {
    format.unwrap_or_else(|| {
        match std::path::Path::new(filename)
            .extension()
            .and_then(std::ffi::OsStr::to_str)
        {
            Some("yml") | Some("yaml") => DataFormat::Yaml,
            _ => DataFormat::Json,
        }
    })
}

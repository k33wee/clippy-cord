use std::process::ExitCode;

use cosmic_applet_clippy_cord::app::Applet;
use cosmic_applet_clippy_cord::border_process;
use cosmic_applet_clippy_cord::cli::{self, Command};

/// A command-line mode succeeded.
const SUCCESS: u8 = 0;
/// A command-line mode could not do what was asked.
const FAILURE: u8 = 1;
/// The command line does not make sense.
const USAGE: u8 = 2;

fn main() -> ExitCode {
    // The border around a recorded region is drawn by a child process of
    // the applet, on a Wayland connection of its own (see `border_process`).
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if let Some(value) = arguments
        .iter()
        .position(|argument| argument == "--border")
        .and_then(|position| arguments.get(position + 1))
    {
        return match border_process::Border::parse(value).and_then(border_process::run) {
            Ok(()) => ExitCode::from(SUCCESS),
            Err(error) => {
                eprintln!("Border: {error:#}");
                ExitCode::from(FAILURE)
            }
        };
    }
    // Scripting modes come first; with none of them, the applet runs.
    let command = match cli::parse(arguments) {
        Ok(None) => return applet(),
        Ok(Some(command)) => command,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(USAGE);
        }
    };
    ExitCode::from(run(command))
}

/// A command-line mode. Returns the process's exit code.
fn run(command: Command) -> u8 {
    match command {
        Command::Help => {
            println!("{}", cli::USAGE);
            SUCCESS
        }
        Command::Check => {
            // The report is the output; the encoder probes explain themselves on stderr.
            print!("{}", cli::check());
            SUCCESS
        }
        Command::Stop => match cli::stop() {
            Ok(true) => {
                eprintln!("Recording stopped and saved.");
                SUCCESS
            }
            Ok(false) => {
                eprintln!("Clippy Cord is not recording anything.");
                FAILURE
            }
            Err(error) => {
                eprintln!("Cannot reach the running Clippy Cord: {error:#}");
                FAILURE
            }
        },
        Command::Record(recording) => {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("Cannot start: {error}");
                    return FAILURE;
                }
            };
            match runtime.block_on(cli::record(&recording)) {
                Ok(path) => {
                    // The last line of output is the file, for scripts.
                    println!("{}", path.display());
                    SUCCESS
                }
                Err(error) => {
                    eprintln!("{error:#}");
                    FAILURE
                }
            }
        }
    }
}

/// The panel applet, or the standalone window.
fn applet() -> ExitCode {
    let mut standalone = std::env::var_os("COSMIC_PANEL_NAME").is_none();
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            // `--toggle` is a short-lived process: it asks and exits.
            "--toggle" | "-t" => {
                if let Err(error) = cosmic_applet_clippy_cord::ipc::send_toggle() {
                    eprintln!("Failed to toggle Clippy Cord: {error}");
                    return ExitCode::from(FAILURE);
                }
                return ExitCode::from(SUCCESS);
            }
            "--standalone" => standalone = true,
            // Everything else was settled by the command-line parsing.
            _ => {}
        }
    }
    let run = if standalone {
        cosmic::app::run::<Applet>(
            cosmic::app::Settings::default()
                .size(cosmic::iced::Size::new(480.0, 760.0))
                .exit_on_close(false),
            true,
        )
    } else {
        cosmic::applet::run::<Applet>(false)
    };
    if let Err(error) = run {
        eprintln!("Clippy Cord stopped: {error}");
        return ExitCode::from(FAILURE);
    }
    ExitCode::from(SUCCESS)
}

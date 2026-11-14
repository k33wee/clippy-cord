use cosmic_applet_clippy_cord::app::Applet;

fn main() -> cosmic::iced::Result {
    let mut standalone = std::env::var_os("COSMIC_PANEL_NAME").is_none();
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            "--toggle" | "-t" => {
                if let Err(error) = cosmic_applet_clippy_cord::ipc::send_toggle() {
                    eprintln!("Failed to toggle Clippy Cord: {error}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            "--standalone" => standalone = true,
            "--help" | "-h" => {
                println!(
                    "Clippy Cord - focused screen recording for COSMIC\n\n\
                     Usage: cosmic-applet-clippy-cord [--standalone]\n\
                            cosmic-applet-clippy-cord --toggle\n\n\
                     Add Clippy Cord in COSMIC Settings -> Desktop -> Panel -> Applets.\n\
                     Without a panel host, a regular recording window opens instead.\n\n\
                     Keyboard shortcut:\n\
                       COSMIC Settings -> Keyboard -> Custom Shortcuts\n\
                       Name:     Clippy Cord\n\
                       Command:  cosmic-applet-clippy-cord --toggle\n\
                       Shortcut: the keys you want\n\n\
                     --toggle asks the running applet to open centered on the active screen."
                );
                return Ok(());
            }
            _ => {
                eprintln!("Unknown option: {argument}. Use --help for usage.");
                std::process::exit(2);
            }
        }
    }
    if standalone {
        cosmic::app::run::<Applet>(
            cosmic::app::Settings::default()
                .size(cosmic::iced::Size::new(480.0, 760.0))
                .exit_on_close(false),
            true,
        )
    } else {
        cosmic::applet::run::<Applet>(false)
    }
}

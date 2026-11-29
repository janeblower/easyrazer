//! `easyrazer-service`: the EasyRazer Windows service and the commands that manage it.

#[macro_use]
mod log;
mod data;
mod desktop;
mod hub;
mod launch;
mod observer;
mod run;
mod scm;
mod sessions;
mod sys;
mod tray;
mod update;
mod watch;

use std::process::ExitCode;

const USAGE: &str = "usage: easyrazer-service <run|--console|install|uninstall|start|stop|ping|update|drivers <install|uninstall|restore>>";

fn main() -> ExitCode {
    let command = std::env::args().nth(1);
    let result = match command.as_deref() {
        Some("run") => run::dispatch().map_err(std::io::Error::other),
        Some("--console") => run::console(),
        Some(observer::WATCH) => observer::run(),
        Some("install") => scm::install(),
        Some("uninstall") => scm::uninstall(),
        Some("start") => scm::start(),
        Some("stop") => scm::stop(),
        Some("ping") => ping(),
        Some("update") => update(),
        Some("drivers") => match drivers(std::env::args().nth(2).as_deref()) {
            Some(result) => result.map_err(std::io::Error::other),
            None => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("easyrazer-service: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The hidshim drivers built into this program, for the installer: run with the service
/// stopped, so no pad or keyboard is open.
fn drivers(action: Option<&str>) -> Option<Result<(), String>> {
    use easyrazer_backend::gamepad::drivers;
    Some(match action? {
        "install" => drivers::install(false, || {}),
        "uninstall" => drivers::uninstall(|| {}),
        "restore" => drivers::restore(),
        _ => return None,
    })
}

/// Asks the service to install the latest release and prints how it goes; needs an elevated
/// prompt, like the window's button.
fn update() -> std::io::Result<()> {
    use easyrazer_api::dto::UpdateStage;
    use easyrazer_api::{Api, Client, Event, Notice, Options, PIPE_NAME, Role, Trust};
    let options = Options {
        name: PIPE_NAME.into(),
        role: Role::Launcher,
        version: run::VERSION.into(),
        trust: Trust::Service,
    };
    let (client, notices) = Client::connect(options)?;
    client.install_update().map_err(std::io::Error::other)?;
    while let Some(notice) = notices.recv() {
        let Notice::Event(Event::Update(stage)) = notice else { continue };
        println!("{stage:?}");
        match stage {
            UpdateStage::Installing => return Ok(()),
            UpdateStage::Failed(e) => return Err(std::io::Error::other(e)),
            _ => {}
        }
    }
    Err(std::io::Error::other("the service went away"))
}

/// Checks the installed service answers, at which level it sees this process, and that it
/// reads and writes its settings.
fn ping() -> std::io::Result<()> {
    use easyrazer_api::{Api, Client, Options, PIPE_NAME, Role, Trust};
    let options = Options {
        name: PIPE_NAME.into(),
        role: Role::Launcher,
        version: run::VERSION.into(),
        trust: Trust::Service,
    };
    let (client, _) = Client::connect(options)?;
    println!("level: {:?}", client.level());
    println!("ping: {:?}", client.ping());
    println!("echo_high: {:?}", client.echo_high("hello".into()));
    println!("devices: {:?}", client.devices());
    let settings = client.app_settings();
    println!("app_settings: {settings:?}");
    // Writes the settings file without changing it; refused below High.
    match &settings {
        Ok(s) => println!(
            "set_check_updates({0}): {1:?}",
            s.check_updates,
            client.set_check_updates(s.check_updates)
        ),
        // The value is unknown, so a write might change it; show the refusal instead.
        Err(_) => println!("set_language: {:?}", client.set_language(String::new())),
    }
    Ok(())
}

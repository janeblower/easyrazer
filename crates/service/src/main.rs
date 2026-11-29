//! `easyrazer-service`: the EasyRazer Windows service and the commands that manage it.

#[macro_use]
mod log;
mod data;
mod hub;
mod run;
mod scm;
mod sys;

use std::process::ExitCode;

const USAGE: &str = "usage: easyrazer-service <run|--console|install|uninstall|start|stop|ping>";

fn main() -> ExitCode {
    let command = std::env::args().nth(1);
    let result = match command.as_deref() {
        Some("run") => run::dispatch().map_err(std::io::Error::other),
        Some("--console") => run::console(),
        Some("install") => scm::install(),
        Some("uninstall") => scm::uninstall(),
        Some("start") => scm::start(),
        Some("stop") => scm::stop(),
        Some("ping") => ping(),
        // The elevated helper a console run without administrator rights starts for drivers.
        Some(action) if action.starts_with("--gamepad-") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            easyrazer_backend::gamepad::driver_helper(action, &args).map_err(std::io::Error::other)
        }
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

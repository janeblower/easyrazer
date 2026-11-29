//! `easyrazer-service`: the EasyRazer Windows service and the commands that manage it.

#[macro_use]
mod log;
mod data;
mod run;
mod scm;
mod sys;

use std::process::ExitCode;

const USAGE: &str = "usage: easyrazer-service <run|--console|install|uninstall|start|stop|ping>";

fn main() -> ExitCode {
    let command = std::env::args().nth(1);
    let result = match command.as_deref() {
        Some("run") => run::dispatch().map_err(std::io::Error::other),
        Some("--console") => {
            run::console();
            Ok(())
        }
        Some("install") => scm::install(),
        Some("uninstall") => scm::uninstall(),
        Some("start") => scm::start(),
        Some("stop") => scm::stop(),
        Some("ping") => ping(),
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

/// Checks the installed service answers, and at which level it sees this process.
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
    Ok(())
}

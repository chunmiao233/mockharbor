mod api;
mod cli;
mod db;
mod error;
mod http;
mod id;
mod json;
mod query;
mod routes;
mod server;
mod state;
mod static_files;
mod watch;

use std::io::{self, Read};
use std::process::ExitCode;
use std::sync::Arc;

use cli::Cli;
use db::DbState;
use routes::RouteTable;
use state::AppState;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    let bytes = match load_database(&cli) {
        Ok(bytes) => bytes,
        Err(message) => {
            eprintln!("mockharbor: {message}");
            return ExitCode::from(2);
        }
    };

    let db = match DbState::from_bytes(&bytes) {
        Ok(db) => db,
        Err(error) => {
            eprintln!("mockharbor: invalid database: {error}");
            return ExitCode::from(2);
        }
    };

    let db = Arc::new(db);
    let snapshot = db.snapshot();

    let routes = match &cli.routes {
        Some(path) => match RouteTable::from_file(path.as_path(), snapshot.as_ref()) {
            Ok(routes) => routes,
            Err(error) => {
                eprintln!("mockharbor: invalid routes: {error}");
                return ExitCode::from(2);
            }
        },
        None => RouteTable::empty(),
    };

    let state = AppState::from_cli(&cli, db, routes);

    match server::run(&cli, state).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mockharbor: server failed: {error}");
            ExitCode::from(1)
        }
    }
}

fn load_database(cli: &Cli) -> Result<Vec<u8>, &'static str> {
    if cli.is_stdin() {
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .read_to_end(&mut bytes)
            .map_err(|_| "failed to read database from stdin")?;
        Ok(bytes)
    } else {
        std::fs::read(&cli.db).map_err(|_| "failed to read database file")
    }
}

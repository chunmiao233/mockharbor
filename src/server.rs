use std::io::{self, Write};
use std::net::SocketAddr;

use tokio::net::TcpListener;

use crate::cli::Cli;
use crate::http;
use crate::state::AppState;

pub async fn run(cli: &Cli, state: AppState) -> io::Result<()> {
    let bind_address = SocketAddr::new(cli.host, cli.port);
    let listener = TcpListener::bind(bind_address).await?;

    let local_address = listener.local_addr()?;
    announce(local_address)?;

    http::serve(listener, state).await;
    Ok(())
}

fn announce(address: SocketAddr) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Listening on http://{address}")?;
    stdout.flush()
}

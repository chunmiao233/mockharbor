use std::net::IpAddr;
use std::path::{Path, PathBuf};

use clap::error::ErrorKind;
use clap::Parser;

const MAX_DELAY_MS: u64 = 60_000;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "mockharbor",
    version,
    about = "Turn a JSON file into a realistic REST API in seconds"
)]
pub struct Cli {
    /// IPv4 or IPv6 address literal to listen on.
    #[arg(
        long,
        value_name = "IP",
        default_value = "127.0.0.1",
        value_parser = parse_host
    )]
    pub host: IpAddr,

    /// TCP port to listen on; 0 lets the operating system choose a port.
    #[arg(
        long,
        value_name = "PORT",
        default_value = "3000",
        value_parser = parse_port
    )]
    pub port: u16,

    /// Delay every HTTP request by this many milliseconds (0-60000).
    #[arg(
        long = "delay",
        value_name = "MS",
        default_value = "0",
        value_parser = parse_delay
    )]
    pub delay_ms: u64,

    /// Serve static files from this directory.
    #[arg(long = "static", value_name = "DIR")]
    pub static_dir: Option<PathBuf>,

    /// Load custom route mappings from this JSON file.
    #[arg(long, value_name = "FILE")]
    pub routes: Option<PathBuf>,

    /// Disable CORS response headers.
    #[arg(long = "no-cors")]
    pub no_cors: bool,

    /// Reject all write requests with HTTP 405.
    #[arg(long = "read-only")]
    pub read_only: bool,

    /// Reload the database file when its modification time or length changes.
    #[arg(long)]
    pub watch: bool,

    /// JSON database file, or '-' to read one complete JSON document from stdin.
    #[arg(value_name = "DB")]
    pub db: PathBuf,
}

impl Cli {
    pub fn parse() -> Self {
        match Self::try_parse_validated() {
            Ok(cli) => cli,
            Err(error) => error.exit(),
        }
    }

    fn try_parse_validated() -> Result<Self, clap::Error> {
        let cli = <Self as Parser>::try_parse()?;
        cli.validate()?;
        Ok(cli)
    }

    fn validate(&self) -> Result<(), clap::Error> {
        if self.watch && self.is_stdin() {
            return Err(clap::Error::raw(
                ErrorKind::ArgumentConflict,
                "--watch cannot be used when the database is read from stdin",
            ));
        }
        Ok(())
    }

    pub fn is_stdin(&self) -> bool {
        self.db == Path::new("-")
    }
}

fn parse_host(value: &str) -> Result<IpAddr, String> {
    value
        .parse::<IpAddr>()
        .map_err(|_| "host must be an IPv4 or IPv6 address literal".to_owned())
}

fn parse_port(value: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .map_err(|_| "port must be an integer from 0 to 65535".to_owned())
}

fn parse_delay(value: &str) -> Result<u64, String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|_| "delay must be an integer from 0 to 60000".to_owned())?;
    if parsed > MAX_DELAY_MS {
        return Err("delay must be an integer from 0 to 60000".to_owned());
    }
    Ok(parsed)
}

//! BoxCraft remote provider server: standalone OpenSSH subsystem by default, plus an opt-in
//! authenticated HTTP listener (`boxcraft-server web`) for browser (`boxcraft-web`) clients.
mod web;

use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser)]
#[command(version = boxcraft_engine::DISPLAY_VERSION, about = "Serve authenticated BoxCraft remote provider requests")]
struct Args {
    /// Inventory file, defaulting to the server account's library (stdio SSH subsystem mode).
    #[arg(long)]
    library: Option<PathBuf>,
    /// Allow supported disk start and power operations. Defaults to read-only (stdio mode).
    #[arg(long)]
    allow_power: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the remote provider RPC over authenticated HTTP for browser (boxcraft-web) clients.
    Web {
        /// Address and port to bind. Loopback-only unless --allow-remote-bind is also set.
        #[arg(long, default_value = "127.0.0.1:8698")]
        listen: SocketAddr,
        /// Explicitly allow binding a non-loopback address (put TLS in front of this listener).
        #[arg(long)]
        allow_remote_bind: bool,
        /// Private file holding the bearer token; created with a random token if absent (mode 0600 enforced on Unix; on Windows place it in a user-private directory).
        #[arg(long)]
        token_file: PathBuf,
        /// Inventory file, defaulting to the server account's library.
        #[arg(long)]
        library: Option<PathBuf>,
        /// Allow supported disk start and power operations. Defaults to read-only.
        #[arg(long)]
        allow_power: bool,
        /// Allow authenticated clients to read guest screen frames. Off by default, separate from power and input.
        #[arg(long)]
        allow_preview: bool,
        /// Allow authenticated clients to send keyboard and pointer input to running guests. Off by default, separate from power and preview.
        #[arg(long)]
        allow_input: bool,
        /// Exact browser Origin URL allowed via CORS (repeatable, e.g. https://boxcraft.example.com).
        #[arg(long = "allow-origin")]
        allow_origins: Vec<String>,
        /// Optional built boxcraft-web directory to serve on `/` (same origin, no CORS needed).
        #[arg(long)]
        static_dir: Option<PathBuf>,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    match args.command {
        None => boxcraft_provider::serve(args.library, args.allow_power),
        Some(Command::Web {
            listen,
            allow_remote_bind,
            token_file,
            library,
            allow_power,
            allow_preview,
            allow_input,
            allow_origins,
            static_dir,
        }) => web::serve(web::Config {
            listen,
            allow_remote_bind,
            token_file,
            library,
            allow_power,
            allow_preview,
            allow_input,
            allow_origins,
            static_dir,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stdio_and_web_cli_modes() {
        let stdio = Args::try_parse_from(["boxcraft-server", "--allow-power"]).unwrap();
        assert!(stdio.allow_power);
        assert!(stdio.command.is_none());

        let web = Args::try_parse_from([
            "boxcraft-server",
            "web",
            "--token-file",
            "/tmp/token",
            "--allow-origin",
            "https://web.example.com",
            "--allow-power",
            "--allow-preview",
            "--allow-input",
        ])
        .unwrap();
        match web.command {
            Some(Command::Web {
                listen,
                allow_remote_bind,
                allow_power,
                allow_preview,
                allow_input,
                allow_origins,
                ..
            }) => {
                assert_eq!(listen.to_string(), "127.0.0.1:8698");
                assert!(!allow_remote_bind);
                assert!(allow_power);
                assert!(allow_preview);
                assert!(allow_input);
                assert_eq!(allow_origins, vec!["https://web.example.com"]);
            }
            None => panic!("expected web subcommand"),
        }
    }
}

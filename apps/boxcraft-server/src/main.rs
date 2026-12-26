//! BoxCraft remote provider server: standalone OpenSSH subsystem by default, plus an opt-in
//! authenticated HTTP listener (`boxcraft-server web`) and scoped grant manager (`boxcraft-server grant`).
mod grants;
mod web;

use boxcraft_engine::MachineId;
use clap::{Parser, Subcommand};
use std::io::{ErrorKind, Write};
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
        /// Private file holding a single static bearer token; created if absent (mode 0600 on Unix).
        /// Required unless --grants-file is set.
        #[arg(long, required_unless_present = "grants_file")]
        token_file: Option<PathBuf>,
        /// Private JSON store of per-VM scoped, expiring, revocable grants and host identity
        /// fingerprint (mode 0600 on Unix). Reloaded live on each request. Required unless --token-file is set.
        #[arg(long, required_unless_present = "token_file")]
        grants_file: Option<PathBuf>,
        /// Inventory file, defaulting to the server account's library.
        #[arg(long)]
        library: Option<PathBuf>,
        /// Allow supported disk start and power operations (server ceiling for grants). Defaults to read-only.
        #[arg(long)]
        allow_power: bool,
        /// Allow authenticated clients to read guest screen frames (server ceiling for grants). Off by default.
        #[arg(long)]
        allow_preview: bool,
        /// Allow authenticated clients to send keyboard and pointer input (server ceiling for grants). Off by default.
        #[arg(long)]
        allow_input: bool,
        /// Exact browser Origin URL allowed via CORS (repeatable, e.g. https://boxcraft.example.com).
        #[arg(long = "allow-origin")]
        allow_origins: Vec<String>,
        /// Optional built boxcraft-web directory to serve on `/` (same origin, no CORS needed).
        #[arg(long)]
        static_dir: Option<PathBuf>,
    },
    /// Manage scoped, expiring, revocable access grants and inspect the host identity fingerprint.
    Grant {
        #[command(subcommand)]
        action: GrantAction,
    },
    /// Create, list, or revoke short-lived one-time pairing codes for browser/client enrollment.
    Pair {
        #[command(subcommand)]
        action: PairAction,
    },
}

#[derive(clap::Args)]
struct ScopeArgs {
    /// Private grants store file (created with mode 0600 on Unix if absent).
    #[arg(long)]
    grants_file: PathBuf,
    /// Human-readable client label (1 to 80 printable ASCII characters).
    #[arg(long)]
    label: String,
    /// Restrict access to one or more machine UUIDs (repeatable). Omit to allow the whole library.
    #[arg(long = "machine")]
    machines: Vec<MachineId>,
    /// Permit disk start and power controls (bounded by the running server's --allow-power flag).
    #[arg(long)]
    allow_power: bool,
    /// Permit guest screen preview frames (bounded by the running server's --allow-preview flag).
    #[arg(long)]
    allow_preview: bool,
    /// Permit guest keyboard and pointer input (bounded by the running server's --allow-input flag).
    #[arg(long)]
    allow_input: bool,
    /// Grant lifetime in seconds (60 to 2592000; defaults to 3600 = 1 hour).
    #[arg(long, default_value_t = grants::DEFAULT_TTL_SECONDS)]
    ttl_seconds: u64,
}

#[derive(clap::Args)]
struct RevokeArgs {
    /// Private grants store file.
    #[arg(long)]
    grants_file: PathBuf,
    /// Entry ID to revoke (required unless --all is set).
    #[arg(long, required_unless_present = "all", conflicts_with = "all")]
    id: Option<String>,
    /// Revoke every matching entry in the store.
    #[arg(long, conflicts_with = "id")]
    all: bool,
}

#[derive(Subcommand)]
enum PairAction {
    /// Issue a short-lived one-time pairing code (prints the code and host fingerprint once; only a SHA-256 digest is saved).
    Create {
        #[command(flatten)]
        scope: ScopeArgs,
        /// Pairing code lifetime in seconds (30 to 900; defaults to 300 = 5 minutes).
        #[arg(long, default_value_t = grants::DEFAULT_PAIR_TTL_SECONDS)]
        code_ttl_seconds: u64,
    },
    /// List pending pairing codes without printing raw codes or hashes.
    List {
        /// Private grants store file.
        #[arg(long)]
        grants_file: PathBuf,
    },
    /// Cancel one pending pairing code by ID or cancel all pending codes immediately.
    Revoke(RevokeArgs),
}

#[derive(Subcommand)]
enum GrantAction {
    /// Issue a new expiring bearer grant (prints the raw token once; only its SHA-256 digest is saved).
    Create(ScopeArgs),
    /// List grant metadata without printing any bearer tokens or token hashes.
    List {
        /// Private grants store file.
        #[arg(long)]
        grants_file: PathBuf,
    },
    /// Revoke one grant by ID or revoke all active grants immediately (no server restart required).
    Revoke(RevokeArgs),
    /// Print this server's stable SHA-256 host identity fingerprint for out-of-band verification.
    Fingerprint {
        /// Existing private grants store file.
        #[arg(long)]
        grants_file: PathBuf,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    boxcraft_engine::init_sandbox_trampoline();
    let args = Args::parse();
    match args.command {
        None => boxcraft_provider::serve(args.library, args.allow_power),
        Some(Command::Web {
            listen,
            allow_remote_bind,
            token_file,
            grants_file,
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
            grants_file,
            library,
            allow_power,
            allow_preview,
            allow_input,
            allow_origins,
            static_dir,
        }),
        Some(Command::Grant { action }) => match action {
            GrantAction::Create(scope) => {
                let issued = grants::create_grant(
                    &scope.grants_file,
                    grants::CreateSpec {
                        label: scope.label,
                        machines: scope.machines,
                        power: scope.allow_power,
                        preview: scope.allow_preview,
                        input: scope.allow_input,
                        ttl_seconds: scope.ttl_seconds,
                    },
                )?;
                print_line(&serde_json::to_string_pretty(&issued)?).map_err(|error| {
                    format!("The grant was created but not shown: {error}. Revoke {} and try again.", issued.id)
                })?;
                Ok(())
            }
            GrantAction::List { grants_file } => {
                let listing = grants::list_grants(&grants_file)?;
                emit(&serde_json::to_string_pretty(&listing)?)?;
                Ok(())
            }
            GrantAction::Revoke(revoke) => {
                let outcome = grants::revoke_grant(&revoke.grants_file, revoke.id.as_deref(), revoke.all)?;
                emit(&serde_json::to_string_pretty(&outcome)?)?;
                Ok(())
            }
            GrantAction::Fingerprint { grants_file } => {
                let host_fingerprint = grants::read_fingerprint(&grants_file)?;
                emit(&serde_json::json!({ "host_fingerprint": host_fingerprint }).to_string())?;
                Ok(())
            }
        },
        Some(Command::Pair { action }) => match action {
            PairAction::Create { scope, code_ttl_seconds } => {
                let issued = grants::create_pair_code(
                    &scope.grants_file,
                    grants::CreatePairSpec {
                        label: scope.label,
                        machines: scope.machines,
                        power: scope.allow_power,
                        preview: scope.allow_preview,
                        input: scope.allow_input,
                        grant_ttl_seconds: scope.ttl_seconds,
                        code_ttl_seconds,
                    },
                )?;
                print_line(&serde_json::to_string_pretty(&issued)?).map_err(|error| {
                    format!("The pairing code was created but not shown: {error}. Revoke {} and try again.", issued.id)
                })?;
                Ok(())
            }
            PairAction::List { grants_file } => {
                let listing = grants::list_pair_codes(&grants_file)?;
                emit(&serde_json::to_string_pretty(&listing)?)?;
                Ok(())
            }
            PairAction::Revoke(revoke) => {
                let outcome = grants::revoke_pair_code(&revoke.grants_file, revoke.id.as_deref(), revoke.all)?;
                emit(&serde_json::to_string_pretty(&outcome)?)?;
                Ok(())
            }
        },
    }
}

fn print_line(text: &str) -> std::io::Result<()> {
    let mut output = std::io::stdout().lock();
    writeln!(output, "{text}")?;
    output.flush()
}

/// Print one line to standard output. When its reader is gone, as in `grant list | head`, nobody
/// wants the rest, so that is no error.
fn emit(text: &str) -> std::io::Result<()> {
    match print_line(text) {
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stdio_web_and_grant_cli_modes() {
        let stdio = Args::try_parse_from(["boxcraft-server", "--allow-power"]).unwrap();
        assert!(stdio.allow_power);
        assert!(stdio.command.is_none());

        // Web mode requires at least one of --token-file or --grants-file.
        assert!(Args::try_parse_from(["boxcraft-server", "web"]).is_err());

        let web = Args::try_parse_from([
            "boxcraft-server",
            "web",
            "--token-file",
            "/tmp/token",
            "--grants-file",
            "/tmp/grants.json",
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
                token_file,
                grants_file,
                allow_power,
                allow_preview,
                allow_input,
                allow_origins,
                ..
            }) => {
                assert_eq!(listen.to_string(), "127.0.0.1:8698");
                assert!(!allow_remote_bind);
                assert_eq!(token_file, Some(PathBuf::from("/tmp/token")));
                assert_eq!(grants_file, Some(PathBuf::from("/tmp/grants.json")));
                assert!(allow_power);
                assert!(allow_preview);
                assert!(allow_input);
                assert_eq!(allow_origins, vec!["https://web.example.com"]);
            }
            _ => panic!("expected web subcommand"),
        }

        let id = MachineId::new_v4();
        let grant_create = Args::try_parse_from([
            "boxcraft-server",
            "grant",
            "create",
            "--grants-file",
            "/tmp/grants.json",
            "--label",
            "My laptop",
            "--machine",
            &id.to_string(),
            "--allow-preview",
            "--ttl-seconds",
            "900",
        ])
        .unwrap();
        match grant_create.command {
            Some(Command::Grant { action: GrantAction::Create(scope) }) => {
                assert_eq!(scope.label, "My laptop");
                assert_eq!(scope.machines, vec![id]);
                assert!(!scope.allow_power);
                assert!(scope.allow_preview);
                assert!(!scope.allow_input);
                assert_eq!(scope.ttl_seconds, 900);
            }
            _ => panic!("expected grant create subcommand"),
        }

        assert!(
            Args::try_parse_from(["boxcraft-server", "grant", "revoke", "--grants-file", "/tmp/grants.json"]).is_err()
        );
        assert!(
            Args::try_parse_from(["boxcraft-server", "grant", "revoke", "--grants-file", "/tmp/grants.json", "--all",])
                .is_ok()
        );

        let pair_create = Args::try_parse_from([
            "boxcraft-server",
            "pair",
            "create",
            "--grants-file",
            "/tmp/grants.json",
            "--label",
            "Linux browser",
            "--machine",
            &id.to_string(),
            "--allow-preview",
            "--allow-input",
            "--ttl-seconds",
            "1800",
            "--code-ttl-seconds",
            "120",
        ])
        .unwrap();
        match pair_create.command {
            Some(Command::Pair { action: PairAction::Create { scope, code_ttl_seconds } }) => {
                assert_eq!(scope.label, "Linux browser");
                assert_eq!(scope.machines, vec![id]);
                assert!(!scope.allow_power);
                assert!(scope.allow_preview);
                assert!(scope.allow_input);
                assert_eq!(scope.ttl_seconds, 1800);
                assert_eq!(code_ttl_seconds, 120);
            }
            _ => panic!("expected pair create subcommand"),
        }
        assert!(Args::try_parse_from(["boxcraft-server", "pair", "list", "--grants-file", "/tmp/grants.json"]).is_ok());
        assert!(
            Args::try_parse_from(["boxcraft-server", "pair", "revoke", "--grants-file", "/tmp/grants.json"]).is_err()
        );
        assert!(
            Args::try_parse_from(["boxcraft-server", "pair", "revoke", "--grants-file", "/tmp/grants.json", "--all"])
                .is_ok()
        );
    }
}

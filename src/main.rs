mod client;
mod protocol;
mod registry;
mod runner;
mod tls;
mod tus;
mod tus_client;
#[cfg(windows)]
mod windows;
mod wire;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use std::{net::IpAddr, path::PathBuf};

#[derive(Parser)]
#[command(
    version,
    about = "Direct remote runners for AI tools",
    arg_required_else_help = true,
    after_help = "Examples:\n  fsc runner create --name deploy --domain wss://runner.example.com --daemon\n  fsc runner list\n  fsc connect --link 'fsc://host/name/token' --exec 'pwd'\n\nUse 'fsc <command> --help' for detailed options. Connection links grant shell access."
)]
struct Cli {
    /// Runner state directory (Unix: ~/.local/state/fsc; Windows: %LOCALAPPDATA%\fsc).
    #[arg(long, global = true, env = "FSC_STATE_DIR")]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create, inspect, start, stop and remove named runners.
    Runner {
        #[command(subcommand)]
        action: RunnerAction,
    },
    /// Connect using a link; execute commands, upload with tus, or download files.
    #[command(
        after_help = "Examples:\n  fsc connect --link-file ./runner.link --exec 'pwd' --exec 'ls -la'\n  fsc connect --link-file ./runner.link --upload ./build.tar --to build.tar\n  fsc connect --link-file ./runner.link --download build.tar --output ./copy.tar\n\nWith no --exec/--upload/--download, read exec/cancel requests as NDJSON from stdin.\nUpload state is retained after interruption; repeat the same command to resume."
    )]
    Connect(Connect),
}

#[derive(Subcommand)]
enum RunnerAction {
    /// Register and start a runner; omitting --ttl keeps it running until stopped.
    #[command(
        after_help = "Examples:\n  fsc runner create --name deploy --port 30653 --domain wss://runner.example.com --daemon\n  fsc runner create --name temporary --ttl 300 --transport tcp --bind 127.0.0.1\n  fsc runner create --name direct --transport tls --tls-cert cert.pem --tls-key key.pem --daemon\n\n--domain advertises an existing route; it does not configure DNS or the web server.\nThe udp transport uses QUIC. tus uploads use HTTP(S) on the same numeric TCP port."
    )]
    Create(Create),
    /// List registered runners and their current status, without connection secrets.
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Restart a stopped runner with its saved settings and a new connection token.
    Start {
        #[arg(long)]
        name: String,
        /// Keep the runner attached to this terminal instead of daemonizing.
        #[arg(long)]
        foreground: bool,
    },
    /// Stop a runner and cancel its active command process groups.
    Stop(Named),
    /// Stop a runner and delete its saved configuration; retain uploaded user files.
    Remove(Named),
}

#[derive(Args)]
struct Named {
    #[arg(long)]
    name: String,
}

#[derive(Args, Clone, serde::Serialize, serde::Deserialize)]
pub struct Create {
    /// Connection transport; udp uses QUIC, tls uses encrypted raw TCP.
    #[arg(long, visible_alias = "protocol", value_enum, default_value_t = protocol::Transport::Wss)]
    transport: protocol::Transport,
    /// Unique saved runner name (letters, digits, underscores and hyphens).
    #[arg(long)]
    name: String,
    /// Local listener port; independent of the public port in --domain.
    #[arg(long, default_value_t = 30653)]
    port: u16,
    /// Lifetime in seconds from listener readiness; omit for an unlimited lifetime.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    ttl: Option<u64>,
    /// Public transport://host[:port] origin, already routed to this runner.
    #[arg(long)]
    domain: Option<String>,
    /// Bind address; WSS with --domain defaults to loopback, direct modes to 0.0.0.0.
    #[arg(long)]
    bind: Option<IpAddr>,
    /// Advertised IP/hostname without --domain; use this when behind NAT.
    #[arg(long, conflicts_with = "domain")]
    host: Option<String>,
    /// Default working directory and base for relative transfer paths; not a sandbox.
    #[arg(long, default_value = ".")]
    root: PathBuf,
    /// PEM certificate chain for direct TLS (not needed behind the local TLS proxy).
    #[arg(long, env = "FSC_TLS_CERT", requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// PEM private key matching --tls-cert.
    #[arg(long, env = "FSC_TLS_KEY", requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// Unencrypted development connection; permitted only on loopback.
    #[arg(long, conflicts_with_all = ["domain", "tls_cert", "tls_key"])]
    local_plaintext: bool,
    /// Explicitly allow unencrypted TCP on a non-loopback interface.
    #[arg(long)]
    allow_insecure: bool,
    /// Maximum simultaneous commands across all clients.
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u16).range(1..=256))]
    max_jobs: u16,
    /// Maximum active file transfers across all clients.
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u16).range(1..=32))]
    max_transfers: u16,
    /// Maximum simultaneous network connections, including handshakes.
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u16).range(1..=128))]
    max_connections: u16,
    /// Maximum size of one tus upload, in bytes.
    #[arg(long, default_value_t = 68_719_476_736)]
    max_upload_bytes: u64,
    /// Detach after reporting a ready link; does not install a boot service.
    #[arg(long)]
    daemon: bool,
}

#[derive(Args)]
pub struct Connect {
    /// Explicitly allow an unencrypted TCP link to a non-loopback host.
    #[arg(long)]
    allow_insecure: bool,
    /// Secret connection link. FSC_LINK or --link-file avoids putting it in argv.
    #[arg(
        long,
        env = "FSC_LINK",
        hide_env_values = true,
        conflicts_with = "link_file"
    )]
    link: Option<String>,
    #[arg(long, required_unless_present = "link")]
    /// Read the secret link from a local file instead of the process arguments.
    link_file: Option<PathBuf>,
    /// Run one or more commands concurrently, then exit.
    #[arg(long = "exec", conflicts_with_all = ["upload", "download"])]
    commands: Vec<String>,
    #[arg(long, requires = "to", conflicts_with = "download")]
    /// Local file to upload using resumable tus.
    upload: Option<PathBuf>,
    #[arg(long, requires = "upload")]
    /// Remote destination relative to the runner working directory; must not exist.
    to: Option<String>,
    #[arg(long, requires = "output")]
    /// Remote file to download, relative to the runner working directory.
    download: Option<String>,
    #[arg(long, requires = "download")]
    /// New local path for the downloaded file.
    output: Option<PathBuf>,
    /// Persistent upload URL and file identity; allows resuming after client restarts.
    #[arg(long, requires = "upload")]
    resume_state: Option<PathBuf>,
    /// Additional trusted CA certificate for direct TLS.
    #[arg(long)]
    ca_cert: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    #[cfg(windows)]
    windows::prevent_stdio_inheritance()?;
    tls::provider().install_default().ok();
    let cli = Cli::parse();
    match cli.command {
        Action::Runner { action } => {
            let directory = registry::directory(cli.state_dir)?;
            match action {
                RunnerAction::Create(args) => registry::create(args, &directory).await,
                RunnerAction::List { json } => registry::list(&directory, json).await,
                RunnerAction::Start { name, foreground } => {
                    registry::start(&directory, &name, foreground).await
                }
                RunnerAction::Stop(named) => registry::stop(&directory, &named.name).await,
                RunnerAction::Remove(named) => registry::remove(&directory, &named.name).await,
            }
        }
        Action::Connect(args) => client::run(args).await,
    }
}

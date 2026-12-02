use clap::{Parser, Subcommand};
use pp_profile::Profile;
use pp_server::{NodeClient, RuntimeToken, server_router};
use pp_store::Store;
use std::{
    error::Error,
    fs, io,
    net::SocketAddr,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

const INSTALLATION_ACCOUNT: &str = "local";

#[derive(Parser)]
#[command(version, about = "Self-hosted sandbox runtime")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the HTTP API and local scheduler.
    Server {
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: SocketAddr,
        #[arg(long, default_value = "paperplanes.sqlite3")]
        database: PathBuf,
        /// Path to the JSON file of bearer-token hashes and scopes.
        #[arg(long)]
        token_file: PathBuf,
        /// Directory of JSON workload profiles to register in place of the defaults.
        #[arg(long)]
        profiles_dir: Option<PathBuf>,
        #[arg(long, default_value = "127.0.0.1:8081")]
        node: SocketAddr,
        #[arg(long, default_value = "/etc/paperplanes/node.token")]
        node_token_file: PathBuf,
        /// Maximum number of active and starting sandboxes across the server.
        #[arg(long, default_value = "64")]
        max_sandboxes: NonZeroU32,
        /// Use the embedded driver for local API development.
        #[arg(long)]
        fake: bool,
    },
    /// Start the Linux Firecracker node on a loopback address.
    Node {
        #[arg(long, default_value = "127.0.0.1:8081")]
        bind: SocketAddr,
        #[arg(long, default_value = "/etc/paperplanes/node.token")]
        token_file: PathBuf,
        #[arg(long, default_value = "/var/lib/paperplanes/assets")]
        assets: PathBuf,
        #[arg(long, default_value = "/var/lib/paperplanes/node")]
        state: PathBuf,
        #[arg(long, default_value = "/usr/local/bin/jailer")]
        jailer: PathBuf,
        #[arg(long, default_value = "/usr/local/bin/firecracker")]
        firecracker: PathBuf,
    },
    /// Print the runtime build and contract versions.
    Version,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let cli = Cli::parse();
    tracing_subscriber::fmt::init();
    let (bind, router) = match cli.command {
        Command::Server {
            bind,
            database,
            token_file,
            profiles_dir,
            node,
            node_token_file,
            max_sandboxes,
            fake,
        } => {
            let token = RuntimeToken::from_hash_file(&fs::read_to_string(token_file)?)?;
            let profiles = match profiles_dir {
                Some(dir) => load_profiles(&dir)?,
                None => pp_profile::built_in_profiles()?,
            };
            let store = Store::open(&database, INSTALLATION_ACCOUNT)?;
            let node = if fake {
                None
            } else {
                Some(NodeClient::new(node, fs::read_to_string(node_token_file)?)?)
            };
            (
                bind,
                server_router(store, token, &profiles, node, max_sandboxes)?,
            )
        }
        Command::Node {
            bind,
            token_file,
            assets,
            state,
            jailer,
            firecracker,
        } => {
            if !bind.ip().is_loopback() {
                return Err(io::Error::other("the node must bind to a loopback address").into());
            }
            (
                bind,
                start_node(&token_file, &assets, &state, &jailer, &firecracker)?,
            )
        }
        Command::Version => {
            println!(
                "paperplanes {} (runtime API {}, node protocol {})",
                env!("CARGO_PKG_VERSION"),
                pp_api::API_VERSION,
                pp_api::NODE_PROTOCOL_VERSION
            );
            return Ok(());
        }
    };
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(address = %listener.local_addr()?, "Paperplanes listening");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::error!(%error, "could not listen for shutdown");
    }
}

#[cfg(target_os = "linux")]
fn start_node(
    token: &Path,
    assets: &Path,
    state: &Path,
    jailer: &Path,
    binary: &Path,
) -> Result<axum::Router, Box<dyn Error>> {
    let auth = RuntimeToken::new(&fs::read_to_string(token)?)?;
    let vmm = pp_vmm::firecracker::Firecracker::open(assets, state, jailer, binary)?;
    Ok(pp_server::node_router(vmm, auth))
}

#[cfg(not(target_os = "linux"))]
fn start_node(
    _: &Path,
    _: &Path,
    _: &Path,
    _: &Path,
    _: &Path,
) -> Result<axum::Router, Box<dyn Error>> {
    Err(io::Error::other("the Firecracker node requires x86-64 Linux with /dev/kvm").into())
}

fn load_profiles(dir: &Path) -> io::Result<Vec<Profile>> {
    let mut paths = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.retain(|path| {
        path.extension()
            .is_some_and(|extension| extension == "json")
    });
    paths.sort();

    paths
        .into_iter()
        .map(|path| {
            serde_json::from_slice(&fs::read(&path)?).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {error}", path.display()),
                )
            })
        })
        .collect()
}

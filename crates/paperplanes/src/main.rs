use clap::{Parser, Subcommand};
use pp_profile::Profile;
use pp_server::{RuntimeToken, health_router, runtime_router};
use pp_store::Store;
use std::{
    error::Error,
    fs, io,
    net::SocketAddr,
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
    /// Run the HTTP API and local scheduler using the phase 0 fake driver.
    Server {
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: SocketAddr,
        #[arg(long, default_value = "paperplanes.sqlite3")]
        database: PathBuf,
        /// Path to the local bearer-token file.
        #[arg(long)]
        token_file: PathBuf,
        /// Directory of JSON workload profiles to register in place of the defaults.
        #[arg(long)]
        profiles_dir: Option<PathBuf>,
    },
    /// Start the node process and its health endpoint.
    Node {
        #[arg(long, default_value = "127.0.0.1:8081")]
        bind: SocketAddr,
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
        } => {
            let token = RuntimeToken::new(&fs::read_to_string(token_file)?)?;
            let profiles = match profiles_dir {
                Some(dir) => load_profiles(&dir)?,
                None => pp_profile::built_in_profiles()?,
            };
            let store = Store::open(&database, INSTALLATION_ACCOUNT)?;
            (bind, runtime_router(store, token, &profiles)?)
        }
        Command::Node { bind } => (bind, health_router()),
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
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::error!(%error, "could not listen for shutdown");
    }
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

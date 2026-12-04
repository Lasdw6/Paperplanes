use super::*;
use pp_server::{
    DataTrust, HostedDataCredentials, HostedEnrollment, HostedManagementCredentials, HostedOptions,
    hosted_routers, serve_api,
};
use serde::Deserialize;
use tokio::net::TcpListener;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    management_bind: SocketAddr,
    data_bind: SocketAddr,
    enrollment: HostedEnrollment,
    bootstrap_issuer: String,
    root_public_jwk: pp_api::hosted::PublicJwk,
    session_issuer: String,
    session_kid: String,
    session_key_file: PathBuf,
    lifecycle_token_file: PathBuf,
    customer_delete_token_file: PathBuf,
    trust_admin_token_file: PathBuf,
    local_operator_token_file: PathBuf,
}

pub(crate) async fn serve(
    config_file: &Path,
    listener: TcpListener,
    store: Store,
    standalone: RuntimeToken,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
) -> Result<(), Box<dyn Error>> {
    let config: Config = serde_json::from_slice(&fs::read(config_file)?)?;
    if !config.management_bind.ip().is_loopback() || !config.data_bind.ip().is_loopback() {
        return Err(
            io::Error::other("hosted management and data upstreams must use loopback").into(),
        );
    }
    let directory = config_file.parent().unwrap_or_else(|| Path::new("."));
    let read_token = |path| {
        Ok::<_, Box<dyn Error>>(RuntimeToken::from_hash_file(&fs::read_to_string(
            directory.join(path),
        )?)?)
    };
    let management = TcpListener::bind(config.management_bind).await?;
    let data = TcpListener::bind(config.data_bind).await?;
    let options = HostedOptions {
        enrollment: config.enrollment,
        management: HostedManagementCredentials {
            lifecycle: read_token(config.lifecycle_token_file)?,
            customer_delete: read_token(config.customer_delete_token_file)?,
        },
        data: HostedDataCredentials {
            trust_admin: read_token(config.trust_admin_token_file)?,
            local_operator: read_token(config.local_operator_token_file)?,
        },
        trust: DataTrust {
            bootstrap_issuer: config.bootstrap_issuer,
            root: config.root_public_jwk,
            session_issuer: config.session_issuer,
            session_kid: config.session_kid,
            session_key_pkcs8: fs::read(directory.join(config.session_key_file))?,
        },
    };
    let routers = hosted_routers(store, standalone, profiles, node, max_sandboxes, options)?;
    tracing::info!(
        management = %management.local_addr()?, data = %data.local_addr()?,
        "Hosted runtime listeners ready"
    );
    let (stop, wait) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown().await;
        stop.send_replace(true);
    });
    async fn stopping(mut wait: tokio::sync::watch::Receiver<bool>) {
        let _ = wait.wait_for(|stop| *stop).await;
    }
    tokio::try_join!(
        serve_api(listener, routers.standalone, stopping(wait.clone())),
        serve_api(management, routers.management, stopping(wait.clone())),
        serve_api(data, routers.data, stopping(wait)),
    )?;
    Ok(())
}

use super::*;
use pp_server::{
    DataTrust, HostedDataCredentials, HostedEnrollment, HostedManagementCredentials, HostedOptions,
    hosted_routers, serve_api,
};
use pp_store::OriginMove;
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

/// Give an empty, stopped host the public origin in `config_file`, which is not in use yet.
pub(crate) fn move_origin(
    store: &mut Store,
    config_file: &Path,
    from: &str,
) -> Result<(), Box<dyn Error>> {
    let config: Config = serde_json::from_slice(&fs::read(config_file)?)?;
    let enrollment = config.enrollment;
    enrollment.validate()?;
    let refused = match store.move_hosted_origin(
        &enrollment.account_id,
        &enrollment.host_id,
        from,
        &enrollment.data_origin,
    )? {
        OriginMove::Done => return Ok(()),
        OriginMove::NotEmpty(count) => format!("{count} sandboxes are still on this host"),
        OriginMove::OtherEnrollment => "the runtime uses another host or origin".to_owned(),
    };
    Err(io::Error::other(refused).into())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_origin_moves_to_the_one_in_the_new_configuration() {
        let file = std::env::temp_dir().join(format!("pp-move-origin-{}.json", std::process::id()));
        let mut store = Store::in_memory("local").unwrap();
        let (old, new) = ("https://old.example", "https://new.example");
        store.pin_hosted_enrollment("account", "host", old).unwrap();
        let mut moves = |origin: &str, from: &str| {
            let config = serde_json::json!({
                "management_bind": "127.0.0.1:1", "data_bind": "127.0.0.1:2",
                "enrollment": {
                    "account_id": "account", "host_id": "host", "data_origin": origin,
                    "trust_root_id": "root",
                    "profiles": {"agent": {
                        "revision": "r1", "lease": {"default_seconds": 60, "maximum_seconds": 120},
                    }},
                },
                "bootstrap_issuer": "issuer",
                "root_public_jwk": {"kty": "EC", "crv": "P-256", "x": "x", "y": "y"},
                "session_issuer": "issuer", "session_kid": "kid", "session_key_file": "a",
                "lifecycle_token_file": "b", "customer_delete_token_file": "c",
                "trust_admin_token_file": "d", "local_operator_token_file": "e",
            });
            fs::write(&file, config.to_string()).unwrap();
            let moved = move_origin(&mut store, &file, from);
            fs::remove_file(&file).unwrap();
            moved.map_err(|error| error.to_string())
        };
        assert!(moves("http://new.example", old).is_err());
        assert_eq!(
            moves(new, "https://third.example").unwrap_err(),
            "the runtime uses another host or origin"
        );
        moves(new, old).unwrap();
        moves(new, old).unwrap();
        assert!(store.pin_hosted_enrollment("account", "host", new).unwrap());
    }
}

mod hosted_cli;
#[cfg(target_os = "linux")]
mod state_mount;

use clap::{Parser, Subcommand};
use pp_profile::Profile;
use pp_server::{NodeClient, RuntimeToken, server_router_with_upgrade_gate};
use pp_store::Store;
use std::{
    error::Error,
    fs, io,
    net::SocketAddr,
    num::{NonZeroU16, NonZeroU32},
    path::{Path, PathBuf},
    time::Instant,
};
use tracing_subscriber::{Layer, filter::Targets, layer::SubscriberExt};

#[cfg(target_os = "linux")]
use std::num::NonZeroUsize;

const INSTALLATION_ACCOUNT: &str = "local";

#[derive(Parser)]
#[command(version, about = "Self-hosted sandbox runtime")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the runtime's schema migration on a disposable SQLite database.
    CheckState { database: PathBuf },
    /// Verify held hosted sleep checkpoints without starting the node.
    #[cfg(target_os = "linux")]
    CheckSleepCutover {
        sandbox_dir: PathBuf,
        #[arg(long)]
        metadata_only: bool,
        /// Verify previous-boot evidence during rollback with the original binary.
        #[arg(long)]
        rollback: bool,
        /// Read the set-aside jail for the supplied physical and logical UUIDs.
        #[arg(long, num_args = 2, value_names = ["INSTANCE", "SANDBOX"])]
        isolated_sleeper: Vec<String>,
        #[arg(long, default_value = "/usr/local/bin/firecracker")]
        firecracker: PathBuf,
    },
    /// Run the HTTP API and local scheduler.
    Server {
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: SocketAddr,
        #[arg(long, default_value = "paperplanes.sqlite3")]
        database: PathBuf,
        /// Path to the JSON file of bearer-token hashes and scopes.
        #[arg(long)]
        token_file: PathBuf,
        /// Enable the hosted management and data listeners using local enrollment configuration.
        #[arg(long)]
        hosted_config: Option<PathBuf>,
        /// Directory of JSON workload profiles to register in place of the defaults.
        #[arg(long)]
        profiles_dir: Option<PathBuf>,
        #[cfg(target_os = "linux")]
        #[arg(long, default_value = "/run/paperplanes-node.sock")]
        node_socket: PathBuf,
        #[cfg(target_os = "linux")]
        #[arg(long, default_value = "0")]
        node_uid: u32,
        /// Development only. Use a loopback TCP node without peer credentials.
        #[cfg(not(target_os = "linux"))]
        #[arg(long, required_unless_present = "fake")]
        dev_node: Option<SocketAddr>,
        #[arg(long, default_value = "/etc/paperplanes/node.token")]
        node_token_file: PathBuf,
        /// Maximum number of active and starting sandboxes across the server.
        #[arg(long, default_value = "64")]
        max_sandboxes: NonZeroU32,
        /// Use the embedded driver for local API development.
        #[arg(long)]
        fake: bool,
    },
    /// Preview cleanup in JSON or apply an approved preview in short exclusive batches.
    BackupGc {
        #[arg(long)]
        retain_days: Option<NonZeroU16>,
        /// Apply only the object versions in the supplied preview.
        #[arg(long)]
        apply: bool,
        /// Inventory ID of this host. Required when applying cleanup.
        #[arg(long, env = "PP_BACKUP_HOST_ID")]
        host_id: Option<String>,
        /// Keep all snapshots for two hours, then hourly for one day and daily thereafter.
        #[arg(long)]
        tiered_retention: bool,
        /// JSON from a previous backup-gc preview. Required with --apply.
        #[arg(long, requires = "apply")]
        preview: Option<PathBuf>,
        /// Allow the percentage safety threshold for the exact preview with this SHA-256.
        #[arg(long, requires_all = ["apply", "preview"])]
        override_preview_digest: Option<String>,
        /// Maximum lock window per batch, in seconds.
        #[arg(long, default_value = "60", value_parser = clap::value_parser!(u32).range(3..))]
        lock_seconds: u32,
        /// Total apply time limit, in seconds.
        #[arg(long, default_value = "1800", value_parser = clap::value_parser!(u32).range(1..))]
        max_run_seconds: u32,
    },
    /// Show the last backups of deleted sandboxes that this server could not store yet.
    #[cfg(target_os = "linux")]
    FinalBackups {
        /// Stop waiting: delete the kept disks and show the backups as lost. Takes `all` or
        /// the ID of one sandbox.
        #[arg(long, value_name = "all|SANDBOX_ID")]
        give_up: Option<String>,
        #[arg(long, default_value = "/run/paperplanes-node.sock")]
        node_socket: PathBuf,
        #[arg(long, default_value = "0")]
        node_uid: u32,
        #[arg(long, default_value = "/etc/paperplanes/node.token")]
        node_token_file: PathBuf,
    },
    /// Record a confirmed standalone sandbox deletion for backup retention.
    BackupMarkDeleted {
        #[arg(long)]
        sandbox_id: String,
        #[arg(long, env = "PP_BACKUP_HOST_ID")]
        host_id: String,
        /// Runtime catalog used to verify the sandbox was deleted.
        #[arg(long, default_value = "paperplanes.sqlite3")]
        database: PathBuf,
        /// Confirm a deletion for an ID absent from the selected catalog.
        #[arg(long)]
        force: bool,
    },
    /// Undo a standalone sandbox deletion marker for future backup cleanup.
    BackupUnmarkDeleted {
        #[arg(long)]
        sandbox_id: String,
        #[arg(long, env = "PP_BACKUP_HOST_ID")]
        host_id: String,
    },
    /// Clear a single backup registration with a trusted fencing receipt.
    BackupClearRegistration {
        /// Exact JSON bytes signed by the authority.
        #[arg(long)]
        evidence: PathBuf,
        /// Detached raw 64-byte Ed25519 signature.
        #[arg(long)]
        signature: PathBuf,
    },
    /// Clear a registration after proving its exact local process exited.
    BackupClearLocalRegistration {
        holder: String,
        /// The holder registered exclusive cleanup.
        #[arg(long)]
        cleanup: bool,
    },
    /// Start the Linux Firecracker node with a systemd-activated Unix socket.
    #[cfg(target_os = "linux")]
    Node {
        /// Host sandbox ceiling used to divide the internet egress budget.
        #[arg(long, env = "MAX_SANDBOXES", default_value = "64")]
        max_sandboxes: NonZeroU32,
        #[arg(long, default_value = "/etc/paperplanes/node.token")]
        token_file: PathBuf,
        #[arg(long, default_value = "/var/lib/paperplanes/assets")]
        assets: PathBuf,
        #[arg(long, default_value = "/var/lib/paperplanes/node")]
        state: PathBuf,
        #[arg(long, default_value = "/var/lib/paperplanes-sandboxes")]
        sandbox_dir: PathBuf,
        #[arg(long, default_value = "/var/lib/paperplanes/server")]
        database_dir: PathBuf,
        /// Directory of workload profiles to prepare before accepting requests.
        #[arg(long)]
        profiles_dir: Option<PathBuf>,
        #[arg(long, default_value = "2048")]
        memory_reserve_mib: u64,
        /// Committed vCPU limit as a multiple of the host's logical CPUs.
        #[arg(long, env = "PP_NODE_CPU_OVERSUBSCRIPTION", default_value_t = 1,
            value_parser = clap::value_parser!(u8).range(1..=8))]
        cpu_oversubscription: u8,
        /// Committed memory limit as a multiple of usable RAM, backed by disk swap above 1x.
        #[arg(long, env = "PP_NODE_MEMORY_OVERSUBSCRIPTION", default_value_t = 1,
            value_parser = clap::value_parser!(u8).range(1..=8))]
        memory_oversubscription: u8,
        #[arg(long, default_value = "1024")]
        disk_reserve_mib: u64,
        /// Sustained MiB/s available on the sandbox volume. Defaults to 500.
        #[arg(long, env = "PP_NODE_DISK_BANDWIDTH_MIB_PER_SEC")]
        disk_bandwidth_mib_per_sec: Option<NonZeroU32>,
        /// Optional physical read ceiling for all sandboxes on the volume.
        #[arg(long, env = "PP_NODE_DISK_READ_MIB_PER_SEC")]
        disk_read_mib_per_sec: Option<NonZeroU32>,
        /// Optional physical write ceiling for all sandboxes on the volume.
        #[arg(long, env = "PP_NODE_DISK_WRITE_MIB_PER_SEC")]
        disk_write_mib_per_sec: Option<NonZeroU32>,
        /// Maximum physical reads per second across all sandboxes.
        #[arg(long, env = "PP_NODE_DISK_READ_IOPS",
            value_parser = clap::value_parser!(u32).range(2..i64::from(u32::MAX)))]
        disk_read_iops: Option<u32>,
        /// Maximum physical writes per second across all sandboxes.
        #[arg(long, env = "PP_NODE_DISK_WRITE_IOPS",
            value_parser = clap::value_parser!(u32).range(2..i64::from(u32::MAX)))]
        disk_write_iops: Option<u32>,
        /// Refillable bandwidth credits per sandbox. Zero uses a small pacing bucket.
        #[arg(long, env = "PP_NODE_DISK_BURST_CREDIT_MIB", default_value = "3072")]
        disk_burst_credit_mib: u32,
        /// Optional physical read and write ceilings for each sandbox.
        #[arg(long, env = "PP_NODE_DISK_PEAK_MIB_PER_SEC")]
        disk_peak_mib_per_sec: Option<NonZeroU32>,
        /// Optional node budget for guest block operations per second.
        #[arg(long, env = "PP_NODE_DISK_OPS_PER_SEC")]
        disk_ops_per_sec: Option<NonZeroU32>,
        /// Expected number of sandboxes using the disk heavily at once.
        #[arg(long, env = "PP_NODE_DISK_ACTIVE_SANDBOXES", default_value = "4")]
        disk_active_sandboxes: NonZeroU32,
        /// Maximum weight per sandbox for vCPU-weighted disk budgets. One uses equal shares.
        #[arg(long, env = "PP_NODE_DISK_MAX_WEIGHT_VCPUS", default_value = "1")]
        disk_max_weight_vcpus: NonZeroU16,
        /// Maximum concurrent on-demand network setups.
        #[arg(long, default_value_t = network_setup_concurrency())]
        network_setup_concurrency: NonZeroUsize,
        /// Enable explicit sleep for profiles that set a sleep policy.
        #[arg(long, env = "PP_NODE_SLEEP_ENABLED", default_value_t = false)]
        sleep_enabled: bool,
        /// Most CPU time a guest may use and still sleep, in percent of one CPU.
        #[arg(long, env = "PP_NODE_SLEEP_CPU_PERCENT", default_value_t = pp_vmm::firecracker::SLEEP_CPU_PERCENT, value_parser = clap::value_parser!(u8).range(1..=100))]
        sleep_cpu_percent: u8,
        /// Let sandboxes sleep automatically whose memory takes long to save. A request
        /// that arrives during such a save stops it at once.
        #[arg(long, env = "PP_NODE_SLEEP_COPY_MEMORY", default_value_t = false)]
        sleep_copy_memory: bool,
        /// Number of sleeping sandboxes for which new creates leave room.
        #[arg(long, env = "PP_NODE_WAKE_RESERVE_SLOTS", default_value_t = 1)]
        wake_reserve_slots: u32,
        /// Number of idle network stacks to prepare. Defaults to host and profile capacity.
        #[arg(long, value_parser = clap::value_parser!(u16).range(0..=i64::from(pp_vmm::firecracker::MAX_NETWORK_POOL_SIZE)))]
        network_pool_size: Option<u16>,
        #[arg(long, default_value = "/usr/local/bin/jailer")]
        jailer: PathBuf,
        #[arg(long, default_value = "/usr/local/bin/firecracker")]
        firecracker: PathBuf,
    },
    /// Print the runtime build and contract versions.
    Version {
        /// Report live-upgrade compatibility compiled into this executable.
        #[arg(long)]
        upgrade_compat: bool,
        /// Report whether this build honors the retained-disk cutover hold.
        #[arg(long, conflicts_with = "upgrade_compat")]
        retained_cutover_hold: bool,
        /// Report the verified sleep checkpoint protocol supported by this build.
        #[arg(long, conflicts_with_all = ["upgrade_compat", "retained_cutover_hold"])]
        sleep_cutover: bool,
        #[arg(long)]
        sleep_recovery: bool,
        /// Report what backup-gc of this build knows about sleeping sandboxes in the storage.
        #[arg(
            long,
            conflicts_with_all = ["upgrade_compat", "retained_cutover_hold", "sleep_cutover", "sleep_recovery"]
        )]
        sleep_storage: bool,
    },
}

fn main() -> Result<(), Box<dyn Error>> {
    let cli = Cli::parse();
    #[cfg(target_os = "linux")]
    if let Command::Node {
        sandbox_dir,
        firecracker,
        max_sandboxes,
        ..
    } = &cli.command
    {
        pp_vmm::firecracker::fence_node_startup_networks(
            sandbox_dir,
            firecracker,
            max_sandboxes.get(),
        )?;
    }
    let targets = tracing_targets(std::env::var("RUST_LOG").as_deref().unwrap_or(""));
    let structured_stdout = matches!(&cli.command, Command::BackupGc { .. });
    #[cfg(target_os = "linux")]
    let sleep_verifier = matches!(&cli.command, Command::CheckSleepCutover { .. });
    #[cfg(not(target_os = "linux"))]
    let sleep_verifier = false;
    let structured_stdout = structured_stdout || sleep_verifier;
    let log_writer = if structured_stdout {
        tracing_subscriber::fmt::writer::BoxMakeWriter::new(io::stderr)
    } else {
        tracing_subscriber::fmt::writer::BoxMakeWriter::new(io::stdout)
    };
    // Install tracing directly. The log bridge would forward raw node HTTP trace dumps.
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(log_writer)
                    .with_filter(tracing_subscriber::filter::filter_fn(move |metadata| {
                        !metadata.target().starts_with("aws_")
                            && (!sleep_verifier || *metadata.level() <= tracing::Level::WARN)
                    })),
            )
            .with(targets),
    )?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(cli))
}

async fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    match cli.command {
        Command::CheckState { database } => {
            if !database.is_file() {
                return Err(
                    io::Error::other("check-state requires an existing database copy").into(),
                );
            }
            Store::open_checked(&database, INSTALLATION_ACCOUNT)?;
        }
        #[cfg(target_os = "linux")]
        Command::CheckSleepCutover {
            sandbox_dir,
            firecracker,
            metadata_only,
            rollback,
            isolated_sleeper,
        } => {
            let result = if let [physical, sandbox] = isolated_sleeper.as_slice() {
                pp_vmm::firecracker::verify_isolated_sleeper(
                    &sandbox_dir,
                    &firecracker,
                    physical,
                    sandbox,
                )
            } else {
                pp_vmm::firecracker::verify_sleep_cutover_for_rollback(
                    &sandbox_dir,
                    &firecracker,
                    !metadata_only,
                    rollback,
                )
            };
            match result {
                Ok(evidence) => println!("{evidence}"),
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(
                        if pp_vmm::firecracker::sleep_cutover_storage_error(&error) {
                            75
                        } else if error.kind() == io::ErrorKind::WouldBlock {
                            76
                        } else if pp_vmm::firecracker::sleep_cutover_confirmed_damage(&error) {
                            79
                        } else {
                            1
                        },
                    );
                }
            }
        }
        Command::Server {
            bind,
            database,
            token_file,
            hosted_config,
            profiles_dir,
            #[cfg(target_os = "linux")]
            node_socket,
            #[cfg(target_os = "linux")]
            node_uid,
            #[cfg(not(target_os = "linux"))]
            dev_node,
            node_token_file,
            max_sandboxes,
            fake,
        } => {
            let upgrade_gate = database.with_file_name(".paperplanes-upgrade");
            if hosted_config.is_some()
                && (upgrade_gate.try_exists()?
                    || database
                        .parent()
                        .is_some_and(pp_server::upgrade_recovery_degraded))
            {
                return Err(io::Error::other("hosted runtime upgrades require a drain").into());
            }
            let token = RuntimeToken::from_hash_file(&fs::read_to_string(token_file)?)?;
            let profiles = match profiles_dir {
                Some(dir) => load_profiles(&dir)?,
                None => pp_profile::built_in_profiles()?,
            };
            #[cfg(target_os = "linux")]
            let state_mount = state_mount::StateMount::configured(&database)?;
            #[cfg(target_os = "linux")]
            let managed_mount = state_mount.is_some();
            #[cfg(not(target_os = "linux"))]
            let managed_mount = false;
            let storage_started = Instant::now();
            let store = if managed_mount {
                Store::open_checked(&database, INSTALLATION_ACCOUNT)?
            } else {
                Store::open(&database, INSTALLATION_ACCOUNT)?
            };
            tracing::info!(target: "pp_startup", elapsed_ms = storage_started.elapsed().as_millis() as u64, "API state opened");
            let node = if fake {
                None
            } else {
                let token = fs::read_to_string(node_token_file)?;
                #[cfg(target_os = "linux")]
                let node = NodeClient::new(node_socket, node_uid, token)?;
                #[cfg(not(target_os = "linux"))]
                let node = NodeClient::new_dev(dev_node.expect("required by clap"), token)?;
                Some(node)
            };
            let listener = tokio::net::TcpListener::bind(bind).await?;
            let serve = async {
                if let Some(config) = hosted_config {
                    hosted_cli::serve(
                        &config,
                        listener,
                        store,
                        token,
                        &profiles,
                        node,
                        max_sandboxes,
                    )
                    .await?;
                } else {
                    let router_started = Instant::now();
                    let router = server_router_with_upgrade_gate(
                        store,
                        token,
                        &profiles,
                        node,
                        max_sandboxes,
                        upgrade_gate,
                    )?;
                    tracing::info!(target: "pp_startup", address = %listener.local_addr()?, elapsed_ms = router_started.elapsed().as_millis() as u64, "Paperplanes API ready");
                    pp_server::serve_api(listener, router, shutdown()).await?;
                }
                Ok::<_, Box<dyn Error>>(())
            };
            let monitor = async {
                #[cfg(target_os = "linux")]
                if let Some(mount) = state_mount {
                    return mount.wait_for_failure().await;
                }
                std::future::pending::<io::Result<()>>().await
            };
            tokio::select! {
                result = serve => result?,
                result = monitor => result?,
            }
        }
        #[cfg(target_os = "linux")]
        Command::Node {
            max_sandboxes,
            token_file,
            assets,
            state,
            sandbox_dir,
            database_dir,
            profiles_dir,
            memory_reserve_mib,
            cpu_oversubscription,
            memory_oversubscription,
            disk_reserve_mib,
            disk_bandwidth_mib_per_sec,
            disk_read_mib_per_sec,
            disk_write_mib_per_sec,
            disk_read_iops,
            disk_write_iops,
            disk_burst_credit_mib,
            disk_peak_mib_per_sec,
            disk_ops_per_sec,
            disk_active_sandboxes,
            disk_max_weight_vcpus,
            network_setup_concurrency,
            sleep_enabled,
            sleep_cpu_percent,
            sleep_copy_memory,
            wake_reserve_slots,
            network_pool_size,
            jailer,
            firecracker,
        } => {
            let startup = Instant::now();
            let listener = activated_listener()?;
            let auth = RuntimeToken::new(&fs::read_to_string(token_file)?)?;
            if pp_server::upgrade_recovery_degraded(&database_dir) {
                let router = pp_server::degraded_upgrade_node_router(auth);
                notify_node_ready()?;
                tracing::warn!("live-upgrade recovery is degraded; preserving unmanaged sandboxes");
                axum::serve(listener, router)
                    .with_graceful_shutdown(shutdown())
                    .await?;
                return Ok(());
            }
            let mut vmm = pp_vmm::firecracker::Firecracker::open(
                &assets,
                &state,
                &sandbox_dir,
                &database_dir,
                &jailer,
                &firecracker,
                pp_vmm::firecracker::HostLimits {
                    max_sandboxes,
                    oversubscription: pp_vmm::firecracker::Oversubscription {
                        cpu: cpu_oversubscription,
                        memory: memory_oversubscription,
                    },
                    memory_reserve_mib,
                    disk_reserve_mib,
                    disk_budget: pp_vmm::firecracker::DiskBudget {
                        bandwidth_mib_per_sec: disk_bandwidth_mib_per_sec
                            .unwrap_or(const { NonZeroU32::new(500).unwrap() }),
                        read_mib_per_sec: disk_read_mib_per_sec,
                        // Automatic sleep relies on a limit only if it was set.
                        write_mib_per_sec: disk_write_mib_per_sec.or(disk_bandwidth_mib_per_sec),
                        read_iops: disk_read_iops,
                        write_iops: disk_write_iops,
                        burst_credit_mib: disk_burst_credit_mib,
                        peak_mib_per_sec: disk_peak_mib_per_sec,
                        ops_per_sec: disk_ops_per_sec,
                        active_sandboxes: disk_active_sandboxes,
                        max_weight_vcpus: disk_max_weight_vcpus,
                    },
                    network_setup_concurrency,
                },
            )?;
            let profiles = match profiles_dir {
                Some(dir) => load_profiles(&dir)?,
                None => pp_profile::built_in_profiles()?,
            };
            vmm.set_sleep_options(sleep_enabled, wake_reserve_slots);
            vmm.set_sleep_cpu_percent(sleep_cpu_percent);
            vmm.set_sleep_copies_memory(sleep_copy_memory);
            vmm.prepare_network_pool(&profiles, network_pool_size)?;
            let vmm = std::sync::Arc::new(vmm);
            let reaper = vmm.start_exit_reaper()?;
            vmm.prepare_warm_profiles(&profiles)?;
            let backup = pp_server::BackupService::load(
                &state,
                vmm.backup_bytes_per_second(),
                vmm.restore_bytes_per_second(),
            )
            .await;
            let router = pp_server::node_router_with_backup(vmm.clone(), auth, backup.clone());
            let shutdown_vmm = vmm.clone();
            let result = async {
                notify_node_ready()?;
                tracing::info!(target: "pp_startup", elapsed_ms = startup.elapsed().as_millis() as u64, "Paperplanes node ready");
                axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        shutdown().await;
                        shutdown_vmm.keep_exits_for_next_start();
                        if let Some(backup) = backup {
                            backup.stop();
                        }
                        shutdown_vmm.stop_warm_refill();
                    })
                    .await
            }
            .await;
            let cleanup = vmm.shutdown_warm_pool();
            drop(reaper);
            let network_cleanup = vmm.shutdown_network_pool();
            result?;
            cleanup?;
            network_cleanup?;
        }
        Command::BackupGc {
            retain_days,
            apply,
            host_id,
            tiered_retention,
            preview,
            override_preview_digest,
            lock_seconds,
            max_run_seconds,
        } => {
            use pp_server::{
                CleanupPolicy, CleanupResult, CleanupStatus, CleanupStopReason, CleanupTiming,
            };
            let result = if apply {
                match (host_id.as_deref(), preview) {
                    (Some(host_id), Some(path)) => {
                        match read_cleanup_preview(&path, override_preview_digest.as_deref()) {
                            Ok(preview)
                                if retain_days
                                    .is_none_or(|days| days == preview.policy.retention_days)
                                    && (!tiered_retention || preview.policy.tiered_retention) =>
                            {
                                use std::sync::{
                                    Arc,
                                    atomic::{AtomicBool, Ordering},
                                };
                                let cancelled = Arc::new(AtomicBool::new(false));
                                let on_stop = Arc::clone(&cancelled);
                                let watcher = tokio::spawn(async move {
                                    shutdown().await;
                                    on_stop.store(true, Ordering::Release);
                                });
                                let result = pp_server::apply_backup_garbage(
                                    preview,
                                    Some(host_id),
                                    CleanupTiming {
                                        lock_limit: std::time::Duration::from_secs(u64::from(
                                            lock_seconds,
                                        )),
                                        run_limit: std::time::Duration::from_secs(u64::from(
                                            max_run_seconds,
                                        )),
                                    },
                                    &cancelled,
                                )
                                .await
                                .unwrap_or_else(|_| {
                                    CleanupResult::stopped(
                                        CleanupStatus::StorageError,
                                        CleanupStopReason::StorageUnavailable,
                                    )
                                });
                                watcher.abort();
                                result
                            }
                            Ok(_) => CleanupResult::stopped(
                                CleanupStatus::InvalidPreview,
                                CleanupStopReason::InvalidPreview,
                            ),
                            Err(reason) => {
                                CleanupResult::stopped(CleanupStatus::InvalidPreview, reason)
                            }
                        }
                    }
                    _ => CleanupResult::stopped(
                        CleanupStatus::InvalidPreview,
                        CleanupStopReason::InvalidPreview,
                    ),
                }
            } else {
                match pp_server::preview_backup_garbage(CleanupPolicy {
                    retention_days: retain_days
                        .or_else(|| std::env::var("PP_BACKUP_RETENTION_DAYS").ok()?.parse().ok())
                        .unwrap_or(NonZeroU16::new(7).unwrap()),
                    tiered_retention: tiered_retention
                        || matches!(
                            std::env::var("PP_BACKUP_TIERED_RETENTION").as_deref(),
                            Ok("1" | "true")
                        ),
                })
                .await
                {
                    Ok(preview) => {
                        println!("{}", serde_json::to_string(&preview)?);
                        return Ok(());
                    }
                    Err(_) => CleanupResult::stopped(
                        CleanupStatus::StorageError,
                        CleanupStopReason::StorageUnavailable,
                    ),
                }
            };
            println!("{}", serde_json::to_string(&result)?);
            let status = result.exit_code();
            if status != 0 {
                use std::io::Write as _;
                io::stdout().flush()?;
                std::process::exit(status);
            }
        }
        #[cfg(target_os = "linux")]
        Command::FinalBackups {
            give_up,
            node_socket,
            node_uid,
            node_token_file,
        } => {
            let give_up = give_up
                .map(|which| match which.as_str() {
                    "all" => Ok(pp_server::GiveUp::All),
                    id => id.parse().map(|id| pp_server::GiveUp::Sandboxes(vec![id])),
                })
                .transpose()?;
            let node =
                NodeClient::new(node_socket, node_uid, fs::read_to_string(node_token_file)?)?;
            let gives_up = give_up.is_some();
            let finals = tokio::task::spawn_blocking(move || node.final_backups(give_up)).await??;
            if gives_up {
                println!("{} last backups given up", finals.given_up);
            }
            println!("{} last backups not stored yet", finals.waiting);
            for id in finals.sandbox_ids {
                println!("{id}");
            }
            if !finals.lost_sandbox_ids.is_empty() {
                println!("The last backups of these sandboxes were lost in the last 7 days:");
                for id in finals.lost_sandbox_ids {
                    println!("{id}");
                }
            }
        }
        Command::BackupMarkDeleted {
            sandbox_id,
            host_id,
            database,
            force,
        } => {
            let id = sandbox_id.parse()?;
            match Store::sandbox_deleted(&database, INSTALLATION_ACCOUNT, id)? {
                Some(true) => {}
                Some(false) => {
                    return Err(io::Error::other(
                        "sandbox is still present in the runtime catalog",
                    )
                    .into());
                }
                None if force => {}
                None => {
                    return Err(io::Error::other(
                        "sandbox is unknown to this runtime catalog; confirm with --force",
                    )
                    .into());
                }
            }
            pp_server::mark_standalone_backup_deleted(id, &host_id)
                .await
                .map_err(|error| {
                    io::Error::other(format!("could not record backup deletion: {error:?}"))
                })?;
        }
        Command::BackupUnmarkDeleted {
            sandbox_id,
            host_id,
        } => {
            pp_server::unmark_standalone_backup_deleted(sandbox_id.parse()?, &host_id)
                .await
                .map_err(|error| {
                    io::Error::other(format!("could not undo backup deletion: {error:?}"))
                })?;
        }
        Command::BackupClearRegistration {
            evidence,
            signature,
        } => {
            pp_server::clear_backup_registration(&fs::read(evidence)?, &fs::read(signature)?)
                .await?;
        }
        Command::BackupClearLocalRegistration { holder, cleanup } => {
            pp_server::clear_local_backup_registration(holder.parse()?, cleanup).await?;
        }
        Command::Version {
            upgrade_compat,
            retained_cutover_hold,
            sleep_cutover,
            sleep_recovery,
            sleep_storage,
        } => {
            if sleep_storage {
                println!("{}", pp_server::SLEEP_STORAGE_VERSION);
                return Ok(());
            }
            if sleep_recovery || sleep_cutover {
                // Installed host executors expect a capability flag. The
                // cutover reader checks each journal's checkpoint format.
                println!(
                    "{}",
                    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
                        1
                    } else {
                        0
                    }
                );
                return Ok(());
            }
            if retained_cutover_hold {
                println!("{}", if cfg!(target_os = "linux") { 2 } else { 0 });
                return Ok(());
            }
            #[cfg(target_os = "linux")]
            let node_protocol = pp_api::NODE_PROTOCOL_REATTACH;
            #[cfg(not(target_os = "linux"))]
            let node_protocol = pp_api::NODE_PROTOCOL_VERSION;
            if upgrade_compat {
                println!(
                    "{}",
                    serde_json::json!({
                        "node_protocol": node_protocol,
                        "state_schema": pp_store::SCHEMA_VERSION,
                    })
                );
                return Ok(());
            }
            println!(
                "paperplanes {} (runtime API {}, node protocol {})",
                env!("CARGO_PKG_VERSION"),
                pp_api::API_VERSION,
                node_protocol
            );
        }
    }
    Ok(())
}

fn read_cleanup_preview(
    path: &Path,
    digest: Option<&str>,
) -> Result<pp_server::CleanupPreview, pp_server::CleanupStopReason> {
    use pp_server::CleanupStopReason::{InvalidPreview, PreviewTooLarge};
    use std::io::Read as _;

    const PLAN_LIMIT: u64 = 128 * 1024 * 1024;
    let file = fs::File::open(path).map_err(|_| InvalidPreview)?;
    let metadata = file.metadata().map_err(|_| InvalidPreview)?;
    if !metadata.is_file() {
        return Err(InvalidPreview);
    }
    if metadata.len() > PLAN_LIMIT {
        return Err(PreviewTooLarge);
    }
    let mut bytes = Vec::new();
    file.take(PLAN_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| InvalidPreview)?;
    if bytes.len() as u64 > PLAN_LIMIT {
        return Err(PreviewTooLarge);
    }
    pp_server::CleanupPreview::from_json(&bytes, digest)
}

fn tracing_targets(config: &str) -> Targets {
    // An empty string parses as an error-only filter. Installed services set no
    // filter, so give them ordinary logs without the timing of every request.
    if config.trim().is_empty() {
        return Targets::new()
            .with_default(tracing::Level::INFO)
            .with_targets(
                ["pp_create", "pp_exec", "pp_http"].map(|name| (name, tracing::Level::WARN)),
            );
    }
    let targets = config.parse::<Targets>().unwrap_or_default();
    if targets.default_level().is_some() {
        targets
    } else {
        targets.with_default(tracing::Level::INFO)
    }
}

#[cfg(target_os = "linux")]
fn network_setup_concurrency() -> NonZeroUsize {
    let cpus = std::thread::available_parallelism().map_or(8, NonZeroUsize::get);
    NonZeroUsize::new(cpus.clamp(8, 32)).expect("the lower bound is positive")
}

#[cfg(target_os = "linux")]
fn notify_node_ready() -> io::Result<()> {
    use std::{
        env,
        os::{
            linux::net::SocketAddrExt,
            unix::{
                ffi::OsStrExt,
                net::{SocketAddr, UnixDatagram},
            },
        },
    };

    if let Some(address) = env::var_os("NOTIFY_SOCKET") {
        let address = match address.as_bytes().strip_prefix(b"@") {
            Some(name) => SocketAddr::from_abstract_name(name)?,
            None => SocketAddr::from_pathname(address)?,
        };
        UnixDatagram::unbound()?.send_to_addr(b"READY=1", &address)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn activated_listener() -> io::Result<tokio::net::UnixListener> {
    use std::{env, os::fd::FromRawFd};

    if env::var("LISTEN_PID").ok().and_then(|pid| pid.parse().ok()) != Some(std::process::id())
        || env::var("LISTEN_FDS").as_deref() != Ok("1")
        || env::var("LISTEN_FDNAMES").as_deref() != Ok("node")
    {
        return Err(io::Error::other(
            "the node requires paperplanes-node.socket activation",
        ));
    }
    // systemd passes the single listening socket as fd 3.
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(3) };
    listener
        .local_addr()?
        .as_pathname()
        .ok_or_else(|| io::Error::other("expected a pathname Unix listener"))?;
    listener.set_nonblocking(true)?;
    if unsafe { libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    tokio::net::UnixListener::from_std(listener)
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

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::Level;

    #[test]
    fn installed_services_log_warnings_without_request_timing() {
        let targets = tracing_targets("");
        assert!(targets.would_enable("pp_server::runtime", &Level::WARN));
        assert!(targets.would_enable("pp_startup", &Level::INFO));
        assert!(!targets.would_enable("pp_server::runtime", &Level::DEBUG));
        assert!(targets.would_enable("pp_exec", &Level::WARN));
        assert!(!targets.would_enable("pp_exec", &Level::INFO));
    }

    #[test]
    fn tracing_targets_enable_requested_timing_events() {
        let targets = tracing_targets("pp_http=debug,pp_exec=debug");
        assert!(targets.would_enable("pp_http", &Level::DEBUG));
        assert!(targets.would_enable("pp_exec", &Level::DEBUG));
        assert!(targets.would_enable("paperplanes", &Level::INFO));
        assert!(!targets.would_enable("paperplanes", &Level::DEBUG));
    }
}

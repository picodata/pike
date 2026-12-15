use crate::commands::{
    expel::DEFAULT_EXPEL_TIMEOUT,
    lib::{logger, timeout::Timeout, DEFAULT_DATA_DIR},
    ride,
    run::{
        DEFAULT_INSTANCE_ONLINE_TIMEOUT, DEFAULT_VSHARD_DISCOVERY_ENABLED,
        DEFAULT_VSHARD_DISCOVERY_TIMEOUT, DEFAULT_VSHARD_IDLE_TIMEOUT,
    },
    status::OutputFormat,
    stop::{DEFAULT_STOP_SIGNAL, DEFAULT_STOP_TIMEOUT},
    switchover::DEFAULT_SWITCHOVER_TIMEOUT,
};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use nix::{
    sys::signal::Signal,
    unistd::{fork, ForkResult},
};
use std::{
    env, fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process, thread,
    time::Duration,
};
use toml_edit::{DocumentMut, Item, Value};

mod commands;
mod healthcheck;

// Only `cargo_manifest` is needed by the binary target (via `commands::config::apply`
// and `commands::plugin::pack`, both of which are compiled here and into the `pike`
// library crate). The rest of `src/helpers` (e.g. `build`) is library-only public API,
// so it is deliberately not pulled in here to avoid dead-code warnings on the binary.
mod helpers {
    #[path = "cargo_manifest.rs"]
    pub(crate) mod cargo_manifest;
}

const CK_CHECK_PARRENT_INTERVAL_SEC: u64 = 3;

// Translation of work Pike can also mean Щука.
const CARING_PIKE: &str = r"
  _______________________________________
/ It seems to me, that you are trying to \
| run pike outside Plugin directory, try |
| using --plugin-dir flag or move into   |
\ plugin directory.                      /
 ----------------------------------------
                    |
                    |
                   ,|.
                  ,\|/.
                ,' .V. `.
               / .     . \
              /_`       '_\
             ,' .:     ;, `.
             |@)|  . .  |(@|
        ,-._ `._';  .  :`_,' _,-.
       '--  `-\ /,-===-.\ /-'  --`
      (----  _|  ||___||  |_  ----)
       `._,-'  \  `-.-'  /  `-._,'
                `-.___,-'
 ";

const HUNGRY_SHARK: &str = r"
 _________________________________
/     Nothing to clean inside     \
| given directory. Please provide |
\    high quality food for me.    /
 ---------------------------------
       \  _________         .    .
        (..       \_    ,  |\  /|
         \       O  \  /|  \ \/ /
          \______    \/ |   \  /
             vvvv\    \ |   /  |
             \^^^^  ==   \_/   |
              `\_   ===    \.  |
              / /\_   \ /      |
              |/   \_  \|      /
                     \________/
";

/// A helper utility to work with Picodata plugins.
#[derive(Parser)]
#[command(
    bin_name = "cargo pike",
    version,
    about,
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run Picodata cluster
    #[clap(alias = "start")]
    Run {
        #[arg(short, long, value_name = "TOPOLOGY", default_value = "topology.toml")]
        topology: PathBuf,
        /// Path to data directory of the cluster
        #[arg(long, value_name = "DATA_DIR", default_value = DEFAULT_DATA_DIR)]
        data_dir: PathBuf,
        /// Disable the automatic installation of plugins
        #[arg(long)]
        disable_install_plugins: bool,
        /// Loopback address for every instance's iproto, HTTP and pgproto listeners.
        /// By default iproto and pgproto listen on 127.0.0.1 and HTTP on 0.0.0.0.
        #[arg(long, value_name = "HOST", value_parser = parse_loopback)]
        host: Option<Ipv4Addr>,
        /// Base iproto port for picodata instances
        #[arg(long, default_value = "3000")]
        base_bin_port: u16,
        /// Base http port for picodata instances
        #[arg(long, default_value = "8000")]
        base_http_port: u16,
        /// Port for Pgproto server
        #[arg(long, default_value = "5432")]
        base_pg_port: u16,
        /// Specify path to picodata binary
        #[arg(long, value_name = "BINARY_PATH", default_value = "picodata")]
        picodata_path: PathBuf,
        /// Run release version of plugin
        #[arg(long)]
        release: bool,
        /// Change target folder
        #[arg(long, value_name = "TARGET_DIR", default_value = "target")]
        target_dir: PathBuf,
        /// Run cluster in background
        #[arg(long, short)]
        daemon: bool,
        /// Disable colors in stdout
        #[arg(long)]
        disable_colors: bool,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
        /// Disable plugin build before cluster start
        #[arg(long)]
        no_build: bool,
        /// Path to picodata config file
        #[arg(long, value_name = "CONFIG_PATH", default_value = "./picodata.yaml")]
        config_path: PathBuf,
        /// Name of the instance to run. If not specified, this command
        /// will run all instances in the cluster.
        #[arg(short = 'i', long, value_name = "INSTANCE_NAME", default_value = None)]
        instance_name: Option<String>,
        /// Keep `WebUI` authentication enabled (opt-in). By default, Pike disables `WebUI` auth
        /// for local development via `ALTER SYSTEM SET jwt_secret = ''`.
        #[arg(long, value_name = "WITH_WEB_AUTH", default_value_t = false)]
        with_web_auth: bool,
        /// Enables Picodata audit logging. Audit logs are disabled by default.
        /// When enabled, each cluster instance maintains its own audit log file
        /// named `audit.log` within its respective instance directory.
        #[arg(long, value_name = "WITH_AUDIT", default_value_t = false)]
        with_audit: bool,
        /// Wait for vshard discovery to complete
        #[arg(
            long,
            num_args = 0..=1,
            default_value_t = DEFAULT_VSHARD_DISCOVERY_ENABLED,
            value_parser = clap::value_parser!(bool)
        )]
        wait_vshard_discovery: bool,
        /// Total timeout in seconds for waiting vshard rebalancing and discovery to complete.
        #[arg(
            long,
            short,
            value_name = "SECONDS",
            default_value_t = DEFAULT_VSHARD_DISCOVERY_TIMEOUT,
            help = "Total timeout in seconds for waiting vshard rebalancing and discovery"
        )]
        wait_vshard_discovery_timeout: Timeout,
        /// Timeout in seconds for waiting vshard without any progress.
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = DEFAULT_VSHARD_IDLE_TIMEOUT,
            help = "Timeout in seconds for waiting vshard rebalancing and discovery without any progress"
        )]
        wait_vshard_idle_timeout: Timeout,
        /// Timeout in seconds for waiting for an instance to become online.
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = DEFAULT_INSTANCE_ONLINE_TIMEOUT,
            help = "Timeout in seconds for waiting for an instance to become online"
        )]
        wait_instance_online_timeout: Timeout,
    },
    /// Stop Picodata cluster or a specific instance
    Stop {
        /// Path to data directory of the cluster
        #[arg(long, value_name = "DATA_DIR", default_value = DEFAULT_DATA_DIR)]
        data_dir: PathBuf,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
        /// Name of the instance to stop. If not specified, this command
        /// will stop all instances in the cluster.
        #[arg(short = 'i', long, value_name = "INSTANCE_NAME", default_value = None)]
        instance_name: Option<String>,
        /// Signal used to stop the cluster instances.
        #[arg(
            long,
            value_name = "SIGNAL",
            default_value_t = DEFAULT_STOP_SIGNAL,
            help = "Unix signal (e.g. SIGTERM, SIGKILL, SIGINT)"
        )]
        signal: Signal,
        /// Maximum time to wait for graceful cluster termination.
        /// If exceeded, instances will be killed with SIGKILL.
        #[arg(
            long,
            short,
            value_name = "TIMEOUT_SECS",
            default_value_t = DEFAULT_STOP_TIMEOUT,
            help = "Graceful shutdown timeout in seconds"
        )]
        timeout: Timeout,
    },
    /// Expel an instance from the cluster
    Expel {
        /// Name of the instance to expel
        instance_name: String,
        /// Path to data directory of the cluster
        #[arg(long, value_name = "DATA_DIR", default_value = DEFAULT_DATA_DIR)]
        data_dir: PathBuf,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
        /// Specify path to picodata binary
        #[arg(long, value_name = "BINARY_PATH", default_value = "picodata")]
        picodata_path: PathBuf,
        /// Expel the instance even if it is still running
        #[arg(long)]
        force: bool,
        /// Maximum time to wait for the instance to become expelled
        #[arg(
            long,
            short,
            value_name = "TIMEOUT_SECS",
            default_value_t = DEFAULT_EXPEL_TIMEOUT,
            help = "Expel timeout in seconds"
        )]
        timeout: Timeout,
    },
    Switchover {
        /// Name of replicaset to switch master
        replicaset_name: String,
        /// Path to data directory of the cluster
        #[arg(long, value_name = "DATA_DIR", default_value = DEFAULT_DATA_DIR)]
        data_dir: PathBuf,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
        /// Specify path to picodata binary
        #[arg(long, value_name = "BINARY_PATH", default_value = "picodata")]
        picodata_path: PathBuf,
        /// Maximum time to wait for instance to become master
        #[arg(
            long,
            short,
            value_name = "TIMEOUT_SECS",
            default_value_t = DEFAULT_SWITCHOVER_TIMEOUT,
            help = "Master switchover timeout in seconds"
        )]
        timeout: Timeout,
    },
    /// Cluster status information
    Status {
        #[command(subcommand)]
        command: Status,
    },
    /// Remove all data files of previous cluster run
    Clean {
        /// Path to data directory of the cluster
        #[arg(long, value_name = "DATA_DIR", default_value = DEFAULT_DATA_DIR)]
        data_dir: PathBuf,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
    },
    /// Enter specific instance by name
    Enter {
        /// Name of the Picodata instance to enter. Example value: `default_1_1`
        instance_name: String,
        /// Path to data directory of the cluster
        #[arg(long, value_name = "DATA_DIR", default_value = DEFAULT_DATA_DIR)]
        data_dir: PathBuf,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
        /// Specify path to picodata binary
        #[arg(long, value_name = "BINARY_PATH", default_value = "picodata")]
        picodata_path: PathBuf,
    },
    /// Helpers for work with plugins
    Plugin {
        #[command(subcommand)]
        command: Plugin,
    },
    /// Helpers for work with config of services
    Config {
        #[command(subcommand)]
        command: Config,
    },
    #[command(hide = true)]
    /// Make life a ride
    Ride {},
}

#[derive(Subcommand)]
enum Plugin {
    /// Pack your plugin into a distributable bundle
    Pack {
        /// Pack the archive with debug version of plugin
        #[arg(long)]
        debug: bool,
        /// Change target folder
        #[arg(long, value_name = "TARGET_DIR", default_value = "target")]
        target_dir: PathBuf,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
        /// Disable plugin build before packing the archive
        #[arg(long)]
        no_build: bool,
        /// Override resulting archive file name or path (if relative, placed under <target>/<profile>)
        #[arg(long, value_name = "ARCHIVE_NAME")]
        archive_name: Option<PathBuf>,
    },
    /// Alias for cargo build command
    Build {
        /// Change target folder
        #[arg(long, value_name = "TARGET_DIR", default_value = "target")]
        target_dir: PathBuf,
        /// Build release version of plugin
        #[arg(long, short)]
        release: bool,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
    },
    /// Create a new Picodata plugin
    New {
        #[arg(value_name = "path")]
        path: PathBuf,
        /// Disable the automatic git initialization
        #[arg(long)]
        without_git: bool,
        /// Initiate plugin as a subcrate of workspace
        #[arg(long)]
        workspace: bool,
    },
    /// Add new plugin to workspace
    Add {
        #[arg(value_name = "path")]
        path: PathBuf,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
    },
    /// Create a new Picodata plugin in an existing directory
    Init {
        /// Disable the automatic git initialization
        #[arg(long)]
        without_git: bool,
        /// Initiate plugin as a subcrate of workspace
        #[arg(long)]
        workspace: bool,
    },
}

#[derive(Subcommand, Debug)]
enum Config {
    /// Apply services config on Picodata cluster started by the Run command
    Apply {
        /// Path to config of the plugin
        #[arg(
            short,
            long,
            value_name = "CONFIG",
            default_value = "plugin_config.yaml"
        )]
        config_path: PathBuf,
        /// Path to data directory of the cluster
        #[arg(long, value_name = "DATA_DIR", default_value = DEFAULT_DATA_DIR)]
        data_dir: PathBuf,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
        /// Choose plugin which config should be applied
        #[arg(long, value_name = "PLUGIN_NAME")]
        plugin_name: Option<String>,
        #[arg(long, value_name = "BINARY_PATH", default_value = "picodata")]
        picodata_path: PathBuf,
    },
}

#[derive(Subcommand)]
enum Status {
    /// List cluster instances with status based on comparison with topology.toml
    Instances {
        /// Path to topology file, relative to --plugin-path
        #[arg(short, long, value_name = "TOPOLOGY", default_value = "topology.toml")]
        topology: PathBuf,
        /// Path to data directory of the cluster
        #[arg(long, value_name = "DATA_DIR", default_value = DEFAULT_DATA_DIR)]
        data_dir: PathBuf,
        /// Path to the plugin's project directory
        #[arg(long, value_name = "PLUGIN_PATH", default_value = "./")]
        plugin_path: PathBuf,
        /// Specify path to picodata binary
        #[arg(long, value_name = "BINARY_PATH", default_value = "picodata")]
        picodata_path: PathBuf,
        /// Output format
        #[arg(long, value_name = "FORMAT", default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
}

/// Separated supervisor process to kill child processes if the parent is dead.
///
/// # Safety
///
/// This function is safe because it uses safety functions from `libc` without side effects.
fn run_child_killer() {
    let master_pid = std::process::id();

    unsafe {
        match fork() {
            Ok(ForkResult::Parent { .. }) => return,
            Ok(ForkResult::Child) => (),
            Err(_) => log::warn!("Error run supervisor process"),
        }

        libc::setsid();
    }

    let master_pid = i32::try_from(master_pid).expect("Master PID to big");

    loop {
        let ret = unsafe { libc::kill(master_pid, 0) };
        if ret != 0 {
            unsafe { libc::killpg(master_pid, libc::SIGKILL) };
            break;
        }

        thread::sleep(Duration::from_secs(CK_CHECK_PARRENT_INTERVAL_SEC));
    }

    process::exit(0)
}

fn is_required_path_exists(
    plugin_dir: &Path,
    required_path: &Path,
    error_message: &str,
    exit_code: i32,
) {
    if required_path.exists() {
        return;
    }
    if plugin_dir.join(required_path).exists() {
        return;
    }

    println!("{error_message}");
    process::exit(exit_code);
}

// Add new member to Cargo.toml, additionally checks proper
// environment for `plugin add` command
fn modify_workspace(plugin_name: &str, plugin_path: &Path) -> Result<()> {
    let cargo_toml_path = plugin_path.join("Cargo.toml");

    let content = fs::read_to_string(&cargo_toml_path)?;
    let mut doc = content.parse::<DocumentMut>()?;

    let workspace = doc.get("workspace").and_then(Item::as_table);
    if workspace.is_none() {
        bail!("You are trying to add plugin outside of workspace directory");
    }

    let workspace = doc["workspace"].as_table_mut().unwrap();

    let already_exists = workspace
        .get("members")
        .and_then(Item::as_value)
        .and_then(Value::as_array)
        .is_some_and(|members| members.iter().any(|v| v.as_str() == Some(plugin_name)));

    if already_exists {
        bail!("Plugin with this name already exists");
    }

    let members = workspace
        .get_mut("members")
        .and_then(Item::as_value_mut)
        .and_then(Value::as_array_mut)
        .expect("Members field can't be found");

    members.push(plugin_name);

    fs::write(cargo_toml_path, doc.to_string())?;

    Ok(())
}

fn parse_loopback(s: &str) -> Result<Ipv4Addr> {
    let ip: Ipv4Addr = s.parse()?;
    if !ip.is_loopback() {
        bail!("{ip} is not a loopback address (127.0.0.0/8)");
    }
    Ok(ip)
}

#[allow(clippy::too_many_lines)]
fn main() -> Result<()> {
    logger::init_logger();
    let cli = Cli::parse_from(env::args().skip(1));

    log::info!("pike {}", env!("CARGO_PKG_VERSION"));

    match cli.command {
        Command::Run {
            topology,
            data_dir,
            disable_install_plugins: disable_plugin_install,
            host,
            base_bin_port,
            base_http_port,
            picodata_path,
            base_pg_port,
            release,
            target_dir,
            daemon,
            disable_colors,
            plugin_path,
            no_build,
            config_path,
            instance_name,
            with_web_auth,
            with_audit,
            wait_vshard_discovery,
            wait_vshard_discovery_timeout,
            wait_vshard_idle_timeout,
            wait_instance_online_timeout,
        } => {
            is_required_path_exists(&plugin_path, &topology, CARING_PIKE, 1);

            if !daemon {
                run_child_killer();
            }

            let topology = commands::run::Topology::parse_toml(&plugin_path.join(topology))?;

            let params = commands::run::ParamsBuilder::default()
                .topology(topology)
                .data_dir(data_dir)
                .disable_plugin_install(disable_plugin_install)
                .host(host)
                .base_bin_port(base_bin_port)
                .base_http_port(base_http_port)
                .picodata_path(picodata_path)
                .base_pg_port(base_pg_port)
                .use_release(release)
                .target_dir(target_dir)
                .daemon(daemon)
                .disable_colors(disable_colors)
                .plugin_path(plugin_path)
                .no_build(no_build)
                .config_path(config_path)
                .instance_name(instance_name)
                .with_web_auth(with_web_auth)
                .with_audit(with_audit)
                .wait_vshard_discovery(wait_vshard_discovery)
                .wait_vshard_discovery_timeout(wait_vshard_discovery_timeout)
                .wait_vshard_idle_timeout(wait_vshard_idle_timeout)
                .wait_instance_online_timeout(wait_instance_online_timeout)
                .build()
                .unwrap();
            commands::run::cmd(params).context("failed to execute Run command")?;
        }
        Command::Stop {
            data_dir,
            plugin_path,
            instance_name,
            signal,
            timeout,
        } => {
            is_required_path_exists(&plugin_path, &data_dir, CARING_PIKE, 1);

            run_child_killer();
            let params = commands::stop::ParamsBuilder::default()
                .data_dir(data_dir)
                .plugin_path(plugin_path)
                .instance_name(instance_name)
                .signal(signal)
                .timeout(timeout)
                .build()
                .unwrap();
            commands::stop::cmd(&params).context("failed to execute \"stop\" command")?;
        }
        Command::Expel {
            instance_name,
            data_dir,
            plugin_path,
            picodata_path,
            force,
            timeout,
        } => {
            is_required_path_exists(&plugin_path, &data_dir, CARING_PIKE, 1);

            run_child_killer();
            let params = commands::expel::ParamsBuilder::default()
                .instance_name(instance_name)
                .data_dir(data_dir)
                .plugin_path(plugin_path)
                .picodata_path(picodata_path)
                .force(force)
                .timeout(timeout)
                .build()
                .unwrap();
            commands::expel::cmd(&params).context("failed to execute \"expel\" command")?;
        }
        Command::Switchover {
            replicaset_name,
            data_dir,
            plugin_path,
            picodata_path,
            timeout,
        } => {
            is_required_path_exists(&plugin_path, &data_dir, CARING_PIKE, 1);

            run_child_killer();
            let params = commands::switchover::ParamsBuilder::default()
                .replicaset_name(replicaset_name)
                .data_dir(data_dir)
                .plugin_path(plugin_path)
                .picodata_path(picodata_path)
                .timeout(timeout)
                .build()
                .unwrap();
            commands::switchover::cmd(&params)
                .context("failed to execute \"switchover\" command")?;
        }
        Command::Status { command } => match command {
            Status::Instances {
                topology,
                data_dir,
                plugin_path,
                picodata_path,
                format,
            } => {
                is_required_path_exists(&plugin_path, &topology, CARING_PIKE, 1);

                run_child_killer();

                let topology = commands::run::Topology::parse_toml(&plugin_path.join(topology))?;

                let params = commands::status::ParamsBuilder::default()
                    .topology(topology)
                    .data_dir(data_dir)
                    .plugin_path(plugin_path)
                    .picodata_path(picodata_path)
                    .format(format)
                    .build()
                    .unwrap();
                commands::status::cmd(&params)
                    .context("failed to execute \"status instances\" command")?;
            }
        },
        Command::Clean {
            data_dir,
            plugin_path,
        } => {
            is_required_path_exists(&plugin_path, &data_dir, HUNGRY_SHARK, 0);

            run_child_killer();
            commands::clean::cmd(&data_dir, &plugin_path)
                .context("failed to execute \"clean\" command")?;
        }
        Command::Ride {} => {
            ride::cmd()?;
        }
        Command::Enter {
            instance_name,
            data_dir,
            plugin_path,
            picodata_path,
        } => {
            is_required_path_exists(&plugin_path, &data_dir, CARING_PIKE, 1);

            run_child_killer();
            commands::enter::cmd(&instance_name, &data_dir, &plugin_path, &picodata_path)
                .context("failed to execute \"enter\" command")?;
        }
        Command::Plugin { command } => {
            run_child_killer();
            match command {
                Plugin::Pack {
                    debug,
                    target_dir,
                    plugin_path,
                    no_build,
                    archive_name,
                } => {
                    is_required_path_exists(&plugin_path, Path::new("Cargo.toml"), CARING_PIKE, 1);

                    commands::plugin::pack::cmd(
                        debug,
                        &target_dir,
                        &plugin_path,
                        no_build,
                        archive_name.as_ref(),
                    )
                    .context("failed to execute \"pack\" command")?;
                }
                Plugin::Build {
                    release,
                    target_dir,
                    plugin_path,
                } => {
                    is_required_path_exists(&plugin_path, Path::new("Cargo.toml"), CARING_PIKE, 1);

                    commands::plugin::build::cmd(release, &target_dir, &plugin_path)
                        .context("failed to execute \"build\" command")?;
                }
                Plugin::New {
                    path,
                    without_git,
                    workspace,
                } => commands::plugin::new::cmd(Some(&path), without_git, workspace)
                    .context("failed to execute \"plugin new\" command")?,
                Plugin::Init {
                    without_git,
                    workspace,
                } => commands::plugin::new::cmd(None, without_git, workspace)
                    .context("failed to execute \"init\" command")?,
                Plugin::Add { path, plugin_path } => {
                    is_required_path_exists(&plugin_path, Path::new("Cargo.toml"), CARING_PIKE, 1);

                    modify_workspace(path.file_name().unwrap().to_str().unwrap(), &plugin_path)
                        .context("failed to add new plugin to workspace")?;

                    commands::plugin::new::cmd(Some(&plugin_path.join(&path)), true, false)
                        .context("failed to execute \"add\" command")?;

                    fs::remove_file(plugin_path.join(&path).join("picodata.yaml"))?;
                    fs::remove_file(plugin_path.join(&path).join("topology.toml"))?;
                }
            }
        }
        Command::Config { command } => {
            run_child_killer();
            match command {
                Config::Apply {
                    config_path,
                    data_dir,
                    plugin_path,
                    plugin_name,
                    picodata_path,
                } => {
                    let params = commands::config::apply::ParamsBuilder::default()
                        .config_path(config_path)
                        .data_dir(data_dir)
                        .plugin_path(plugin_path)
                        .plugin_name(plugin_name)
                        .picodata_path(picodata_path)
                        .build()
                        .unwrap();
                    commands::config::apply::cmd(&params)
                        .context("failed to execute \"config apply\" command")?;
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_loopback;

    #[test]
    fn host_must_be_a_loopback_address() {
        assert_eq!(
            parse_loopback("127.1.2.3").unwrap().octets(),
            [127, 1, 2, 3]
        );
        assert!(parse_loopback("0.0.0.0").is_err());
        assert!(parse_loopback("192.168.0.1").is_err());
        assert!(parse_loopback("localhost").is_err());
    }
}

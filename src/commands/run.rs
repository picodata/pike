mod readiness;

use crate::commands::lib::timeout::Timeout;
use crate::healthcheck::api::get_health_status;
use anyhow::{anyhow, bail, Context, Result};
use derive_builder::Builder;
use log::{error, info, warn};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use rand::RngExt;
use serde::Deserialize;
use serde_norway::{Mapping, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::ops::RangeInclusive;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::{self};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::commands::config::apply::{
    config_queries, read_config_from_path, ConfigMap, ConfigSource,
};
use crate::commands::lib::instance_info::InstanceSocketClient;
use crate::commands::lib::{
    cargo_build, copy_directory_tree, find_active_socket_path, get_cluster_dir,
    log_instance_skipped, log_instance_started, logger, run_query_in_picodata_admin,
    spawn_picodata_admin, unpack_shipping_archive,
};
use crate::commands::lib::{get_active_socket_path, BuildType, DEFAULT_DATA_DIR};
use crate::commands::lib::{is_plugin_archive, is_plugin_dir, is_plugin_shipping_dir};

use crate::helpers::cargo_manifest::{
    read_package_info, read_toml_document, MANIFEST_TEMPLATE_NAME,
};

pub const INSTANCE_PID_FILENAME: &str = "pid";

const BAFFLED_WHALE: &str = r"
  __________________________________________________________
/ Iiiiiiiiit seeeeeems Piiiiicooooodaaaaataaaaaa iiiiiiiiis \
| noooooooot iiiiiinstaaaaaalleeeeed oooooon yyyyyooooouuur |
\ syyyyyyysteeeeeeem.                                       /
  ----------------------------------------------------------
  |
  |
  |     .-------------'```'----....,,__                        _,
  |    |                               `'`'`'`'-.,.__        .'(
  |    |                                             `'--._.'   )
  |    |                                                   `'-.<
  |    \               .-'`'-.                            -.    `\
   \    \               -.o_.     _                     _,-'`\    |
    \_   ``````''--.._.-=-._    .'  \            _,,--'`      `-._(
          (^^^^^^^^`___    '-. |    \  __,,..--'                 `
           `````````   `'--..___\    |`
                                 `-.,'
 ";

// Default timeout for waiting of instance to become Online.
pub const DEFAULT_INSTANCE_ONLINE_TIMEOUT: Timeout = Timeout::from_secs(300);

// Default total timeout for waiting of vshard rebalancing and discovery completion.
pub const DEFAULT_VSHARD_DISCOVERY_TIMEOUT: Timeout = Timeout::from_secs(600);

// Default idle timeout: how long waiting for vshard may go without any progress.
pub const DEFAULT_VSHARD_IDLE_TIMEOUT: Timeout = Timeout::from_secs(60);
pub const DEFAULT_VSHARD_DISCOVERY_ENABLED: bool = true;

#[derive(Debug, Deserialize, Clone)]
pub struct Tier {
    pub replicasets: u8,
    pub replication_factor: u8,
}

#[derive(Debug, Deserialize, Clone)]
pub struct MigrationContextVar {
    pub name: String,
    pub value: String,
}

#[derive(Default, Debug, Deserialize, Clone)]
pub struct Service {
    pub tiers: Vec<String>,
}

/// Describes contents for provided plugin path
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginPathKind {
    /// Cargo workspace or a standalone project
    CrateOrWorkspaceDirectory,
    /// Directory with versioned plugin contents
    ShippingDirectory,
    /// Archive with shipping directory inside
    ShippingArchive,
}

#[derive(Default, Debug, Deserialize, Clone)]
pub struct Plugin {
    #[serde(default)]
    pub migration_context: Vec<MigrationContextVar>,
    #[serde(default)]
    #[serde(rename = "service")]
    pub services: BTreeMap<String, Service>,
    #[serde(skip)]
    pub version: Option<String>,
    /// Path to plugin, if it is located outside current directory.
    ///
    /// Supported formats:
    /// - Relative
    /// - Absolute
    ///
    /// Path should conform to one of path kinds, see [`PluginPathKind`]
    pub path: Option<PathBuf>,
    /// Path to a YAML file with service configuration applied between
    /// `MIGRATE TO` and `ENABLE`. Format is the same as of `config apply`.
    pub config: Option<PathBuf>,
}

impl Plugin {
    fn is_external(&self) -> bool {
        self.path.is_some()
    }
}

// Compares plugin version directory names: numeric dot-separated components
// are compared as numbers, so "1.0.10" is newer than "1.0.9" (in
// lexicographic order it is the other way around). A bare component
// outranks the same number with a suffix: "1.0.10" > "1.0.10-rc.1".
// Names without numeric components keep the lexicographic order.
fn version_component(s: &str) -> Option<(u64, &str)> {
    let digits = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    if digits == 0 {
        return None;
    }
    let number = s[..digits].parse().ok()?;
    Some((number, &s[digits..]))
}

fn version_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.split('.');
    let mut ib = b.split('.');
    loop {
        let ordering = match (
            ia.next().and_then(version_component),
            ib.next().and_then(version_component),
        ) {
            (Some((x, xs)), Some((y, ys))) => match (x.cmp(&y), xs.is_empty(), ys.is_empty()) {
                (Ordering::Equal, true, true) => Ordering::Equal,
                (Ordering::Equal, true, false) => Ordering::Greater,
                (Ordering::Equal, false, true) => Ordering::Less,
                (Ordering::Equal, false, false) => xs.cmp(ys),
                (other, _, _) => other,
            },
            // a component is not numeric or one name ended earlier:
            // the names are not plain dotted versions, compare as strings
            _ => return a.cmp(b),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
}

#[derive(Default, Debug, Deserialize, Clone)]
pub struct Topology {
    #[serde(rename = "tier")]
    pub tiers: BTreeMap<String, Tier>,
    #[serde(rename = "plugin")]
    #[serde(default)]
    pub plugins: BTreeMap<String, Plugin>,
    #[serde(default)]
    pub enviroment: BTreeMap<String, String>,
    #[serde(default)]
    pub pre_install_sql: Vec<String>,
    #[serde(default)]
    pub post_install_sql: Vec<String>,
}

impl Topology {
    /// Parse topology toml file and validate the fields.
    /// Emit warning upon meeting alien fields.
    pub fn parse_toml(path: &PathBuf) -> Result<Self> {
        let content = fs::read_to_string(path)
            .context(format!("failed to read topology from {}", path.display()))?;

        let deserializer = toml::de::Deserializer::parse(&content)
            .context(format!("failed to parse topology from {}", path.display()))?;

        let mut topology: Self = serde_ignored::deserialize(deserializer, |f| {
            warn!("Unknown field in topology TOML: {f}");
        })
        .map_err(anyhow::Error::from)?;

        // relative config path of an external plugin is anchored to the topology file
        let base = path.parent().unwrap_or(Path::new(""));
        for plugin in topology.plugins.values_mut() {
            if plugin.is_external() {
                if let Some(cfg) = plugin.config.as_mut().filter(|c| c.is_relative()) {
                    *cfg = std::path::absolute(base.join(&*cfg))?;
                }
            }
        }

        Ok(topology)
    }

    fn find_plugin_versions(&mut self, plugins_dir: &Path) -> Result<()> {
        for (plugin_name, plugin) in &mut self.plugins {
            let current_plugin_dir = plugins_dir.join(plugin_name);

            if !current_plugin_dir.exists() {
                bail!(
                    "plugin directory {} does not exist",
                    current_plugin_dir.display()
                );
            }
            let mut versions: Vec<_> = fs::read_dir(current_plugin_dir)?
                .map(|r| r.unwrap())
                .collect();
            versions.sort_by(
                |a, b| match (a.file_name().to_str(), b.file_name().to_str()) {
                    (Some(a), Some(b)) => version_cmp(a, b),
                    _ => a.path().cmp(&b.path()),
                },
            );
            let newest_version = versions
                .last()
                .unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .to_string();
            plugin.version = Some(newest_version);
        }
        Ok(())
    }

    fn has_external_plugins(&self) -> bool {
        self.plugins.values().any(Plugin::is_external)
    }

    /// Numbers of the instance directories (`i<N>`) of every tier, in the
    /// order `run` starts the instances: tiers in map order, `replicasets *
    /// replication_factor` instances per tier, one shared counter from 1.
    ///
    /// For example, a topology of
    ///
    /// ```toml
    /// [tier.storage]
    /// replicasets = 1
    /// replication_factor = 2
    ///
    /// [tier.router]
    /// replicasets = 2
    /// replication_factor = 1
    /// ```
    ///
    /// numbers the `router` instances `i1`, `i2` and the `storage`
    /// instances `i3`, `i4` (tiers are ordered alphabetically).
    #[must_use]
    pub fn tier_instance_ids(&self) -> Vec<(&str, RangeInclusive<u16>)> {
        // an instance can belong to only one tier
        let mut tiers = Vec::with_capacity(self.tiers.len());
        let mut id = 0_u16;

        for (tier_name, tier) in &self.tiers {
            let count = u16::from(tier.replicasets * tier.replication_factor);
            let instance_ids = (id + 1)..=(id + count);
            id += count;
            tiers.push((tier_name.as_str(), instance_ids));
        }

        tiers
    }

    /// The tier of the instance directory `i<id>`. Returns None if id lies
    /// beyond the last instance of the topology.
    #[must_use]
    pub fn tier_of_instance(&self, id: u16) -> Option<&str> {
        self.tier_instance_ids()
            .into_iter()
            .find(|(_, instance_ids)| instance_ids.contains(&id))
            .map(|(tier_name, _)| tier_name)
    }
}

fn plugin_install_queries(
    topology: &Topology,
    configs: &BTreeMap<String, ConfigMap>,
) -> Result<Vec<String>> {
    let mut queries: Vec<String> = Vec::new();

    for (plugin_name, plugin) in &topology.plugins {
        let Some(plugin_version) = plugin.version.as_ref() else {
            bail!("plugin version is missing for '{plugin_name}'");
        };

        // create plugin
        queries.push(format!(
            r#"CREATE PLUGIN "{plugin_name}" {plugin_version};"#
        ));

        // add services to tiers
        for (service_name, service) in &plugin.services {
            for tier_name in &service.tiers {
                queries.push(format!(r#"ALTER PLUGIN "{plugin_name}" {plugin_version} ADD SERVICE "{service_name}" TO TIER "{tier_name}";"#));
            }
        }

        // add migration context
        for migration_env in &plugin.migration_context {
            queries.push(format!(
                "ALTER PLUGIN \"{plugin_name}\" {plugin_version} SET migration_context.{}='{}';",
                migration_env.name, migration_env.value
            ));
        }

        // run migrations
        queries.push(format!(
            r#"ALTER PLUGIN "{plugin_name}" MIGRATE TO {plugin_version};"#
        ));

        // apply service configuration before `on_start` callback
        if let Some(config) = configs.get(plugin_name) {
            queries.extend(config_queries(plugin_name, plugin_version, config)?);
        }

        // enable plugin
        queries.push(format!(
            r#"ALTER PLUGIN "{plugin_name}" {plugin_version} ENABLE;"#
        ));
    }

    Ok(queries)
}

fn enable_plugins(
    topology: &Topology,
    configs: &BTreeMap<String, ConfigMap>,
    cluster_dir: &Path,
    picodata_path: &Path,
) -> Result<()> {
    let mut queries = plugin_install_queries(topology, configs)?;

    if !topology.post_install_sql.is_empty() {
        info!("Executing post-install SQL scripts...");
        for query in &topology.post_install_sql {
            queries.push(query.clone());
        }
    }

    execute_sql(cluster_dir, picodata_path, queries)?;

    for (plugin_name, plugin) in &topology.plugins {
        info!(
            "Plugin {plugin_name}:{} has been enabled",
            plugin.version.as_ref().unwrap()
        );
    }

    Ok(())
}

/// Find the directory of the workspace member whose package name is given plugin name.
fn find_workspace_member_dir(plugin_path: &Path, plugin_name: &str) -> Result<PathBuf> {
    let root = std::env::current_dir()?.join(plugin_path);
    let manifest = read_toml_document(&root.join("Cargo.toml"))?;
    let members = manifest
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array());

    for member in members.into_iter().flatten().filter_map(|m| m.as_str()) {
        let dir = root.join(member);
        if !dir.join(MANIFEST_TEMPLATE_NAME).exists() {
            continue;
        }
        if read_package_info(&dir, &root)?.name == plugin_name {
            return Ok(dir);
        }
    }
    bail!("no workspace member with package name '{plugin_name}'")
}

fn resolve_config_path(
    params: &Params,
    plugin_name: &str,
    plugin: &Plugin,
    path: &Path,
) -> Result<PathBuf> {
    // config paths of external plugins from topology.toml are already absolute
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    if plugin.is_external() {
        return Ok(params.plugin_path.join(path));
    }
    let base = if params.plugin_path.join(MANIFEST_TEMPLATE_NAME).exists() {
        params.plugin_path.clone()
    } else {
        find_workspace_member_dir(&params.plugin_path, plugin_name)?
    };
    Ok(base.join(path))
}

/// Read and validate service configs of all plugins before the cluster started
fn resolve_plugin_configs(params: &Params) -> Result<BTreeMap<String, ConfigMap>> {
    for name in params.plugin_configs.keys() {
        if !params.topology.plugins.contains_key(name) {
            bail!("config was passed for plugin '{name}', which is not declared in the topology");
        }
    }

    let mut configs = BTreeMap::new();
    for (name, plugin) in &params.topology.plugins {
        let source = params
            .plugin_configs
            .get(name)
            .cloned()
            .or_else(|| plugin.config.clone().map(ConfigSource::Path));
        let config = match source {
            None => continue,
            Some(ConfigSource::Map(map)) => map,
            Some(ConfigSource::Path(path)) => {
                let path = resolve_config_path(params, name, plugin, &path)
                    .context(format!("plugin '{name}'"))?;
                read_config_from_path(&path).context(format!("plugin '{name}'"))?
            }
        };

        let mut services: Vec<_> = config.keys().collect();
        services.sort();
        for svc in services {
            if !plugin.services.contains_key(svc) {
                let declared: Vec<_> = plugin.services.keys().map(String::as_str).collect();
                bail!(
                    "plugin '{name}': config contains service '{svc}' that is not declared in topology (declared: [{}])",
                    declared.join(", ")
                );
            }
        }
        configs.insert(name.clone(), config);
    }
    Ok(configs)
}

fn execute_sql(
    cluster_dir: &Path,
    picodata_path: &Path,
    queries: Vec<String>,
) -> Result<(), anyhow::Error> {
    let admin_socket = cluster_dir.join("i1").join("admin.sock");
    for query in queries {
        info!("picodata admin: {query}");

        let mut picodata_admin = spawn_picodata_admin(picodata_path, &admin_socket)?;

        {
            let picodata_stdin = picodata_admin.stdin.as_mut().unwrap();
            picodata_stdin
                .write_all(query.as_bytes())
                .context("failed to send plugin installation queries")?;
        }

        let exit_code = picodata_admin
            .wait()
            .context("failed to wait for picodata admin")?
            .code()
            .unwrap();

        let outputs: [Box<dyn Read + Send>; 2] = [
            Box::new(picodata_admin.stdout.unwrap()),
            Box::new(picodata_admin.stderr.unwrap()),
        ];

        let mut ignore_errors = false;
        for output in outputs {
            let reader = BufReader::new(output);
            for line in reader.lines() {
                let line = line.expect("failed to read picodata admin output");
                info!("picodata admin: {line}");

                // Ignore some types of error messages like re-enabling the plugin
                let err_messages_to_ignore: Vec<&str> = vec!["already enabled", "already exists"];
                for err_message in err_messages_to_ignore {
                    if line.contains(err_message) {
                        ignore_errors = true;
                    }
                }
            }
        }

        if exit_code == 1 && !ignore_errors {
            bail!("failed to execute picodata query {query}");
        }
    }
    Ok(())
}

fn get_ipv4_from_template_var(
    env_vars: &BTreeMap<String, String>,
    variable: &str,
) -> Option<SocketAddrV4> {
    let env_ipv4 = env_vars.get(variable)?;
    let env_ipv4 = env_ipv4.parse::<SocketAddrV4>().unwrap_or_else(|e| {
        panic!("could not parse {variable} to an ipv4 address: {e}. hint: use 127.0.0.1")
    });
    let ip = env_ipv4.ip();
    assert!(
        ip.is_loopback() || ip.is_unspecified(),
        "ipv4 address {env_ipv4:?} of variable {variable} \
        is not loopback (127.0.0.1) or unspecified (0.0.0.0), \
        so it can't be used in pike."
    );
    Some(env_ipv4)
}

fn get_picodata_version(picodata_path: &PathBuf) -> Result<String> {
    let picodata_output = Command::new(picodata_path).arg("--version").output();

    let picodata_output = match picodata_output {
        Ok(o) => o,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            println!("{BAFFLED_WHALE}");
            bail!("Picodata not found")
        }
        Err(err) => bail!("failed to get picodata version ({err})"),
    };

    Ok(str::from_utf8(&picodata_output.stdout)?.to_string())
}

#[allow(dead_code)]
pub struct PicodataInstanceProperties<'a> {
    pub bin_port: &'a u16,
    pub pg_port: &'a u16,
    pub http_port: &'a u16,
    pub data_dir: &'a Path,
    pub instance_name: &'a str,
    pub tier: &'a str,
    pub instance_id: &'a u16,
}

#[derive(Debug)]
pub struct PicodataInstance {
    instance_name: Arc<OnceLock<String>>,
    instance_id: u16,
    tier: String,
    log_threads: Option<Vec<JoinHandle<()>>>,
    child: Child,
    daemon: bool,
    disable_colors: bool,
    data_dir: PathBuf,
    log_file_path: PathBuf,
    pg_port: u16,
    bin_port: u16,
    http_port: u16,
    http_addr: SocketAddrV4,
}

impl PicodataInstance {
    /// Start the picodata process and wait for it to become Online.
    fn spawn_and_wait_online(
        instance_id: u16,
        plugins_dir: Option<&PathBuf>,
        tier: &str,
        run_params: &Params,
    ) -> Result<Self> {
        let mut pico_instance = Self::spawn(instance_id, plugins_dir, tier, run_params)?;
        pico_instance.wait_online(
            &run_params.picodata_path,
            run_params.wait_instance_online_timeout,
        )?;
        Ok(pico_instance)
    }

    /// Start the picodata process and return without waiting for it to join the cluster.
    #[allow(clippy::too_many_lines)]
    fn spawn(
        instance_id: u16,
        plugins_dir: Option<&PathBuf>,
        tier: &str,
        run_params: &Params,
    ) -> Result<Self> {
        // Properties
        let data_dir_name = Self::make_data_dir_name(instance_id);
        let tiers_config = get_merged_cluster_tier_config(
            &run_params.plugin_path,
            &run_params.config_path,
            &run_params.topology.tiers,
        )?;

        // Paths
        let cluster_dir = get_cluster_dir(&run_params.plugin_path, &run_params.data_dir);
        let instance_data_dir = cluster_dir.join(&data_dir_name);
        let log_file_path = instance_data_dir.join("picodata.log");
        let audit_file_path = instance_data_dir.join("audit.log");

        fs::create_dir_all(&instance_data_dir).context("Failed to create instance data dir")?;

        let mut template_env = minijinja::Environment::new();

        for x in &run_params.topology.enviroment {
            template_env.add_template(x.0.as_str(), x.1.as_str())?;
        }

        let env_templates_ctx = minijinja::context! {
            instance_id => instance_id,
        };
        let env_vars: BTreeMap<String, String> =
            Self::compute_env_vars(&template_env, &env_templates_ctx)?;

        let first_env_vars: BTreeMap<String, String> = Self::compute_env_vars(
            &template_env,
            &minijinja::context! {
                instance_id => 1,
            },
        )?;

        let mut child = Command::new(&run_params.picodata_path);
        child.envs(&env_vars);

        // Without `--host`, iproto and pgproto listen on 127.0.0.1 and HTTP on every
        // interface, so the Web UI is reachable from other machines.
        let host = run_params.host.unwrap_or(Ipv4Addr::LOCALHOST);
        let http_host = run_params.host.unwrap_or(Ipv4Addr::UNSPECIFIED);
        let first_instance_bin_ipv4 =
            get_ipv4_from_template_var(&first_env_vars, "PICODATA_IPROTO_LISTEN")
                .unwrap_or(SocketAddrV4::new(host, run_params.base_bin_port + 1));
        let bin_ipv4 = get_ipv4_from_template_var(&env_vars, "PICODATA_IPROTO_LISTEN").unwrap_or(
            SocketAddrV4::new(host, run_params.base_bin_port + instance_id),
        );
        let http_ipv4 = get_ipv4_from_template_var(&env_vars, "PICODATA_HTTP_LISTEN").unwrap_or(
            SocketAddrV4::new(http_host, run_params.base_http_port + instance_id),
        );
        let pg_ipv4 = get_ipv4_from_template_var(&env_vars, "PICODATA_PG_LISTEN").unwrap_or(
            SocketAddrV4::new(host, run_params.base_pg_port + instance_id),
        );

        child.args([
            "run",
            "--instance-dir",
            instance_data_dir.to_str().expect("unreachable"),
            "--iproto-listen",
            &bin_ipv4.to_string(),
            "--peer",
            &first_instance_bin_ipv4.to_string(),
            "--http-listen",
            &http_ipv4.to_string(),
            "--pg-listen",
            &pg_ipv4.to_string(),
            "--tier",
            tier,
            "--config-parameter",
            &format!("cluster.tier={tiers_config}"),
        ]);

        let config_path = run_params.plugin_path.join(&run_params.config_path);
        if config_path.exists() {
            // Template the config file with instance_id
            let instance_config_path =
                Self::template_config(&config_path, &instance_data_dir, &env_templates_ctx)?;
            child.args([
                "--config",
                instance_config_path.to_str().unwrap_or("./picodata.yaml"),
            ]);
        } else {
            warn!(
                "couldn't locate picodata config at {} - skipping.",
                config_path.to_str().unwrap()
            );
        }

        if let Some(plugins_dir) = plugins_dir {
            child.args([
                "--share-dir",
                plugins_dir.to_str().unwrap_or("target/debug"),
            ]);
        }

        if run_params.daemon {
            child.stdout(Stdio::null()).stderr(Stdio::null());
            child.args(["--log", log_file_path.to_str().expect("unreachable")]);
        } else {
            child.stdout(Stdio::piped()).stderr(Stdio::piped());
        }

        if run_params.with_audit {
            child.args(["--audit", audit_file_path.to_str().expect("unreachable")]);
        }

        let child = child
            .spawn()
            .context(format!("failed to start picodata instance: {instance_id}"))?;

        let mut pico_instance = PicodataInstance {
            instance_name: Arc::new(OnceLock::new()),
            tier: tier.to_string(),
            log_threads: None,
            child,
            daemon: run_params.daemon,
            disable_colors: run_params.disable_colors,
            data_dir: instance_data_dir,
            log_file_path,
            pg_port: pg_ipv4.port(),
            bin_port: bin_ipv4.port(),
            http_port: http_ipv4.port(),
            http_addr: http_ipv4,
            instance_id,
        };

        // Save pid of picodata process to kill it after
        pico_instance.make_pid_file()?;

        if !pico_instance.daemon {
            pico_instance.capture_logs()?;
        }

        Ok(pico_instance)
    }

    /// Wait for a started instance to become Online and learn its name.
    fn wait_online(&mut self, picodata_path: &PathBuf, timeout: Timeout) -> Result<()> {
        let cluster_dir = self
            .data_dir
            .parent()
            .expect("instance dir is in the cluster dir");

        let socket_client = self.socket_client(picodata_path);
        let interval = Duration::from_millis(100);
        let start = Instant::now();

        log::debug!(
            "Waiting for instance '{}' to become online (timeout {:?})",
            self.name(),
            timeout
        );

        loop {
            if start.elapsed() >= timeout {
                bail!(
                    "Timed out waiting for instance '{}' to become online after {:?}",
                    self.name(),
                    timeout
                );
            }

            thread::sleep(interval);

            let Ok(new_instance_name) = socket_client
                .instance_name()
                .inspect_err(|err| log::debug!("failed to get name of the instance: {err}"))
            else {
                continue;
            };

            // If name is already known, then socket is ready, i.e. we assume
            // call below should return without error.
            let instance_current_state = socket_client.current_state()?;
            if !instance_current_state.is_online() {
                info!("Waiting for '{new_instance_name}' to become 'Online'");
                continue;
            }

            // create symlink to real instance data dir
            let symlink_name = cluster_dir.join(&new_instance_name);
            let _ = fs::remove_file(&symlink_name);
            symlink(self.data_dir_name(), symlink_name)
                .context("failed create symlink to instance dir")?;

            self.instance_name.set(new_instance_name).unwrap();
            break;
        }

        Ok(())
    }

    /// Where pike reaches the instance's HTTP server: the address it listens on, or
    /// 127.0.0.1 when it listens on every interface.
    pub(crate) fn http_addr(&self) -> SocketAddrV4 {
        if self.http_addr.ip().is_unspecified() {
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.http_addr.port())
        } else {
            self.http_addr
        }
    }

    pub(crate) fn socket_client<'a>(&self, picodata_path: &'a PathBuf) -> InstanceSocketClient<'a> {
        InstanceSocketClient::new(&self.data_dir, picodata_path)
    }

    #[allow(dead_code)]
    #[allow(clippy::must_use_candidate)]
    pub fn properties(&self) -> PicodataInstanceProperties<'_> {
        PicodataInstanceProperties {
            bin_port: &self.bin_port,
            pg_port: &self.pg_port,
            http_port: &self.http_port,
            data_dir: &self.data_dir,
            instance_name: self.name(),
            tier: &self.tier,
            instance_id: &self.instance_id,
        }
    }

    fn compute_env_vars(
        template_env: &minijinja::Environment,
        ctx: &minijinja::Value,
    ) -> Result<BTreeMap<String, String>> {
        let mut result = BTreeMap::new();

        for (name, template) in template_env.templates() {
            result.insert(name.into(), template.render(ctx)?);
        }

        Ok(result)
    }

    /// Templates a picodata.yaml config file with jinja variables (e.g., `instance_id`).
    /// Returns the path to the templated config file in the instance data directory.
    fn template_config(
        config_path: &Path,
        instance_data_dir: &Path,
        ctx: &minijinja::Value,
    ) -> Result<PathBuf> {
        let config_content = fs::read_to_string(config_path).with_context(|| {
            format!(
                "failed to read picodata config at {}",
                config_path.display()
            )
        })?;

        let mut parser = minijinja::Environment::new();

        parser.add_template("config", &config_content)?;

        let template = parser.get_template("config")?;

        let rendered = template.render(ctx).with_context(|| {
            format!(
                "failed to render picodata config template at {}",
                config_path.display()
            )
        })?;

        let instance_config_path = instance_data_dir.join("picodata.yaml");
        fs::write(&instance_config_path, &rendered).with_context(|| {
            format!(
                "failed to write templated picodata config to {}",
                instance_config_path.display()
            )
        })?;

        Ok(instance_config_path)
    }

    fn capture_logs(&mut self) -> Result<()> {
        let mut rnd = rand::rng();
        let instance_name_color = (!self.disable_colors).then(|| {
            (
                rnd.random_range(30..220),
                rnd.random_range(30..220),
                rnd.random_range(30..220),
            )
        });

        let make_log_prefix = move |name: &str| {
            let log_prefix = format!("{name}: ");

            instance_name_color
                .map(|(r, g, b)| logger::truecolor(&log_prefix, r, g, b))
                .unwrap_or(log_prefix)
        };

        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&self.log_file_path)
            .expect("Failed to open log file");
        let file = Arc::new(Mutex::new(file));

        let mut log_threads = vec![];

        let stdout = self.child.stdout.take().expect("Failed to capture stdout");
        let stderr = self.child.stderr.take().expect("Failed to capture stderr");
        let outputs: [Box<dyn Read + Send>; 2] = [Box::new(stdout), Box::new(stderr)];
        for child_output in outputs {
            let instance_name = Arc::clone(&self.instance_name);
            let mut log_prefix = make_log_prefix(self.name());
            let mut is_name_resolved = instance_name.get().is_some();
            let file = file.clone();

            let wrapper = move || {
                let stdout_lines = BufReader::new(child_output).lines();
                for line in stdout_lines {
                    let line = line.unwrap();

                    // Instance name becomes resolved after the instance
                    // becomes Online, so we can update the log prefix.
                    if !is_name_resolved {
                        if let Some(name) = instance_name.get() {
                            log_prefix = make_log_prefix(name);
                            is_name_resolved = true;
                        }
                    }

                    println!("{log_prefix}{line}");
                    writeln!(file.lock().unwrap(), "{line}")
                        .expect("Failed to write line to log file");
                }
            };

            let t = thread::Builder::new()
                .name(format!("log_catcher::{}", self.name()))
                .spawn(wrapper)?;

            log_threads.push(t);
        }

        self.log_threads = Some(log_threads);

        Ok(())
    }

    fn make_pid_file(&self) -> Result<()> {
        let pid = self.child.id();
        let pid_location = self.data_dir.join(INSTANCE_PID_FILENAME);
        let mut file = File::create(pid_location)?;
        writeln!(file, "{pid}")?;
        Ok(())
    }

    pub(crate) fn make_data_dir_name(id: u16) -> String {
        format!("i{id}")
    }

    /// If name is already resolved, return it.
    /// Otherwise, return name of the instance data dir (e.g., 'i1').
    fn name(&self) -> &str {
        self.instance_name
            .get()
            .map_or_else(|| self.data_dir_name(), |name| name.as_str())
    }

    /// Return name of the instance data dir (e.g., 'i1').
    fn data_dir_name(&self) -> &str {
        self.data_dir.file_name().and_then(OsStr::to_str).unwrap()
    }

    fn kill(&mut self) -> Result<()> {
        Ok(self.child.kill()?)
    }

    fn join(&mut self) {
        let Some(threads) = self.log_threads.take() else {
            return;
        };
        for h in threads {
            h.join()
                .expect("Failed to join thread for picodata instance");
        }
    }
}

impl Drop for PicodataInstance {
    fn drop(&mut self) {
        if self.daemon {
            return;
        }

        // Send kill to avoid infinite
        // waiting of blocking processes.
        let _ = self.child.kill();

        self.child
            .wait()
            .expect("Failed to wait for picodata instance");
    }
}

fn get_merged_cluster_tier_config(
    plugin_path: &Path,
    config_path: &Path,
    tiers: &BTreeMap<String, Tier>,
) -> Result<String> {
    let picodata_conf_path = plugin_path.join(config_path);

    // Отсутствие файла — валидный пустой конфиг
    let maybe_raw = fs::read_to_string(&picodata_conf_path);
    let root_value: Value = match maybe_raw {
        Err(e) if e.kind() == ErrorKind::NotFound => Value::Mapping(Mapping::new()),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "failed to read picodata config at {}",
                    picodata_conf_path.display()
                )
            })
        }
        Ok(raw) => {
            // Пустой файл — валидный пустой конфиг
            if raw.trim().is_empty() {
                Value::Mapping(Mapping::new())
            } else {
                serde_norway::from_str::<Value>(&raw).with_context(|| {
                    format!(
                        "invalid YAML in picodata config at {}",
                        picodata_conf_path.display()
                    )
                })?
            }
        }
    };

    let root_map = match root_value {
        Value::Mapping(m) => m,
        other => {
            bail!(
                "invalid root in picodata config at {}: expected YAML mapping object, got {:?}",
                picodata_conf_path.display(),
                other
            );
        }
    };

    let cluster_params = root_map
        .get("cluster")
        .and_then(Value::as_mapping)
        .cloned()
        .unwrap_or_else(Mapping::new);

    let mut tier_params = cluster_params
        .get("tier")
        .and_then(Value::as_mapping)
        .cloned()
        .unwrap_or_else(Mapping::new);

    for value in tier_params.values_mut() {
        if value.is_null() {
            *value = Value::Mapping(Mapping::new());
        }
    }

    for (tier_name, tier_value) in tiers {
        tier_params
            .entry(Value::String(tier_name.clone()))
            .and_modify(|entry| {
                if let Value::Mapping(ref mut map) = entry {
                    map.insert(
                        Value::String("replication_factor".into()),
                        Value::Number(tier_value.replication_factor.into()),
                    );
                }
            })
            .or_insert_with(|| {
                let mut map = Mapping::new();
                map.insert(
                    Value::String("replication_factor".into()),
                    Value::Number(tier_value.replication_factor.into()),
                );
                Value::Mapping(map)
            });
    }

    serde_json::to_string(&tier_params).context("failed to serialize cluster.tier to JSON")
}

fn get_external_plugin_path_kind(path: &Path) -> Result<PluginPathKind> {
    // Forbid symlinks explicitly to avoid confusing copies/unpacks
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        bail!(
            "symlink as external plugin path is not supported: {}",
            path.display()
        );
    }

    let meta = path.metadata().with_context(|| {
        format!(
            "failed to query external plugin path metadata at {}",
            path.display()
        )
    })?;

    if meta.is_file() {
        return match is_plugin_archive(path) {
            Ok(()) => Ok(PluginPathKind::ShippingArchive),
            Err(error) => Err(error.context("external plugin path is an unknown file")),
        };
    }
    if meta.is_dir() {
        if is_plugin_dir(path) {
            return Ok(PluginPathKind::CrateOrWorkspaceDirectory);
        }
        return match is_plugin_shipping_dir(path) {
            Ok(()) => Ok(PluginPathKind::ShippingDirectory),
            Err(error) => {
                Err(error.context("external plugin path directory has invalid structure"))
            }
        };
    }
    // should be unreachable
    bail!("unknown external plugin path type: '{}'", path.display());
}

/// Helper function for `prepare_external_plugins` receding repeating code
fn materialize_external_plugin(
    name: &str,
    kind: PluginPathKind,
    path: &PathBuf,
    params: &Params,
    plugin_run_dir: &Path,
) -> Result<()> {
    match kind {
        PluginPathKind::ShippingArchive => {
            unpack_shipping_archive(path, plugin_run_dir).with_context(|| {
                format!(
                    "failed to unpack shipping archive for plugin '{}' from '{}'",
                    name,
                    path.display()
                )
            })?;
        }
        PluginPathKind::ShippingDirectory => {
            copy_directory_tree(path, plugin_run_dir).with_context(|| {
                format!(
                    "failed to copy shipping directory for plugin '{}' from '{}'",
                    name,
                    path.display()
                )
            })?;
        }
        PluginPathKind::CrateOrWorkspaceDirectory => {
            let (profile, target_dir) = (params.get_build_profile(), &params.target_dir);
            if !params.no_build {
                cargo_build(profile, target_dir, path).with_context(|| {
                    format!(
                        "failed to build external cargo plugin '{}' at '{}'",
                        name,
                        path.display()
                    )
                })?;
            }
            let src_shipping_dir = path.join(target_dir).join(profile.to_string()).join(name);
            copy_directory_tree(&src_shipping_dir, plugin_run_dir).with_context(|| {
                format!(
                    "failed to copy built plugin '{}' from '{}' (profile {})",
                    name,
                    src_shipping_dir.display(),
                    profile
                )
            })?;
        }
    }
    Ok(())
}

/// Prepares plugin directory structure for external plugins from topology
///
/// Depending on whether plugin path destination is plugin project directory,
/// built plugin directory or zip-packed plugin directory, maybe invoke cargo build
fn prepare_external_plugins(params: &Params, plugin_run_dir: &Path) -> Result<()> {
    if !params.topology.has_external_plugins() {
        return Ok(());
    }

    let external_plugins: Vec<_> = params
        .topology
        .plugins
        .iter()
        .filter(|(_, p)| p.is_external())
        .collect();

    info!(
        "Found {} external plugins, loading into {}",
        external_plugins.len(),
        plugin_run_dir.display()
    );

    let mut path_info: HashMap<&str, (PluginPathKind, PathBuf)> =
        HashMap::with_capacity(external_plugins.len());

    for (name, plugin) in external_plugins {
        let path = plugin
            .path
            .as_ref()
            .ok_or_else(|| anyhow!("external plugin '{name}' has no path"))?;
        let kind = get_external_plugin_path_kind(path).with_context(|| {
            format!(
                "failed to validate external path '{}' for plugin {}",
                path.display(),
                name
            )
        })?;
        path_info.insert(name.as_str(), (kind, path.clone()));
    }

    for (name, (kind, path)) in &path_info {
        materialize_external_plugin(name, *kind, path, params, plugin_run_dir)?;
    }
    Ok(())
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Builder, Clone)]
pub struct Params {
    topology: Topology,
    #[builder(default = "PathBuf::from(DEFAULT_DATA_DIR)")]
    data_dir: PathBuf,
    #[builder(default = "false")]
    disable_plugin_install: bool,
    /// Loopback address every instance listens on, instead of 127.0.0.1 for iproto and
    /// pgproto and 0.0.0.0 for HTTP. `PICODATA_*_LISTEN` in the topology still wins.
    #[builder(default)]
    host: Option<Ipv4Addr>,
    #[builder(default = "3000")]
    base_bin_port: u16,
    #[builder(default = "8000")]
    base_http_port: u16,
    #[builder(default = "PathBuf::from(\"picodata\")")]
    picodata_path: PathBuf,
    #[builder(default = "5432")]
    base_pg_port: u16,
    #[builder(default = "false")]
    use_release: bool,
    #[builder(default = "PathBuf::from(\"target\")")]
    target_dir: PathBuf,
    #[builder(default = "false")]
    daemon: bool,
    #[builder(default = "false")]
    disable_colors: bool,
    #[builder(default = "PathBuf::from(\"./\")")]
    plugin_path: PathBuf,
    #[builder(default = "false")]
    no_build: bool,
    #[builder(default = "PathBuf::from(\"./picodata.yaml\")")]
    config_path: PathBuf,
    #[builder(default)]
    instance_name: Option<String>,
    #[builder(default = "false")]
    with_web_auth: bool,
    #[builder(default = "false")]
    with_audit: bool,
    #[builder(default = DEFAULT_VSHARD_DISCOVERY_ENABLED)]
    wait_vshard_discovery: bool,
    #[builder(default = DEFAULT_VSHARD_DISCOVERY_TIMEOUT, setter(into))]
    wait_vshard_discovery_timeout: Timeout,
    #[builder(default = DEFAULT_VSHARD_IDLE_TIMEOUT, setter(into))]
    wait_vshard_idle_timeout: Timeout,
    #[builder(default = DEFAULT_INSTANCE_ONLINE_TIMEOUT, setter(into))]
    wait_instance_online_timeout: Timeout,
    /// Plugin name -> source of its service config (file or in-memory map).
    /// Replaces `config` from the plugin's section in the topology
    #[builder(default, setter(custom))]
    plugin_configs: BTreeMap<String, ConfigSource>,
}

impl ParamsBuilder {
    /// Set service config of one plugin: a path to a YAML file (`PathBuf`)
    /// or an in-memory map (`ConfigMap`).
    /// It will replace `config` section of this plugin from topology
    #[allow(unused)]
    pub fn add_plugin_config(
        &mut self,
        plugin_name: impl Into<String>,
        source: impl Into<ConfigSource>,
    ) -> &mut Self {
        self.plugin_configs
            .get_or_insert_with(BTreeMap::new)
            .insert(plugin_name.into(), source.into());
        self
    }
}

impl Params {
    /// Plugin project directory configured for this run.
    pub fn get_plugin_path(&self) -> &Path {
        &self.plugin_path
    }

    /// Configured data directory, before resolving it against the plugin path.
    pub fn get_data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn get_build_profile(&self) -> BuildType {
        if self.use_release {
            BuildType::Release
        } else {
            BuildType::Debug
        }
    }

    pub fn get_plugins_dir(&self) -> PathBuf {
        let build_profile = self.get_build_profile();
        self.plugin_path
            .join(self.target_dir.join(build_profile.to_string()))
    }

    pub fn get_cluster_dir(&self) -> PathBuf {
        get_cluster_dir(self.get_plugin_path(), self.get_data_dir())
    }
}

fn configure_web_auth<F>(
    picodata_path: &Path,
    socket_path: &Path,
    with_web_auth: bool,
    run_admin: F,
) -> Result<()>
where
    F: Fn(&Path, &Path, &str) -> Result<String>,
{
    if with_web_auth {
        run_admin(picodata_path, socket_path, "ALTER SYSTEM RESET jwt_secret;")
            .context("failed to enable WebUI authentication (RESET jwt_secret)")?;
        info!("WebUI auth: включена (RESET jwt_secret).");
    } else {
        run_admin(
            picodata_path,
            socket_path,
            "ALTER SYSTEM SET jwt_secret = '';",
        )
        .context("failed to disable WebUI authentication (SET jwt_secret='')")?;
        info!("WebUI auth: отключена (jwt_secret='').");
    }
    Ok(())
}

// При ошибке только предупреждаем, запуск не падает
fn apply_web_auth_setting(params: &Params, cluster_dir: &Path) -> Result<()> {
    let Some(socket_path) = find_active_socket_path(cluster_dir)? else {
        bail!("не удалось найти активный admin.sock для применения настройки WebUI auth");
    };

    let run_admin = |p: &Path, s: &Path, q: &str| run_query_in_picodata_admin(p, s, q);

    if let Err(err) = configure_web_auth(
        &params.picodata_path,
        &socket_path,
        params.with_web_auth,
        run_admin,
    ) {
        warn!("Не удалось применить WebUI auth настройку: {err:#}");
    }

    Ok(())
}

fn run_single_instance(
    params: &Params,
    plugins_dir: Option<&PathBuf>,
) -> anyhow::Result<Vec<PicodataInstance>> {
    let instance_name = params.instance_name.as_ref().unwrap().clone();
    let cluster_dir = params.get_cluster_dir();

    // Check whether instance is already started.
    if get_active_socket_path(&cluster_dir, &instance_name).is_some() {
        log_instance_skipped(instance_name);
        return Ok(vec![]);
    }

    let dirs = fs::read_dir(&cluster_dir).context(format!(
        "cluster data dir with path {} does not exist",
        cluster_dir.to_string_lossy()
    ))?;

    info!(
        "running picodata cluster instance '{instance_name}', data folder: {}",
        cluster_dir.join(&instance_name).to_string_lossy()
    );

    // Find directory that belongs to instance.
    let mut instance_dir = dirs
        .into_iter()
        .find_map(|result| {
            let dir_entry = result.ok()?;
            let filename = dir_entry.file_name();

            let Some(dir_name) = filename.to_str() else {
                // skip non UTF-8 strings
                return None;
            };

            if dir_name != instance_name {
                return None;
            }

            Some(dir_entry.path())
        })
        .ok_or({
            anyhow::anyhow!("failed to locate directory of the instance '{instance_name}")
        })?;

    if instance_dir.is_symlink() {
        instance_dir = fs::read_link(instance_dir)?;
    }
    let pico_instance_name = instance_dir
        .file_name()
        .expect("unreachable: canonicalized path cannot have .. as filename")
        .to_str();
    let instance_id = pico_instance_name
        .expect("unreachable: instance path should be convertible to str")[1..]
        .parse::<u16>()?;

    let instance_tier_name = params
        .topology
        .tier_of_instance(instance_id)
        .unwrap_or_default();

    let pico_instance = PicodataInstance::spawn_and_wait_online(
        instance_id,
        plugins_dir,
        instance_tier_name,
        params,
    )?;

    log_instance_started(instance_name);

    apply_web_auth_setting(params, &cluster_dir)?;

    Ok(vec![pico_instance])
}

fn run_cluster(params: &Params, plugins_dir: Option<&PathBuf>) -> Result<Vec<PicodataInstance>> {
    assert!(params.instance_name.is_none(), "invariant");

    let cluster_dir = params.get_cluster_dir();
    let picodata_version = get_picodata_version(&params.picodata_path)?;

    // Validate service configs before any instance started
    let configs = if params.disable_plugin_install {
        BTreeMap::new()
    } else {
        resolve_plugin_configs(params)?
    };

    info!("Running the cluster with {picodata_version}...");
    let start_cluster_run = Instant::now();
    let mut picodata_processes = start_instances_in_tiers(params, plugins_dir)?;

    readiness::wait_instances_ready(&picodata_processes)?;
    apply_web_auth_setting(params, &cluster_dir)?;

    if params.wait_vshard_discovery {
        readiness::wait_vshard_discovery(&picodata_processes, params)?;
    }

    if !params.topology.pre_install_sql.is_empty() {
        info!("Executing pre-install SQL scripts...");
        let mut queries: Vec<String> = Vec::new();
        for query in &params.topology.pre_install_sql {
            queries.push(query.clone());
        }
        execute_sql(&cluster_dir, &params.picodata_path, queries)?;
    }

    if !params.disable_plugin_install && !params.topology.plugins.is_empty() {
        if plugins_dir.is_none() {
            bail!("failed to enable plugins: directory with plugins is missing.")
        }
        info!("Enabling plugins...");
        let result = enable_plugins(
            &params.topology,
            &configs,
            &cluster_dir,
            &params.picodata_path,
        );
        if let Err(e) = result {
            for process in &mut picodata_processes {
                process.kill().unwrap_or_else(|e| {
                    error!("failed to kill picodata instances: {e:#}");
                });
            }
            bail!("failed to enable plugins: {e}");
        }
    }

    info!(
        "Picodata cluster has started (launch time: {} sec, total instances: {})",
        start_cluster_run.elapsed().as_secs(),
        picodata_processes.len()
    );

    Ok(picodata_processes)
}

/// Spins up Picodata instances for all tiers defined in the provided topology.
///
/// This routine iterates over all configured tiers and ensures that the expected
/// number of instances (`replicasets * replication_factor`) are running for each tier.
///
/// # Returns
///
/// Returns a vector of [`PicodataInstance`] representing **only the instances
/// that were started during this invocation**.
///
fn start_instances_in_tiers(
    params: &Params,
    plugins_dir: Option<&PathBuf>,
) -> anyhow::Result<Vec<PicodataInstance>> {
    let cluster_dir = params.get_cluster_dir();
    let mut picodata_processes = vec![];

    for (tier_name, instance_ids) in params.topology.tier_instance_ids() {
        info!("Starting instances in tier '{tier_name}' ...");
        for instance_id in instance_ids {
            let data_dir_name = PicodataInstance::make_data_dir_name(instance_id);

            if get_active_socket_path(&cluster_dir, &data_dir_name).is_some() {
                log_instance_skipped(data_dir_name);
                continue;
            }

            let pico_instance =
                PicodataInstance::spawn(instance_id, plugins_dir, tier_name, params)?;
            picodata_processes.push(pico_instance);
        }
    }

    // Every instance is started before any is waited for.
    for pico_instance in &mut picodata_processes {
        pico_instance.wait_online(&params.picodata_path, params.wait_instance_online_timeout)?;
        log_instance_started(pico_instance.name());
    }

    Ok(picodata_processes)
}

fn prepare_directory_with_plugins(params: &mut Params) -> anyhow::Result<Option<PathBuf>> {
    if is_plugin_dir(&params.plugin_path) {
        let plugins_dir = params.get_plugins_dir();
        let build_profile = params.get_build_profile();

        if !params.no_build {
            cargo_build(build_profile, &params.target_dir, &params.plugin_path)?;
        }

        prepare_external_plugins(params, &plugins_dir)?;
        params.topology.find_plugin_versions(&plugins_dir)?;
        return Ok(Some(plugins_dir));
    }

    if params.topology.has_external_plugins() {
        // Нет родительского плагина, но есть внешние плагины.
        // Готовим их в служебной директории кластера и используем её как --share-dir
        let plugins_dir = params.get_cluster_dir().join("plugins");

        fs::create_dir_all(&plugins_dir).with_context(|| {
            format!(
                "failed to create directory for external plugins at {}",
                plugins_dir.display()
            )
        })?;

        prepare_external_plugins(params, &plugins_dir)?;
        params.topology.find_plugin_versions(&plugins_dir)?;
        return Ok(Some(plugins_dir));
    }

    if !params.topology.plugins.is_empty() {
        bail!(
            "failed to prepare plugins: plugin directory is unknown.\n\
            If you use external plugins, ensure they are prepared or run from a pike plugin project"
        )
    }

    Ok(None)
}

pub fn cluster(mut params: Params) -> Result<Vec<PicodataInstance>> {
    let plugins_dir = prepare_directory_with_plugins(&mut params)?;

    if params.instance_name.is_some() {
        info!("Starting single cluster instance");
        return run_single_instance(&params, plugins_dir.as_ref());
    }

    if let Some(sock_path) = find_active_socket_path(&params.get_cluster_dir())? {
        info!("Cluster is running (connected via {})", sock_path.display());
        // Reviving terminated instances and exit.
        return start_instances_in_tiers(&params, plugins_dir.as_ref());
    }

    run_cluster(&params, plugins_dir.as_ref())
}

fn print_webui_url(pico_instances: &[PicodataInstance]) {
    let Some(first) = pico_instances.first() else {
        return;
    };

    // Prefer the raft leader's HTTP port
    // Fall back to the first instance if the leader is unknown for any reason
    // e.g. election still in progress or the health query fails.
    let leader_name = get_health_status(first)
        .ok()
        .map(|s| s.raft.leader_name)
        .unwrap_or_default();
    // Find the leader instance by name; an empty name means no leader elected yet.
    let leader_instance = pico_instances
        .iter()
        .find(|i| !leader_name.is_empty() && i.properties().instance_name == leader_name);
    let addr = leader_instance.unwrap_or(first).http_addr();

    let url = logger::bold(&format!("http://{addr}"));
    println!("\nCluster is running. To open Web UI, visit:\n  {url}\n");
}

pub fn cmd(params: Params) -> Result<()> {
    let is_daemon_mode = params.daemon;
    let mut pico_instances = cluster(params)?;

    print_webui_url(&pico_instances);

    if is_daemon_mode {
        return Ok(());
    }

    // Set Ctrl+C handler. Upon receiving Ctrl+C signal
    // All instances would be killed, then joined and
    // destructors will be called
    let picodata_pids: Vec<u32> = pico_instances.iter().map(|p| p.child.id()).collect();
    ctrlc::set_handler(move || {
        info!("received Ctrl+C. Shutting down ...");

        for &pid in &picodata_pids {
            let _ = kill(Pid::from_raw(pid.cast_signed()), Signal::SIGKILL);
        }
    })
    .context("failed to set Ctrl+c handler")?;

    // Wait for all instances to stop
    for instance in &mut pico_instances {
        instance.join();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::lib::LIB_EXT;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::cell::RefCell;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tar::Builder;

    // router is declared after storage, but the tiers are ordered by name;
    // every tier gets replicasets * replication_factor numbers and the
    // counter is shared: router -> i1, i2; storage -> i3, i4
    fn two_tier_topology() -> Topology {
        Topology {
            tiers: BTreeMap::from([
                (
                    "storage".to_string(),
                    Tier {
                        replicasets: 1,
                        replication_factor: 2,
                    },
                ),
                (
                    "router".to_string(),
                    Tier {
                        replicasets: 2,
                        replication_factor: 1,
                    },
                ),
            ]),
            ..Default::default()
        }
    }

    #[test]
    fn tier_instance_ids_number_tiers_alphabetically_with_shared_counter() {
        assert_eq!(
            two_tier_topology().tier_instance_ids(),
            vec![("router", 1..=2), ("storage", 3..=4)]
        );
    }

    #[test]
    fn tier_of_instance_maps_ids_to_tiers() {
        let topology = two_tier_topology();

        assert_eq!(topology.tier_of_instance(1), Some("router"));
        assert_eq!(topology.tier_of_instance(4), Some("storage"));
        // ids beyond the instances of the topology have no tier
        assert_eq!(topology.tier_of_instance(0), None);
        assert_eq!(topology.tier_of_instance(5), None);
    }

    #[test]
    fn find_plugin_versions_picks_newest_version() {
        let plugins_dir = tmp_dir("plugin-versions");
        for version in ["1.0.0", "1.0.9", "1.0.10-rc.1", "1.0.10"] {
            fs::create_dir_all(plugins_dir.join("radix").join(version)).unwrap();
        }

        let mut topology = Topology::default();
        topology
            .plugins
            .insert("radix".to_string(), Plugin::default());

        topology.find_plugin_versions(&plugins_dir).unwrap();

        assert_eq!(
            topology.plugins["radix"].version,
            Some("1.0.10".to_string())
        );

        fs::remove_dir_all(&plugins_dir).unwrap();
    }

    #[test]
    fn version_cmp_orders_dotted_numbers() {
        assert_eq!(version_cmp("1.0.9", "1.0.10"), Ordering::Less);
        assert_eq!(version_cmp("1.0.10", "1.0.9"), Ordering::Greater);
        assert_eq!(version_cmp("1.0.10", "1.0.10"), Ordering::Equal);
        // a bare number outranks the same number with a suffix
        assert_eq!(version_cmp("1.0.10", "1.0.10-rc.1"), Ordering::Greater);
        assert_eq!(version_cmp("1.0.10-rc.1", "1.0.9"), Ordering::Greater);
        // names without numeric components keep the lexicographic order
        assert_eq!(version_cmp("nightly", "1.0.10"), Ordering::Greater);
    }

    fn tmp_dir(prefix: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut dir = std::env::temp_dir();
        dir.push(format!("pike-run-ut-{prefix}-{ts}"));
        dir
    }

    fn capture_runner(
        captured: &RefCell<Vec<String>>,
    ) -> impl Fn(&Path, &Path, &str) -> Result<String> + '_ {
        move |_: &Path, _: &Path, q: &str| -> Result<String> {
            captured.borrow_mut().push(q.to_string());
            Ok(String::new())
        }
    }

    #[test]
    fn web_auth_config_enables_with_reset() {
        let picodata = Path::new("picodata");
        let sock = Path::new("/tmp/admin.sock");
        let captured: RefCell<Vec<String>> = RefCell::new(vec![]);

        configure_web_auth(picodata, sock, true, capture_runner(&captured)).unwrap();

        let calls = captured.borrow();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].contains("ALTER SYSTEM RESET jwt_secret;"),
            "expected RESET query, got: {}",
            calls[0]
        );
    }

    #[test]
    fn web_auth_config_clears_secret_when_disabled() {
        let picodata = Path::new("picodata");
        let sock = Path::new("/tmp/admin.sock");
        let captured: RefCell<Vec<String>> = RefCell::new(vec![]);

        configure_web_auth(picodata, sock, false, capture_runner(&captured)).unwrap();

        let calls = captured.borrow();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].contains("ALTER SYSTEM SET jwt_secret = '';"),
            "expected query to clear secret, got: {}",
            calls[0]
        );
    }

    fn temp_dir_unique(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn merged_cluster_tier_config_ok_when_config_missing() {
        let plugin_dir = temp_dir_unique("pike_test_missing");
        // config_path relative to plugin_dir
        let config_path = PathBuf::from("picodata.yaml");

        let mut tiers = BTreeMap::new();
        tiers.insert(
            "t1".to_string(),
            Tier {
                replicasets: 1,
                replication_factor: 2,
            },
        );

        let json = get_merged_cluster_tier_config(&plugin_dir, &config_path, &tiers).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(v.get("t1").is_some());
        assert_eq!(
            v["t1"]["replication_factor"].as_i64().unwrap(),
            2,
            "replication_factor from topology must be applied"
        );
    }

    #[test]
    fn merged_cluster_tier_config_ok_when_config_empty() {
        let plugin_dir = temp_dir_unique("pike_test_empty");
        let config_path = PathBuf::from("picodata.yaml");
        let config_file = plugin_dir.join(&config_path);
        fs::write(&config_file, "").unwrap();

        let mut tiers = BTreeMap::new();
        tiers.insert(
            "t1".to_string(),
            Tier {
                replicasets: 1,
                replication_factor: 3,
            },
        );

        let json = get_merged_cluster_tier_config(&plugin_dir, &config_path, &tiers).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["t1"]["replication_factor"].as_i64().unwrap(), 3);
    }

    #[test]
    fn merged_cluster_tier_config_errors_on_invalid_yaml() {
        let plugin_dir = temp_dir_unique("pike_test_invalid");
        let config_path = PathBuf::from("picodata.yaml");
        let config_file = plugin_dir.join(&config_path);
        // invalid YAML
        fs::write(&config_file, "cluster: [\n - broken").unwrap();

        let mut tiers = BTreeMap::new();
        tiers.insert(
            "t1".to_string(),
            Tier {
                replicasets: 1,
                replication_factor: 1,
            },
        );

        let res = get_merged_cluster_tier_config(&plugin_dir, &config_path, &tiers);
        assert!(res.is_err(), "invalid YAML must return error");
    }

    #[test]
    fn merged_cluster_tier_config_preserves_valid_config_and_overrides_replication_factor() {
        let plugin_dir = temp_dir_unique("pike_test_valid");
        let config_path = PathBuf::from("picodata.yaml");
        let config_file = plugin_dir.join(&config_path);
        let yaml = r#"
        cluster:
          tier:
            t1: null
            t2:
              replication_factor: 99
              custom: "keep"
        "#;
        fs::write(&config_file, yaml).unwrap();

        let mut tiers = BTreeMap::new();
        tiers.insert(
            "t1".to_string(),
            Tier {
                replicasets: 1,
                replication_factor: 5,
            },
        );
        tiers.insert(
            "t2".to_string(),
            Tier {
                replicasets: 1,
                replication_factor: 7,
            },
        );

        let json = get_merged_cluster_tier_config(&plugin_dir, &config_path, &tiers).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        // t1 must become a map with replication_factor
        assert_eq!(v["t1"]["replication_factor"].as_i64().unwrap(), 5);

        // t2 must override replication_factor but keep custom key
        assert_eq!(v["t2"]["replication_factor"].as_i64().unwrap(), 7);
        assert_eq!(v["t2"]["custom"].as_str().unwrap(), "keep");
    }

    #[test]
    fn merged_cluster_tier_config_errors_on_non_mapping_root() {
        let plugin_dir = temp_dir_unique("pike_test_non_mapping_root");
        let config_path = PathBuf::from("picodata.yaml");
        let config_file = plugin_dir.join(&config_path);

        fs::write(&config_file, "- a\n- b\n- c\n").unwrap();

        let mut tiers = BTreeMap::new();
        tiers.insert(
            "t1".to_string(),
            Tier {
                replicasets: 1,
                replication_factor: 1,
            },
        );

        let err = get_merged_cluster_tier_config(&plugin_dir, &config_path, &tiers).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("expected YAML mapping"),
            "expected error about non-mapping root, got: {msg}"
        );
    }

    #[test]
    fn enable_plugins_fails_on_missing_version() {
        let topology = Topology {
            tiers: BTreeMap::new(),
            plugins: {
                let mut m = BTreeMap::new();
                m.insert(
                    "p".to_string(),
                    Plugin {
                        migration_context: vec![],
                        services: BTreeMap::new(),
                        version: None,
                        path: None,
                        config: None,
                    },
                );
                m
            },
            enviroment: BTreeMap::new(),
            pre_install_sql: vec![],
            post_install_sql: vec![],
        };
        let cluster_dir = temp_dir_unique("pike_test_cluster");
        let picodata_path = Path::new("picodata");
        let err =
            enable_plugins(&topology, &BTreeMap::new(), &cluster_dir, picodata_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("plugin version is missing"),
            "Expected explicit error on missing version, got: {msg}"
        );
    }

    const TEST_PLUGIN_NAME: &str = "p";

    fn plugin_with_service(name: &str, config: Option<PathBuf>) -> Params {
        let plugin = Plugin {
            services: BTreeMap::from([(name.to_string(), Service::default())]),
            version: Some("1.0.0".to_string()),
            config,
            ..Default::default()
        };
        ParamsBuilder::default()
            .topology(Topology {
                plugins: BTreeMap::from([(TEST_PLUGIN_NAME.to_string(), plugin)]),
                ..Default::default()
            })
            .build()
            .unwrap()
    }

    #[test]
    fn plugin_install_queries_between_migrate_and_enable() {
        let params = plugin_with_service("svc", None);
        let configs = BTreeMap::from([(
            TEST_PLUGIN_NAME.to_string(),
            ConfigMap::from([(
                "svc".to_string(),
                HashMap::from([("k".to_string(), Value::from("v"))]),
            )]),
        )]);
        let q = plugin_install_queries(&params.topology, &configs).unwrap();
        assert_eq!(q.len(), 4, "{q:?}");
        assert!(q[0].starts_with("CREATE PLUGIN"));
        assert!(q[1].contains("MIGRATE TO"));
        assert!(q[2].contains(r#"SET "svc"."k"="#));
        assert!(q[3].ends_with("ENABLE;"));
        // without configs there is no `SET` command
        let q = plugin_install_queries(&params.topology, &BTreeMap::new()).unwrap();
        assert_eq!(q.len(), 3, "{q:?}");
        assert!(q[0].starts_with("CREATE PLUGIN"));
        assert!(q[1].contains("MIGRATE TO"));
        assert!(q[2].ends_with("ENABLE;"));
    }

    #[test]
    fn resolve_config_unknown_service() {
        let unknown_service = "unknown_service";
        let dir = temp_dir_unique("pike_test_cfg_unknown_service");
        let yaml = dir.join("c.yaml");
        fs::write(&yaml, format!("{unknown_service}:\n  k: v\n")).unwrap();
        let params = plugin_with_service("svc", Some(yaml));
        let msg = format!("{:#}", resolve_plugin_configs(&params).unwrap_err());
        assert!(
            msg.contains(&format!("service '{unknown_service}' that is not declared")),
            "{msg}"
        );
    }

    #[test]
    fn resolve_config_reads_valid_file() {
        let dir = temp_dir_unique("pike_test_cfg_valid");
        let yaml = dir.join("c.yaml");
        fs::write(&yaml, "svc:\n  k: v\n").unwrap();
        let params = plugin_with_service("svc", Some(yaml));
        assert!(
            resolve_plugin_configs(&params).unwrap()[TEST_PLUGIN_NAME]["svc"].contains_key("k")
        );
    }

    #[test]
    fn resolve_config_nonexistent_file() {
        let dir = temp_dir_unique("pike_test_cfg_missing");
        let params = plugin_with_service("svc", Some(dir.join("nonexistent.yaml")));
        let msg = format!("{:#}", resolve_plugin_configs(&params).unwrap_err());
        assert!(msg.contains("failed to read config file"), "{msg}");
    }

    #[test]
    fn resolve_config_invalid_yaml() {
        let dir = temp_dir_unique("pike_test_cfg_invalid");
        let yaml = dir.join("invalid.yaml");
        fs::write(&yaml, "not: [valid").unwrap();
        let params = plugin_with_service("svc", Some(yaml));
        let msg = format!("{:#}", resolve_plugin_configs(&params).unwrap_err());
        assert!(msg.contains("failed to parse config file"), "{msg}");
    }

    #[test]
    fn resolve_config_for_unknown_plugin() {
        let unknown_plugin = "unknown_plugin";
        let mut params = plugin_with_service("svc", None);
        params
            .plugin_configs
            .insert(unknown_plugin.into(), ConfigSource::Map(ConfigMap::new()));
        let msg = format!("{:#}", resolve_plugin_configs(&params).unwrap_err());
        assert!(
            msg.contains(&format!(
                "plugin '{unknown_plugin}', which is not declared in the topology"
            )),
            "{msg}"
        );
    }

    #[test]
    fn builder_replace_topology_config() {
        let mut params = plugin_with_service("svc", Some(PathBuf::from("/does/not/exist.yaml")));
        params.plugin_configs.insert(
            TEST_PLUGIN_NAME.into(),
            ConfigSource::Map(ConfigMap::from([("svc".to_string(), HashMap::new())])),
        );
        assert!(resolve_plugin_configs(&params)
            .unwrap()
            .contains_key(TEST_PLUGIN_NAME));
    }

    #[test]
    fn builder_vshard_wait_timeouts_have_defaults() {
        let params = ParamsBuilder::default()
            .topology(Topology::default())
            .build()
            .unwrap();
        assert_eq!(
            params.wait_vshard_discovery_timeout,
            DEFAULT_VSHARD_DISCOVERY_TIMEOUT
        );
        assert_eq!(params.wait_vshard_idle_timeout, DEFAULT_VSHARD_IDLE_TIMEOUT);
    }

    #[test]
    fn builder_sets_vshard_idle_timeout() {
        let params = ParamsBuilder::default()
            .topology(Topology::default())
            .wait_vshard_idle_timeout(Timeout::from_secs(30))
            .build()
            .unwrap();
        assert_eq!(params.wait_vshard_idle_timeout, Timeout::from_secs(30));
    }

    #[test]
    fn parse_toml_plugin_config_paths() {
        let dir = temp_dir_unique("pike_test_external");
        let file = dir.join("topology.toml");
        fs::write(
            &file,
            r#"
            [tier.default]
            replicasets = 1
            replication_factor = 1

            [plugin.external_plugin]
            path = "/x"
            config = "c.yaml"

            [plugin.plugin_with_config_key]
            config = "c.yaml"

            [plugin.plugin_without_config_key]
            "#,
        )
        .unwrap();
        let t = Topology::parse_toml(&file).unwrap();
        assert_eq!(
            t.plugins["external_plugin"].config,
            Some(dir.join("c.yaml"))
        );
        assert_eq!(
            t.plugins["plugin_with_config_key"].config,
            Some(PathBuf::from("c.yaml"))
        );
        assert_eq!(t.plugins["plugin_without_config_key"].config, None);
    }

    /// A plugin has one config source, so the later builder call for the same plugin
    /// replaces the earlier one
    #[test]
    fn params_builder_plugin_config_last_call_for_same_plugin_wins() {
        let params = ParamsBuilder::default()
            .topology(Topology::default())
            .add_plugin_config("a", PathBuf::from("c.yaml"))
            .add_plugin_config("b", PathBuf::from("c.yaml"))
            .add_plugin_config("a", ConfigMap::new())
            .build()
            .unwrap();
        assert!(matches!(params.plugin_configs["a"], ConfigSource::Map(_)));
        assert!(matches!(params.plugin_configs["b"], ConfigSource::Path(_)));

        let params = ParamsBuilder::default()
            .topology(Topology::default())
            .add_plugin_config("a", ConfigMap::new())
            .add_plugin_config("a", PathBuf::from("c.yaml"))
            .build()
            .unwrap();
        assert!(matches!(params.plugin_configs["a"], ConfigSource::Path(_)));
    }

    #[test]
    fn resolve_config_service_without_tiers_is_declared() {
        // `plugin_with_service` declares the service with no tiers.
        let mut params = plugin_with_service("svc", None);
        params.plugin_configs.insert(
            TEST_PLUGIN_NAME.into(),
            ConfigSource::Map(ConfigMap::from([("svc".to_string(), HashMap::new())])),
        );
        assert!(resolve_plugin_configs(&params).is_ok());
    }

    /// Creates an empty temp dir and uses it as `plugin_path`.
    /// Returns the params, their plugin and the dir, so a test can put files there.
    fn path_rules_fixture(prefix: &str) -> (Params, Plugin, PathBuf) {
        let root = temp_dir_unique(prefix);
        let mut params = plugin_with_service("svc", None);
        params.plugin_path = root.clone();
        let plugin = params.topology.plugins[TEST_PLUGIN_NAME].clone();
        (params, plugin, root)
    }

    #[test]
    fn resolve_config_path_absolute() {
        let (params, plugin, _) = path_rules_fixture("pike_test_path_abs");
        let abs = Path::new("/abs/c.yaml");
        assert_eq!(
            resolve_config_path(&params, TEST_PLUGIN_NAME, &plugin, abs).unwrap(),
            abs
        );
    }

    #[test]
    fn resolve_config_path_workspace_member_by_package_name() {
        let (params, plugin, root) = path_rules_fixture("pike_test_path_ws");
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"dir-x\"]\n",
        )
        .unwrap();
        let member = root.join("dir-x");
        fs::create_dir_all(&member).unwrap();
        fs::write(member.join(MANIFEST_TEMPLATE_NAME), "").unwrap();
        fs::write(
            member.join("Cargo.toml"),
            format!("[package]\nname = \"{TEST_PLUGIN_NAME}\"\nversion = \"0.1.0\"\n"),
        )
        .unwrap();
        assert_eq!(
            resolve_config_path(&params, TEST_PLUGIN_NAME, &plugin, Path::new("c.yaml")).unwrap(),
            member.join("c.yaml")
        );
        let err = resolve_config_path(&params, "other", &plugin, Path::new("c.yaml")).unwrap_err();
        assert!(format!("{err:#}").contains("no workspace member with package name 'other'"));
    }

    #[test]
    fn resolve_config_path_single_crate_is_relative_to_plugin_path() {
        let (params, plugin, root) = path_rules_fixture("pike_test_path_crate");
        fs::write(root.join(MANIFEST_TEMPLATE_NAME), "").unwrap();
        assert_eq!(
            resolve_config_path(&params, TEST_PLUGIN_NAME, &plugin, Path::new("c.yaml")).unwrap(),
            root.join("c.yaml")
        );
    }

    #[test]
    fn resolve_config_path_external_in_code_uses_plugin_path() {
        let (params, mut plugin, root) = path_rules_fixture("pike_test_path_ext");
        plugin.path = Some(PathBuf::from("/ext"));
        // An external plugin in a topology built in code has no `topology.toml`
        // so a relative path must be resolved against `plugin_path`
        assert_eq!(
            resolve_config_path(&params, TEST_PLUGIN_NAME, &plugin, Path::new("c.yaml")).unwrap(),
            root.join("c.yaml")
        );
    }

    #[test]
    fn merged_cluster_tier_config_errors_on_null_root() {
        let plugin_dir = temp_dir_unique("pike_test_null_root");
        let config_path = PathBuf::from("picodata.yaml");
        let config_file = plugin_dir.join(&config_path);

        fs::write(&config_file, "null").unwrap();

        let mut tiers = BTreeMap::new();
        tiers.insert(
            "t1".to_string(),
            Tier {
                replicasets: 1,
                replication_factor: 1,
            },
        );

        let err = get_merged_cluster_tier_config(&plugin_dir, &config_path, &tiers).unwrap_err();
        assert!(
            format!("{err:#}").contains("expected YAML mapping"),
            "expected error about null root, got: {err}"
        );
    }

    #[test]
    fn external_plugin_absolute_path_supported() {
        // Create a shipping directory structure: plugin_name/version/manifest.yaml
        let base = tmp_dir("abs");
        let plugin_name = "abs_plugin";
        let version = "0.1.0";
        let shipping_root = base.join(plugin_name).join(version);
        fs::create_dir_all(&shipping_root).unwrap();
        fs::write(shipping_root.join("manifest.yaml"), "name: abs_plugin\n").unwrap();

        let kind = get_external_plugin_path_kind(&base.join(plugin_name)).unwrap();
        assert_eq!(kind, PluginPathKind::ShippingDirectory);
    }

    #[test]
    fn materialize_external_plugin_shipping_directory() {
        let base = tmp_dir("mat_dir");
        let src = base.join("test_plugin");
        let dst = base.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        fs::write(src.join("manifest.yaml"), "name: test\n").unwrap();

        let topology = Topology::default();
        let params = ParamsBuilder::default().topology(topology).build().unwrap();

        materialize_external_plugin(
            "test_plugin",
            PluginPathKind::ShippingDirectory,
            &src,
            &params,
            &dst,
        )
        .unwrap();

        assert!(dst.join("test_plugin/manifest.yaml").exists());
    }

    #[test]
    fn materialize_external_plugin_shipping_archive() {
        let base = tmp_dir("mat_arc");
        fs::create_dir_all(&base).unwrap();
        let archive_path = base.join("plugin.tar.gz");
        let dst = base.join("dst");
        fs::create_dir_all(&dst).unwrap();

        // Create dummy tar.gz
        {
            let file = File::create(&archive_path).unwrap();
            let enc = GzEncoder::new(file, Compression::default());
            let mut tar = Builder::new(enc);

            // Create required structure for is_plugin_archive
            // plugin_name / plugin_version / [manifest.yaml | lib...]
            let header_path_manifest = Path::new("test_plugin/0.1.0/manifest.yaml");
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_cksum();
            tar.append_data(&mut header, header_path_manifest, &mut "".as_bytes())
                .unwrap();

            let lib_name = format!("test_plugin/0.1.0/libtest.{LIB_EXT}");
            let header_path_lib = Path::new(&lib_name);
            let mut header_lib = tar::Header::new_gnu();
            header_lib.set_size(0);
            header_lib.set_cksum();
            tar.append_data(&mut header_lib, header_path_lib, &mut "".as_bytes())
                .unwrap();

            tar.finish().unwrap();
        }

        let topology = Topology::default();
        let params = ParamsBuilder::default().topology(topology).build().unwrap();

        materialize_external_plugin(
            "test_plugin",
            PluginPathKind::ShippingArchive,
            &archive_path,
            &params,
            &dst,
        )
        .unwrap();

        let unpacked_manifest = dst.join("test_plugin/0.1.0/manifest.yaml");
        assert!(
            unpacked_manifest.exists(),
            "manifest should be unpacked at {}",
            unpacked_manifest.display()
        );
    }

    #[test]
    fn materialize_external_plugin_crate_no_build() {
        let base = tmp_dir("mat_crate");
        let plugin_path = base.join("my_plugin");
        // emulate build artifact: target/debug/my_plugin/manifest.yaml
        let artifact_path = plugin_path.join("target/debug/my_plugin");
        fs::create_dir_all(&artifact_path).unwrap();
        fs::write(artifact_path.join("manifest.yaml"), "artifact").unwrap();

        let dst = base.join("dst");
        fs::create_dir_all(&dst).unwrap();

        let topology = Topology::default();
        let params = ParamsBuilder::default()
            .topology(topology)
            .no_build(true)
            .target_dir(PathBuf::from("target"))
            .build()
            .unwrap();

        materialize_external_plugin(
            "my_plugin",
            PluginPathKind::CrateOrWorkspaceDirectory,
            &plugin_path,
            &params,
            &dst,
        )
        .unwrap();

        assert!(dst.join("my_plugin/manifest.yaml").exists());
    }
    #[test]
    fn test_topology_deserialization_with_pre_install_sql() {
        let toml_str = r#"
        pre_install_sql = [
            'CREATE TABLE "t" ("id" INT PRIMARY KEY);',
            "ALTER SYSTEM SET param = 'value';",
            '''
            ALTER SYSTEM SET multiline = 'test';
            '''
        ]
        [tier.default]
        replicasets = 1
        replication_factor = 1
        "#;
        let topology: Topology = toml::from_str(toml_str).unwrap();
        assert_eq!(topology.pre_install_sql.len(), 3);
        assert_eq!(
            topology.pre_install_sql[0].trim(),
            "CREATE TABLE \"t\" (\"id\" INT PRIMARY KEY);"
        );
        assert_eq!(
            topology.pre_install_sql[1].trim(),
            "ALTER SYSTEM SET param = 'value';"
        );
        assert_eq!(
            topology.pre_install_sql[2].trim(),
            "ALTER SYSTEM SET multiline = 'test';"
        );
    }

    #[test]
    fn test_topology_deserialization_with_post_install_sql() {
        let toml_str = r#"
        post_install_sql = [
            'INSERT INTO "t" VALUES (1);',
            "INSERT INTO \"t\" VALUES (2);",
            '''
            INSERT INTO "t" VALUES (3);
            '''
        ]
        [tier.default]
        replicasets = 1
        replication_factor = 1
        "#;
        let topology: Topology = toml::from_str(toml_str).unwrap();
        assert_eq!(topology.post_install_sql.len(), 3);
        assert_eq!(
            topology.post_install_sql[0].trim(),
            "INSERT INTO \"t\" VALUES (1);"
        );
        assert_eq!(
            topology.post_install_sql[1].trim(),
            "INSERT INTO \"t\" VALUES (2);"
        );
        assert_eq!(
            topology.post_install_sql[2].trim(),
            "INSERT INTO \"t\" VALUES (3);"
        );
    }
}

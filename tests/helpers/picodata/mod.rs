//! Helpers for interacting with Picodata instances in integration tests.

mod instance;

pub use instance::{
    instance_name, is_instance_running, wait_instance_offline, wait_instance_stopped,
};

use super::{CLUSTER_DIR, DATA_DIR};

use log::info;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const ADMIN_START_TIMEOUT: Duration = Duration::from_secs(60);

/// Start `picodata admin` for the first instance, retrying failed spawns.
pub fn await_picodata_admin(timeout: Duration, cluster_dir: &Path) -> io::Result<Child> {
    let start_time = Instant::now();

    loop {
        assert!(
            start_time.elapsed() < timeout,
            "timed out starting picodata admin"
        );

        let picodata_admin = Command::new("picodata")
            .arg("admin")
            .arg(cluster_dir.join("i1/admin.sock"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();

        match picodata_admin {
            Ok(process) => {
                info!("started picodata admin.");
                return Ok(process);
            }
            Err(_) => {
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Send a complete request to the admin console and drain both output pipes.
fn run_admin(cluster_dir: &Path, input: &str) -> io::Result<Output> {
    let mut admin = await_picodata_admin(ADMIN_START_TIMEOUT, cluster_dir)?;
    let stdin = admin.stdin.as_mut().expect("missing picodata admin stdin");
    stdin.write_all(input.as_bytes())?;

    // wait_with_output closes stdin so the console sees EOF after the request.
    admin.wait_with_output()
}

/// Read all rows of a table from the first instance.
pub fn get_picodata_table(cluster_dir: &Path, table_name: &str) -> String {
    let query = format!("SELECT * FROM {table_name};");
    get_picodata_query_output(cluster_dir, &query)
}

/// Return the console output without the trailing line break.
pub fn get_picodata_query_output(cluster_dir: &Path, query: &str) -> String {
    let Output {
        status: _,
        stdout,
        stderr,
    } = run_admin(cluster_dir, query).unwrap();

    let error = String::from_utf8(stderr).unwrap();
    assert!(error.is_empty(), "Error in picodata: {error}");

    let output = String::from_utf8(stdout).unwrap();
    output.lines().collect::<Vec<_>>().join("\n")
}

/// Execute Lua on i1 and check that the entire chunk ran.
pub fn run_lua_on_i1(lua: &str) {
    const DONE: &str = "lua chunk is done";

    let input = format!("\\lua\n{lua} return '{DONE}'\n");
    let Output {
        status: _,
        stdout,
        stderr: _,
    } = run_admin(Path::new(CLUSTER_DIR), &input).unwrap();

    let output = String::from_utf8(stdout).unwrap();
    assert!(output.contains(DONE), "failed to run Lua on i1: {output}");
}

/// Wait until the plugin is enabled and all expected instances are online.
pub(super) fn wait_for_cluster_ready(
    cluster_dir: &Path,
    total_instances: i32,
    timeout: Duration,
) -> io::Result<()> {
    let queries = concat!(
        "SELECT enabled FROM _pico_plugin;",
        "SELECT current_state FROM _pico_instance;",
    );
    let expected = usize::try_from(total_instances).expect("negative instance count");
    let start = Instant::now();

    loop {
        assert!(start.elapsed() < timeout, "cluster setup timed out");

        let Output {
            status: _,
            stdout,
            stderr: _,
        } = run_admin(cluster_dir, queries)?;

        let output = String::from_utf8(stdout).unwrap();
        let online = output
            .lines()
            .filter(|line| line.contains("Online"))
            .count();

        if output.contains("true") && online == expected {
            return Ok(());
        }

        thread::sleep(Duration::from_secs(5));
    }
}

pub struct ClusterStateToCheck<'a> {
    pub pico_instance: &'a str,
    pub pico_plugin: &'a str,
}

/// Retry a panicking state check until it returns a verdict or the timeout expires.
pub fn wait_cluster_start_completed<P, CheckFn>(plugin_path: P, state_check_fn: CheckFn) -> bool
where
    P: AsRef<Path>,
    for<'a> CheckFn: Fn(ClusterStateToCheck<'a>) -> bool,
{
    let cluster_dir = plugin_path.as_ref().join(DATA_DIR).join("cluster");
    let start = Instant::now();

    while start.elapsed() < Duration::from_secs(60) {
        let pico_instance = get_picodata_table(&cluster_dir, "_pico_instance");
        let pico_plugin = get_picodata_table(&cluster_dir, "_pico_plugin");

        let current_state = ClusterStateToCheck {
            pico_instance: &pico_instance,
            pico_plugin: &pico_plugin,
        };

        let check_fn = std::panic::AssertUnwindSafe(|| state_check_fn(current_state));
        if let Ok(value) = std::panic::catch_unwind(check_fn) {
            return value;
        }
    }

    false
}

/// Sets the bucket count of the `default` tier in `picodata.yaml` of the plugin
/// created from the template.
pub fn set_default_tier_bucket_count(plugin_path: &Path, bucket_count: u32) {
    let config_path = plugin_path.join("picodata.yaml");
    let config = fs::read_to_string(&config_path).unwrap();
    let tier = "  tier:\n    default:\n";

    assert!(
        config.contains(tier),
        "no default tier in {}:\n{config}",
        config_path.display()
    );

    let updated = config.replace(tier, &format!("{tier}      bucket_count: {bucket_count}\n"));
    fs::write(config_path, updated).unwrap();
}

pub fn current_master(replicaset: &str) -> String {
    let query =
        format!("SELECT current_master_name FROM _pico_replicaset WHERE name = '{replicaset}';");
    let output = get_picodata_query_output(Path::new(CLUSTER_DIR), &query);

    output
        .lines()
        .map(|line| line.trim().trim_matches('|').trim())
        .find(|cell| cell.starts_with(replicaset))
        .unwrap_or_else(|| panic!("master for '{replicaset}' not found in:\n{output}"))
        .to_string()
}

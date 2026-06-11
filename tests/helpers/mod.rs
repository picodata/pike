#![allow(unused)]

use constcat::concat;
use flate2::bufread::GzDecoder;
use log::info;
use regex::Regex;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Component, PathBuf};
use std::thread;
use std::{
    fs::{self},
    io::ErrorKind,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tar::Archive;
use toml_edit::{DocumentMut, Item};

use pike::cluster::{PicodataInstance, RunParamsBuilder, StopParamsBuilder, Topology};

pub const TESTS_DIR: &str = "./tests/tmp/";
pub const PLUGIN_NAME: &str = "test-plugin";
pub const PLUGIN_DIR: &str = concat!(TESTS_DIR, PLUGIN_NAME);
pub const DATA_DIR: &str = "./tmp/pike";
pub const CLUSTER_DIR: &str = concat!(PLUGIN_DIR, "/", DATA_DIR, "/cluster");
pub const SHARED_TARGET_NAME: &str = "shared_target";
pub const SHARED_TARGET_PATH: &str = concat!(TESTS_DIR, SHARED_TARGET_NAME);
const INSTANCE_STOP_TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub const LIB_EXT: &str = "so";

#[cfg(target_os = "macos")]
pub const LIB_EXT: &str = "dylib";

pub enum BuildType {
    Release,
    Debug,
}

#[derive(Default)]
#[allow(clippy::struct_field_names)]
pub struct CmdArguments {
    pub run_args: Vec<String>,
    pub build_args: Vec<String>,
    pub plugin_args: Vec<String>,
}

pub fn default_run_params(plugin_path: impl Into<PathBuf>, topology: Topology) -> RunParamsBuilder {
    let mut builder = RunParamsBuilder::default();
    builder
        .plugin_path(plugin_path.into())
        .topology(topology)
        .daemon(true);
    builder
}

/// Stops the cluster on scope exit, including when a test panics.
#[derive(Debug)]
#[must_use = "dropping the guard stops the cluster"]
pub struct Cluster {
    instances: Vec<PicodataInstance>,
    /// Path to the plugin project whose cluster this guard owns.
    plugin_path: PathBuf,
    /// Data directory (relative to `plugin_path`) that holds `cluster/`.
    data_dir: PathBuf,
    /// Foreground `cargo-pike run` process to reap, when the cluster was started
    /// through a subprocess (see [`run_cluster`]). `None` for clusters started
    /// in-process via `pike::cluster::run`.
    run_handler: Option<Child>,
}

impl std::ops::Deref for Cluster {
    type Target = [PicodataInstance];

    fn deref(&self) -> &Self::Target {
        &self.instances
    }
}

impl Cluster {
    /// Own cleanup before starting any instances, including on a failed launch.
    pub fn run(builder: &RunParamsBuilder) -> anyhow::Result<Self> {
        let params = builder.build()?;
        let mut cluster = Self::new(params.get_plugin_path(), params.get_data_dir());
        cluster.instances = pike::cluster::run(params)?;
        Ok(cluster)
    }

    fn new(plugin_path: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        Cluster {
            instances: Vec::new(),
            plugin_path: plugin_path.into(),
            data_dir: data_dir.into(),
            run_handler: None,
        }
    }

    fn set_run_handler(&mut self, handler: Child) {
        self.run_handler = Some(handler);
    }

    /// Stop the cluster without ever panicking. Errors are logged instead of
    /// propagated, so this is safe to call from `Drop` during unwinding.
    ///
    /// Stopping is idempotent: instances without an active admin socket are
    /// skipped, so re-stopping an already stopped cluster is a no-op.
    fn stop_quietly(&self) {
        let params = match StopParamsBuilder::default()
            .plugin_path(self.plugin_path.clone())
            .data_dir(self.data_dir.clone())
            .build()
        {
            Ok(params) => params,
            Err(e) => {
                eprintln!("[cluster guard] failed to build stop params: {e:#}");
                return;
            }
        };

        // A cluster that never came up (missing data dir) or was already
        // stopped is a perfectly fine state to land in here — just log it.
        //
        // `pike::cluster::stop` is expected to only ever return errors, but it
        // still holds a couple of internal `unwrap`/`assert!`s. Run it inside
        // `catch_unwind` so that even a latent library panic cannot turn this
        // cleanup — which may execute while a test is already unwinding — into a
        // panic-in-panic process abort.
        let stop_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pike::cluster::stop(&params)
        }));
        match stop_outcome {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!(
                "[cluster guard] could not stop cluster at {}: {e:#}",
                self.plugin_path.display()
            ),
            Err(_) => eprintln!(
                "[cluster guard] stopping cluster at {} panicked; ignored during cleanup",
                self.plugin_path.display()
            ),
        }
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        // Stop the instances first: a foreground `cargo-pike run` exits on its
        // own once the picodata children we just killed are gone.
        self.stop_quietly();

        if let Some(mut run_handler) = self.run_handler.take() {
            // Never unwrap while (possibly) unwinding. `kill` is a safety net in
            // case the runner is still alive; both calls are allowed to fail.
            let _ = run_handler.kill();
            let _ = run_handler.wait();
        }
    }
}

/// Extract the `--data-dir` value from `pike run` arguments, defaulting to the
/// `./tmp/pike` directory that pike's CLI uses when the flag is absent (mirrors the
/// `default_value` of `pike run`/`pike stop`).
fn data_dir_from_args(run_args: &[String]) -> PathBuf {
    run_args
        .iter()
        .position(|arg| arg == "--data-dir")
        .and_then(|index| run_args.get(index + 1))
        .map_or_else(|| PathBuf::from(DATA_DIR), PathBuf::from)
}

pub struct TestPluginInitParams<A = String>
where
    A: AsRef<OsStr> + std::fmt::Debug,
{
    /// Plugin name for new plugin
    pub name: String,
    /// Additional args for pike new command
    pub init_args: Vec<A>,
    /// Plugin project path
    pub plugin_path: PathBuf,
    /// Shared target directory to use as a cache
    pub shared_target_path: PathBuf,
    /// Current directory to run pike in
    pub working_dir: PathBuf,
}

impl TestPluginInitParams {
    pub fn new(plugin_name: &str) -> Self {
        Self {
            name: plugin_name.to_string(),
            plugin_path: Path::new(TESTS_DIR).join(plugin_name),
            ..Default::default()
        }
    }

    pub fn new_workspace(plugin_name: &str) -> Self {
        Self {
            name: plugin_name.to_string(),
            plugin_path: Path::new(TESTS_DIR).join(plugin_name),
            init_args: vec!["--workspace".to_string()],
            ..Default::default()
        }
    }
}

impl<A> Default for TestPluginInitParams<A>
where
    A: AsRef<OsStr> + std::fmt::Debug,
{
    fn default() -> Self {
        Self {
            name: String::from(PLUGIN_NAME),
            init_args: vec![],
            plugin_path: PathBuf::from(PLUGIN_DIR),
            shared_target_path: PathBuf::from(SHARED_TARGET_PATH),
            working_dir: PathBuf::from(TESTS_DIR),
        }
    }
}

pub fn init_plugin(plugin_name: &str) {
    init_plugin_with_args(TestPluginInitParams::new(plugin_name));
}

pub fn init_plugin_workspace(plugin_name: &str) {
    init_plugin_with_args(TestPluginInitParams::new_workspace(plugin_name));
}

pub fn init_plugin_with_args<A>(init_params: TestPluginInitParams<A>)
where
    A: AsRef<OsStr> + std::fmt::Debug,
{
    // Delete plugin project directory, if it exists from previous runs
    cleanup_dir(&init_params.plugin_path);

    // Create new plugin and link target folder to shared target folder
    let default_args = vec!["plugin", "new", &init_params.name];
    let plugin_args = init_params.init_args.iter().map(A::as_ref);
    let args = default_args
        .into_iter()
        .map(str::as_ref)
        .chain(plugin_args)
        .collect::<Vec<_>>();
    exec_pike_in(args, init_params.working_dir);

    // Ensure that directory for plugin build artifacts does exist
    let shared_target_path = init_params.shared_target_path;
    if !shared_target_path.exists() {
        fs::create_dir(&shared_target_path).unwrap();
    }
    let shared_target_path = shared_target_path.canonicalize().unwrap();

    let normalized_package_name = init_params.name.replace('-', "_");
    let lib_name = format!("lib{normalized_package_name}.{LIB_EXT}");
    let lib_d_name = format!("lib{normalized_package_name}.d");
    let profile_dir_whitelist = vec![
        "build",
        "deps",
        "examples",
        "incremental",
        ".fingerprint",
        &lib_name,
        &lib_d_name,
    ];

    // Preserve build artefacts from previous run, delete other content
    clean_dir_with_exceptions(&shared_target_path, vec!["debug", "release"]);
    clean_dir_with_exceptions(&shared_target_path.join("debug"), &profile_dir_whitelist);
    clean_dir_with_exceptions(&shared_target_path.join("release"), &profile_dir_whitelist);

    // Link target dir to shared target dir
    let plugin_target_dir = init_params
        .plugin_path
        .canonicalize()
        .unwrap()
        .join("target");

    // Compute relative path for shared target directory
    let target_rel_symlink = compute_relative_symlink(&shared_target_path, &plugin_target_dir);
    dbg!(target_rel_symlink);

    symlink(shared_target_path, init_params.plugin_path.join("target")).unwrap();
}

pub fn clean_dir_with_exceptions<I, S>(path: &PathBuf, exceptions: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr> + std::fmt::Debug,
{
    if !path.exists() {
        return;
    }

    let exception_set: std::collections::HashSet<_> = exceptions
        .into_iter()
        .map(|s| s.as_ref().to_os_string())
        .collect();

    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let file_name = entry.file_name();

        if exception_set.contains(&file_name) {
            continue;
        }

        let entry_path = entry.path();
        if entry_path.is_dir() {
            fs::remove_dir_all(entry_path).unwrap();
        } else {
            fs::remove_file(entry_path).unwrap();
        }
    }
}

pub fn validate_symlink(symlink_path: &PathBuf) -> bool {
    if let Ok(metadata) = fs::symlink_metadata(symlink_path) {
        if metadata.file_type().is_symlink() {
            if let Ok(resolved_path) = fs::read_link(symlink_path) {
                return fs::metadata(resolved_path).is_ok();
            }
        }
    }

    false
}

/// Computes relative symlink to path `src_path`. `dst_path` is future symlink placement.
/// Both paths must be absolute.
pub fn compute_relative_symlink<SrcP, DstP>(src_path: SrcP, dst_path: DstP) -> PathBuf
where
    SrcP: AsRef<Path>,
    DstP: AsRef<Path>,
{
    let (src_path, dst_path) = (src_path.as_ref(), dst_path.as_ref());
    let common_prefix = src_path
        .components()
        .zip(dst_path.components())
        .map_while(|(a, b)| Option::from(a).filter(|a| a == &b))
        .collect::<PathBuf>();
    let shared_target_part = src_path.strip_prefix(&common_prefix).unwrap().components();
    dst_path
        .strip_prefix(&common_prefix)
        .unwrap()
        .components()
        .map(|_| PathBuf::from(".."))
        .collect::<PathBuf>()
        .join(shared_target_part)
}

pub fn assert_path_existance(path: &Path, must_be_symlink: bool) {
    assert!(path.exists());

    let is_symlink = path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink());

    if must_be_symlink {
        assert!(is_symlink);
    } else {
        assert!(!is_symlink);
    }
}

pub fn build_plugin(build_type: &BuildType, new_version: &str, plugin_path: &Path) {
    // Change plugin version
    let cargo_toml_path = plugin_path.join("Cargo.toml");
    let toml_content = fs::read_to_string(&cargo_toml_path).unwrap();

    let mut doc = toml_content
        .parse::<DocumentMut>()
        .expect("Failed to parse Cargo.toml");

    if let Some(Item::Table(package)) = doc.get_mut("package") {
        if let Some(version) = package.get_mut("version") {
            *version = toml_edit::value(new_version);
        }
    }
    fs::write(cargo_toml_path, doc.to_string()).unwrap();

    // Build according version
    let output = match build_type {
        BuildType::Debug => Command::new("cargo")
            .arg("build")
            .current_dir(plugin_path)
            .output()
            .unwrap(),
        BuildType::Release => Command::new("cargo")
            .arg("build")
            .arg("--release")
            .current_dir(plugin_path)
            .output()
            .unwrap(),
    };

    if !output.status.success() {
        io::stdout().write_all(&output.stdout).unwrap();
        io::stderr().write_all(&output.stderr).unwrap();

        assert!(output.status.code().unwrap() != 0);
    }
}

pub fn run_cluster(
    timeout: Duration,
    total_instances: i32,
    cmd_args: &CmdArguments,
) -> Result<Cluster, std::io::Error> {
    info!("cleaning artefacts from previous run");
    match fs::remove_file(Path::new(TESTS_DIR).join("instance.log")) {
        Ok(()) => info!("Clearing logs."),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            info!("instance.log not found, skipping cleanup");
        }
        Err(e) => panic!("failed to delete instance.log: {e}"),
    }

    // Data directory (relative to the plugin dir) the cluster will live in.
    let data_dir = data_dir_from_args(&cmd_args.run_args);

    // Acquire the RAII guard up-front: from here on, every early return or panic
    // stops the cluster and reaps the runner through `Cluster::drop`.
    let mut cluster_handle = Cluster::new(PLUGIN_DIR, &data_dir);

    // Create plugin from template
    init_plugin_with_args(TestPluginInitParams {
        name: "test-plugin".to_string(),
        init_args: cmd_args.plugin_args.iter().map(String::as_str).collect(),
        ..Default::default()
    });

    // Build the plugin
    Command::new("cargo")
        .arg("build")
        .args(&cmd_args.build_args)
        .current_dir(PLUGIN_DIR)
        .output()?;

    // Setup the cluster
    let root_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let run_handler = Command::new(format!("{root_dir}/target/debug/cargo-pike"))
        .arg("pike")
        .arg("run")
        .args(&cmd_args.run_args)
        .current_dir(PLUGIN_DIR)
        .spawn()
        .unwrap();
    cluster_handle.set_run_handler(run_handler);

    let start_time = Instant::now();

    // Run in the loop until we get info about successful plugin installation
    loop {
        // Check if cluster set up correctly
        let mut picodata_admin = await_picodata_admin(
            Duration::from_secs(60),
            &Path::new(PLUGIN_DIR).join(&data_dir).join("cluster"),
        )?;
        let stdout = picodata_admin
            .stdout
            .take()
            .expect("Failed to capture stdout");

        assert!(start_time.elapsed() < timeout, "cluster setup timeouted");

        let queries = vec![
            r"SELECT enabled FROM _pico_plugin;",
            r"SELECT current_state FROM _pico_instance;",
        ];

        // New scope to avoid infinite cycle while reading picodata stdout
        {
            let picodata_stdin = picodata_admin.stdin.as_mut().unwrap();
            for query in queries {
                picodata_stdin.write_all(query.as_bytes()).unwrap();
            }
            picodata_admin.wait().unwrap();
        }

        let mut plugin_ready = false;
        let mut online_instances_counter = 0;

        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let line = line.expect("failed to read picodata stdout");
            if line.contains("true") {
                plugin_ready = true;
            }
            if line.contains("Online") {
                online_instances_counter += 1;
            }
        }

        picodata_admin.kill().unwrap();

        if plugin_ready && online_instances_counter == total_instances {
            return Ok(cluster_handle);
        }

        thread::sleep(Duration::from_secs(5));
    }
}

pub struct ClusterStateToCheck<'a> {
    pub pico_instance: &'a str,
    pub pico_plugin: &'a str,
}

pub fn wait_cluster_start_completed<P, CheckFn>(plugin_path: P, state_check_fn: CheckFn) -> bool
where
    P: AsRef<Path>,
    for<'a> CheckFn: Fn(ClusterStateToCheck<'a>) -> bool,
{
    let cluster_dir = plugin_path.as_ref().join(DATA_DIR).join("cluster");
    let start = Instant::now();
    let mut cluster_started = false;
    while Instant::now().duration_since(start) < Duration::from_secs(60) {
        let pico_instance = get_picodata_table(&cluster_dir, "_pico_instance");
        let pico_plugin = get_picodata_table(&cluster_dir, "_pico_plugin");
        let current_state = ClusterStateToCheck {
            pico_instance: &pico_instance,
            pico_plugin: &pico_plugin,
        };
        let check_fn = std::panic::AssertUnwindSafe(|| state_check_fn(current_state));
        let check_result = std::panic::catch_unwind(check_fn);
        if let Ok(value) = check_result {
            cluster_started = value;
            break;
        }
    }
    cluster_started
}

pub fn get_picodata_table(cluster_dir: &Path, table_name: &str) -> String {
    get_picodata_query_output(cluster_dir, &format!(r"SELECT * FROM {table_name};"))
}

pub fn get_picodata_query_output(cluster_dir: &Path, query: &str) -> String {
    let mut picodata_admin = await_picodata_admin(Duration::from_secs(60), cluster_dir).unwrap();

    // New scope to avoid infinite cycle while reading picodata stdout
    {
        let picodata_stdin = picodata_admin.stdin.as_mut().unwrap();
        picodata_stdin.write_all(query.as_bytes()).unwrap();
        picodata_admin.wait().unwrap();
    }

    let mut stderr = picodata_admin
        .stderr
        .take()
        .expect("Failed to capture stderr");

    let mut error_message = String::new();
    stderr.read_to_string(&mut error_message).unwrap();
    assert!(
        error_message.is_empty(),
        "Error in picodata: {error_message}"
    );

    let stdout = picodata_admin
        .stdout
        .take()
        .expect("Failed to capture stdout");

    let reader = BufReader::new(stdout);
    reader
        .lines()
        .collect::<Result<Vec<String>, _>>()
        .unwrap()
        .join("\n")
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
    fs::write(
        &config_path,
        config.replace(tier, &format!("{tier}      bucket_count: {bucket_count}\n")),
    )
    .unwrap();
}

pub fn set_current_version_of_pike(plugin_path: &OsStr) {
    let cargo_path = Path::new(TESTS_DIR).join(plugin_path).join("Cargo.toml");
    let Ok(cargo_content) = fs::read_to_string(&cargo_path) else {
        return;
    };
    let re = Regex::new(r"picodata-pike =.*").unwrap();
    let cargo_with_fixed_pike =
        re.replace_all(&cargo_content, r#"picodata-pike = { path = "../../.." }"#);
    let file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(cargo_path)
        .unwrap();
    writeln!(&file, "{cargo_with_fixed_pike}").unwrap();
}

pub fn exec_pike<I, S>(args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr> + std::fmt::Debug,
{
    exec_pike_in(args, TESTS_DIR);
}

// Spawn child process where pike is executed
// Funciton waits for child process to end
pub fn exec_pike_in<I, S, WD>(args: I, work_dir: WD)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr> + std::fmt::Debug,
    WD: AsRef<Path> + std::fmt::Debug,
{
    exec_pike_with_env_in(args, work_dir, &[], None);
}

/// Receives every line of pike stdout and stderr as it is read.
pub trait PikeLogObserver {
    fn observe_line(&mut self, line: &str);
}

/// Same as [`exec_pike_in`], but sets additional environment variables for pike
/// and passes every line of its output to `log_observer`.
pub fn exec_pike_with_env_in<I, S, WD>(
    args: I,
    work_dir: WD,
    envs: &[(&str, &OsStr)],
    mut log_observer: Option<&mut dyn PikeLogObserver>,
) where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr> + std::fmt::Debug,
    WD: AsRef<Path> + std::fmt::Debug,
{
    let root_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let args: Vec<S> = args.into_iter().collect();

    dbg!(&work_dir, &args);

    if let Some(plugin_path_pos) = args.iter().position(|a| a.as_ref() == "--plugin-path") {
        set_current_version_of_pike(args[plugin_path_pos + 1].as_ref());
    }

    let mut pike_child = Command::new(format!("{root_dir}/target/debug/cargo-pike"))
        .arg("pike")
        .args(args)
        .envs(envs.iter().copied())
        .current_dir(work_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to execute pike");

    let status = pike_child.wait().unwrap();

    let outputs: [Box<dyn Read + Send>; 2] = [
        Box::new(pike_child.stdout.unwrap()),
        Box::new(pike_child.stderr.unwrap()),
    ];
    for output in outputs {
        let reader = BufReader::new(output);
        for line in reader.lines() {
            let line = line.expect("failed to read picodata admin output");
            println!("{line}");
            if let Some(observer) = log_observer.as_deref_mut() {
                observer.observe_line(&line);
            }
        }
    }

    assert!(status.success(), "pike run failed");
}

/// Stages and commits every file of the git repository at `dir`,
/// independent of the global git config.
///
/// After the commit run pike without `--plugin-path`: otherwise
/// [`set_current_version_of_pike`] rewrites `Cargo.toml` and the tree becomes dirty.
pub fn git_commit_all(dir: &Path) {
    run_git_successfully(dir, &["add", "-A"]);
    run_git_successfully(
        dir,
        &[
            "-c",
            "user.name=pike-tests",
            "-c",
            "user.email=pike-tests@localhost",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--no-verify",
            "-m",
            "test commit",
        ],
    );
}

/// Returns the hash of `HEAD` of the git repository at `dir`.
pub fn git_head(dir: &Path) -> String {
    run_git_successfully(dir, &["rev-parse", "HEAD"])
}

/// Runs `git -C <dir> <args>`, asserts that it succeeded and returns its trimmed stdout.
fn run_git_successfully(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Content of `build_info.yaml` from a packed plugin archive.
#[derive(Debug, PartialEq, serde::Deserialize)]
pub struct ArchivedBuildInfo {
    pub commit: String,
    pub dirty: bool,
}

/// Unpacks `archive` into a fresh `unpack_dir` and reads its `build_info.yaml`.
/// Returns `None` if the archive has no such file.
pub fn unpack_build_info(
    archive: &Path,
    unpack_dir: &Path,
    plugin_name: &str,
    version: &str,
) -> Option<ArchivedBuildInfo> {
    cleanup_dir(unpack_dir);
    fs::create_dir_all(unpack_dir).unwrap();
    unpack_archive(archive, unpack_dir);
    let build_info_path = unpack_dir
        .join(plugin_name)
        .join(version)
        .join("build_info.yaml");
    if !build_info_path.exists() {
        return None;
    }
    let content = fs::read_to_string(&build_info_path).unwrap();
    Some(serde_norway::from_str(&content).unwrap())
}

pub fn wait_for_proc(proc: &mut Child, timeout: Duration) {
    let start_time = Instant::now();

    loop {
        assert!(
            start_time.elapsed() < timeout,
            "Process hanging for too long"
        );

        match proc.try_wait().unwrap() {
            Some(_) => {
                break;
            }
            None => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

pub fn await_picodata_admin(
    timeout: Duration,
    cluster_dir: &Path,
) -> Result<Child, std::io::Error> {
    let start_time = Instant::now();
    loop {
        assert!(
            start_time.elapsed() < timeout,
            "process hanging for too long"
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
                info!("successfully connected to picodata cluster.");
                return Ok(process);
            }
            Err(_) => {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Recursively deletes directory, if exists.
/// Does not follow symlinks.
pub fn cleanup_dir(path: &Path) {
    match fs::remove_dir_all(path) {
        Ok(()) => info!("clearing test plugin dir."),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            info!("plugin dir not found, skipping cleanup");
        }
        Err(e) => panic!("failed to delete plugin_dir: {e}"),
    }
}

pub fn unpack_archive(path: &Path, unpack_to: &Path) {
    let tar_archive = File::open(path).unwrap();
    let buf_reader = BufReader::new(tar_archive);
    let decompressor = GzDecoder::new(buf_reader);
    let mut archive = Archive::new(decompressor);

    archive.unpack(unpack_to).unwrap();
}

pub fn wait_instance_offline(instance_name: &str) {
    let start = Instant::now();
    loop {
        let state = get_picodata_query_output(
            Path::new(CLUSTER_DIR),
            &format!("SELECT current_state FROM _pico_instance WHERE name = '{instance_name}';"),
        );
        if state.contains("Offline") {
            return;
        }

        assert!(
            start.elapsed() < INSTANCE_STOP_TIMEOUT,
            "Timeout has reached. Instance '{instance_name}' did not become offline: {state}"
        );
        thread::sleep(Duration::from_millis(500));
    }
}

pub fn wait_instance_stopped(instance_dir: &Path) {
    let start = Instant::now();
    while is_instance_running(instance_dir) {
        assert!(
            start.elapsed() < INSTANCE_STOP_TIMEOUT,
            "Timeout has reached. Instance was not stopped."
        );
        thread::sleep(Duration::from_millis(200));
    }
}

pub fn is_instance_running(instance_dir: &Path) -> bool {
    let socket_path = instance_dir.join("admin.sock");
    socket_path.exists() && UnixStream::connect(&socket_path).is_ok()
}

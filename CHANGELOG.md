# Change Log

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/) and this project adheres to [Semantic Versioning](http://semver.org/).

## [UNRELEASED]

## [6.3.0]

### Added

- Add `pike switchover` command and `cluster::switchover` API to switchover replicaset from the cluster

## [6.2.2]

### Fixed

- Changed plugin version selection to compare version numbers numerically: in lexicographic order `1.0.9` was newer than `1.0.10`

### Changed

- Drop the `colog` (LGPL-3.0) and `colored` (MPL-2.0) dependencies; log output is replicated with `env_logger` and hand-rolled ANSI escapes
- Add `cargo deny` checks and a generated third-party license inventory (`cargo about`) that keep the dependency tree permissively licensed

## [6.2.1]

### Fixed

- Stop pulling the unmaintained `chrono` crate into the dependency tree by disabling procfs default features

## [6.2.0]

### Added

- Add `pike status instances` command and `status::instances` library API to list cluster instances and check them against `topology.toml` [#429](https://github.com/picodata/pike/issues/429)

### Fixed

- Fix build on macOS broken by the `Timeout` type introduced in 6.1.0

## [6.1.1]

### Fixed

- Fix plugin assembly for cargo >= 1.100, which moved the build dir one level deeper (`build/<pkg>/<hash>` instead of `build/<pkg>-<hash>`)

## [6.1.0]

### Added

- Add `pike expel` command and `cluster::expel` API to expel an instance from the cluster

## [6.0.1]

### Fixed

- Fix instances blocking on a full STDOUT/STDERR pipe during `pike run` startup [#435](https://github.com/picodata/pike/issues/435).

## [6.0.0]

### Breaking changes

- Default `--data-dir` of `pike run`, `stop`, `clean`, `enter` and `config apply` (and the default `data_dir` of the corresponding library parameter builders) is now `./tmp/pike` instead of `./tmp`.

### Added

- Add an option to configure the timeout for waiting instance `Online` status during `pike run`
- Add `--wait-vshard-idle-timeout` option to `pike run`. [#409](https://github.com/picodata/pike/issues/409)
- Add git commit info (`build_info.yaml`) to `plugin pack` archive [#402](https://github.com/picodata/pike/issues/402)

### Fixed

- Fail with an error if waiting for instance to become `Online` times out ([#421](https://github.com/picodata/pike/issues/421))

### Changed

- Speed up vshard bootstrap in `pike run` by waking up the rebalancer and router discovery; `--wait-vshard-discovery-timeout` now covers both and defaults to 600s. [#409](https://github.com/picodata/pike/issues/409)
- Bump rust to 1.99
- Bump picodata-plugin to 26.2.1
- Bump picotest to 3.2.3

## [5.8.0]

### Added

- `config` key in `[plugin.<name>]` of `topology.toml`: service configuration from a YAML file is applied by `pike run` after `MIGRATE TO` and before `ENABLE`, so `on_start` sees it
- `run::ParamsBuilder::add_plugin_config` to pass service configuration of a plugin as a file path or an in-memory map

### Fixed

- A single quote in a service config value no longer breaks the SQL of `pike config apply`; it is passed as `\u0027` (works around picodata's doubling of `''` in `ALTER PLUGIN SET`, see https://git.picodata.io/core/picodata/-/work_items/3285)

### Changed

- Pike now builds its http client library used for health checks (`ureq`) without TLS support. This sheds a significant number of dependencies

## [5.7.1]

### Fixed

- `pike stop` on Linux waits until every thread of an instance has exited, on a pidfd. It took a zombie main thread for a stopped process, while the other threads still held the instance's data directory, so a `pike run` right after could fail to lock it

## [5.7.0]

### Added

- Log pike version at info level as the first thing on every run

### Changed

- `pike run` starts every instance of the cluster before waiting for any of them to become Online

## [5.6.0]

### Added

- `pike run --host <IPV4>` puts every instance's iproto, HTTP and pgproto listeners on one loopback address, so clusters on different addresses can use the same ports

### Fixed

- Readiness and health checks use the address the instance's HTTP server listens on instead of `127.0.0.1`, so `PICODATA_HTTP_LISTEN` on another loopback address no longer times out

## [5.5.0]

### Added

- Pike can read workspace.inherited version for plugin now

## [5.4.0]

### Added

- Add `post_install_sql` topology hook to run SQL after plugins are installed and enabled

### Changed

- `pre_install_sql` now fires unconditionally, even without plugins

### Fixed

- Make the HTTP probe check infallible. It now returns `false` unless the HTTP status code is 200. [#365](https://github.com/picodata/pike/issues/365)

## [5.3.2]

### Changed

- Replace unmaintained serde_yaml with maintained fork [serde_norway](https://github.com/cafkafk/serde-norway) ([47cab00808](https://github.com/picodata/pike/commit/47cab00808a70224a1f46bf554e91bd8ffba51eb))

## [5.3.1]

### Fixed

- Fix MacOs compatibility issue due to `procfs` usage [552c00cdb](https://github.com/picodata/pike/commit/552c00cdba8c3bc36de0acf56562a5a522e1ac86)

## [5.3.0]

### Added

- Add signal & timeout selection to `pike stop` command [#340](https://github.com/picodata/pike/issues/340)

### Fixed

- Disable treating "bad" HTTP codes as errors [#357](https://github.com/picodata/pike/issues/357)
- Kill instance on drop to avoid infinite waiting of alive process [#355](https://github.com/picodata/pike/issues/355)

## [5.2.0]

### Added

- Print Web UI link on cluster start [#347](https://github.com/picodata/pike/issues/347)

### Fixed

- Add aliases for field names in healthcheck response [#333](https://github.com/picodata/pike/issues/333)

### Changed

- Bump picodata-plugin to 26.1.3

## [5.1.0]

### Fixed

- Skip symlinked instance directories during cluster shutdown in `pike stop` [#342](https://github.com/picodata/pike/issues/342)

### Changed

- Enable waiting of vshard initialization by default [#338](https://github.com/picodata/pike/issues/338)

## [5.0.0]

### Breaking Changes

- Switch from liquid to minininja to reduce dependency footprint

### Changed

- Switch from reqwest to ureq to reduce dependency footprint
- Bumped picodata-plugin to 26.1.2

## [4.0.2]

### Changed

- Switch tls in request to native-tls
- Increase timeout on vshard-readiness to 300 seconds

## [4.0.1]

### Fixed

- Check cluster readiness using both `/startup` and `/ready` probes
- Improve handling of vshard discovery completion [#330](https://github.com/picodata/pike/issues/330)

## [4.0.0]

### Breaking Changes

- Change API of `pike::cluster::run` to consume input parameters instead of referencing them and copying inside [e99166e81](https://github.com/picodata/pike/commit/e99166e8121fe587417b121be97c067bd8dc916d)
- Command `pike run` is checking readiness of cluster instances via HTTP probes introduced in Picodata 26.1 [#308](https://github.com/picodata/pike/issues/308)

### Added

- Revival of terminated instances in sequential pike run commands [#319](https://github.com/picodata/pike/issues/319)
- Add optional waiting of vshard discovery during cluster startup in `pike run` [#307](https://github.com/picodata/pike/issues/307)

### Changed

- Bump Picodata version to 26.1.1 in plugin template and CI
- Bump Picotest to 1.9.1 in plugin template

## [3.2.1]

### Fixed

- Bump tar-rs to 0.4.45 with fixed [CVE](https://github.com/advisories/GHSA-j4xf-2g29-59ph)
- Re-order plugin installation sequence

### Changed

- Add template for Claude AI

## [3.2.0]

### Added

- Add Liquid template rendering support for `picodata.yaml` config files (see [picodata.yaml](README.md#picodatayaml))
- Add configurable manifest.yaml.template path for build helper

### Changed

- Bump Rust toolchain from 1.85 to 1.93

## [3.1.0]

### Added

- Add optional `--with_audit` flag to `pike run`, explicitly enabling audit log.
- Add support for FreeBSD OS
- Add Prometheus to depencencies in plugin template

### Changed

- Bump Picodata version to 25.5.2 in plugin template

## [3.0.0]

### Added

- Support running SQL scripts before plugin installation
- Support running external plugins without a parent plugin project
- Add `--archive-name` option to `plugin pack`
- Add validation of picodata.yaml config
- Add `--picodata-path` option to `config apply` command
- Add optional `--no-build` flag to `plugin pack` command

### Changed

- Bump Picodata version to 25.4.2 in plugin template
- Bump Picotest version to 1.8.1 in plugin template

## [2.9.0] Deprecated

### Breaking Changes

- Default archive name in 'plugin pack' now includes OS identifier. Please, ignore this release to
  keep backward compatibility or update to 3.0.0.

### Added

- Add `--with-web-auth` flag to pike run, explicitly enabling WebUI authentication
- Add plugin lifecycle smoke test in plugin template
- Archive naming now includes OS identifier and variant: `<name>_<version>-<osid>_<variant>.tar.gz`
- OS detection for `plugin pack`:
  - Linux: parsing `/etc/os-release`
  - macOS: `sw_vers`
  - Rolling distro handling

### Changed
- Previous archive name `<name>-<version>.tar.gz` replaced by new format including OS suffix

### Notes
- If `VERSION_ID` is missing for a non‑rolling distro, the variant becomes `unknown`
- For known rolling distros without `VERSION_ID` the variant becomes `rolling`

## [2.8.0]

### Added

- use env variables for ipv4 addresses if they are set and cli arguments are not provided
- honorable mention in AUTHORS

## [2.7.1]

## Fixed
- waiting for leader id to be negotiated before enabling plugins
- waiting for node Online state before enabling plugins
- with the help of added checks for leader id and node online status, cluster no longer dies with "RAFT proposal dropped" error

## [2.7.0]

### Added

- Support running/stopping specific instance

### Fixed

- fix CI trigger

## [2.6.0]

### Added

- Add ability to set external path for plugins
- support stopping of specific cluster instance

## [2.5.0]

### Added

- Add ability to pass config in run command
- Add start alias for run command

### Changed

- Remove traceback print on run failure
- Better logs for clean and stop
- Check if cluster is already up during run command
- Improve error message for clean if there is no data dir
- Consider plugin name from Cargo.toml while packing plugin

### Fixed

- Fix log output in apply config command
- Add feature signal for nix
- Repair log output in apply config command

## [2.4.5]

### Changed

- Bump Picodata version from 25.1.2 to 25.2.1

## [2.4.4]

### Changed

- Bump Picodata version from 25.1.1 to 25.1.2 (665bfd2)

## [2.4.3]

### Changed

- Add rpc handle test to template (15e353b)
- Remove Option from Service config in template (841f0e9)
- Rename main service to example_service (5e98601)

### Fixed

- Add human readable error if Picodata not found (709ba2d)

## [2.4.2]

### Fixed

- Pid and kill not found in nix package (b1307e8)

## [2.4.1]

### Changed

- Improve plugin template (add rpc, http endpoints) (9379788, 655dd63)

### Fixed

- Add handling for picodata admin failure (54ddee2)

## [2.4.0]

### Added

- Method to return all properties of PicodataInstance (49629da)

## [2.3.1]

### Fixed

- Changed visibility of method for receiving pg port (98ad2e0)

## [2.3.0]

### Added

- Access to pg_port of picodata test instance (9062690)
- Implement `enter` command (7908f36)
- Add `--plugin-path` flag for clean command (bca646d)
- Add `--no-build` flag to pike run (4a730d4)
- Add warnings for alien field in `topology.toml` (1f42af5)

### Fixed

- Fix apply config for service with dash in name (16b674c)

## [2.2.2]

### Changed

- Rename plugin tarball (6296765)

## [2.2.1]

### Fixed

- Run build if assets or migrations were changed (a5d4b8ab)

## [2.2.0]

### Added

- Support adding custom assets under desired names (921dec0)

### Changed

- Bind http port on 0.0.0.0 (4b92057a)

### Fixed

- Move all necessary files to the root folder of the workspace (fa293fc9)

## [2.1.2]

### Fixed

- Invert version check. This change gives us ability to run pike with picodata version > 25.1 (3b6b608)

## [2.1.1]

### Changed

- Get names of instances from cluster (8fcf671a)
- Accelerated cluster launch (8fcf671a)
- Move built files in archive into plugin_name/version subfolder (0d96cea0)

### Fixed

- Pass replication_factor to cluster config (d32c364c)

## [2.1.0]

### Added

- Support passing plugin config as a map to the "config apply" command API (a2a1a8b)

### Fixed

- Sort migration files, before inserting into `manifest.yaml` (fc01dca)

## [2.0.2]

### Changed

- Remove required minimal rust version for Pike (7a7d730)
- Update pike version in template (aa2d3cf)
- Remove unused dependencies from template (aa2d3cf)

## [2.0.1]

### Changed

- Change pike dependency source in template (b33fc168)

## [2.0.0]

### Breaking Changes

- Move to `25.1.1` Picodata version, rename `config.yaml` to `picodata.yaml` (90468b15)
- Plugin pack command now saves the plugin archive in `release/debug` folder (36b20b3f)
- Change `topology.toml` format: `tiers` renamed to `tier`, `instances` renamed to `replicasets`. Add new section `plugin`. (678f1c17)

### Added

- Implement `plugin add` command for workspaces (789c9664)
- Support working with multiple plugins and custom assets (98f7ac8e)
- Expose `PicodataInstance` object (3bd69626)
- Run Pike without a plugin directory (2138e00b)
- Add hints when running Pike in the wrong folder (d7785a13)
- Pass topology as a structure in library function (f9478c33)
- Add `--plugin-path` parameter to `run/stop/pack/build` commands (403ae68a)

### Changed

- Set the latest version for Cargo resolver in template (09cde0a0)
- Clean plugin folder from trash in workspaces (67ed7f79)
- Update Rust version (568b75c6)
- Improve `run` command behavior:
    - Add daemon mode (0cd689e9)
    - Improve logs (d07baf58)
    - Write logs to files per instance (d07baf58)
    - Add colored instance name prefix in stdout logs (d07baf58)
- Improve `Ctrl+C` handling for proper shutdown (701be745)
- Enhance error handling during instance stop (d233a74d)
- Forward output from `picodata admin` in `config apply` command (05bae132)

### Fixed

- Adjust `config apply` for workspaces (a22a7adf)
- Fix `picodata.yaml` copying to workspace root (d7b7edb3)
- Fix query for migration variables apply (e07fc8da)
- Fix handling of bad args check in `config apply` tests (90a0818d)
- Fix `--target-dir` flag behavior in `pack` command (7691788a)

## [1.0.0]

This is the first public release of the project.

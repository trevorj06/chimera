# chimera 🐉


Protocol-compatible GitHub Actions runner replacement, written from scratch in Rust.

Chimera is a single, fast binary that manages multiple runners concurrently. Run it as a systemd service, in a Docker container, or just in a terminal. It speaks the same registration and job execution protocol as the official runner, so it **works with any existing workflow without modification**.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/quinck-io/chimera/main/install.sh | sh
```

Or install a specific version:

```bash
curl -fsSL https://raw.githubusercontent.com/quinck-io/chimera/main/install.sh | sh -s -- v0.2.0
```

Prebuilt binaries are available for Linux and macOS (x86_64 and aarch64) on the [releases page](https://github.com/quinck-io/chimera/releases).

### Build from source

```bash
git clone https://github.com/quinck-io/chimera.git
cd chimera
cargo build --release
# binary is at target/release/chimera
```

## Why?

Official GitHub Actions runners are slow, resource-heavy, leak memory and difficult to manage. 

Chimera is designed to be a better experience for self-hosted runners, with a focus on performance, reliability and multirunner management, which are especially important for larger organizations. It also serves as a reference implementation of the GitHub Actions runner protocol, which is currently only documented through reverse engineering.

See [docs/gh-protocol.md](docs/gh-protocol.md) for the full spec, API and auth flows of the GitHub Actions runner protocol.

## Usage

Register runners the same way you would with the official runner, then start the daemon. Runners poll for jobs concurrently — each job gets a clean workspace and can use Docker containers as needed.

```
chimera register --url https://github.com/org/repo --token AABBC... --name runner-0
chimera register --url https://github.com/org/repo --token DDEEF... --name runner-1
chimera start
```

Jobs with `container:` run inside Docker. Jobs without it run on the host. Services always run as containers on a shared bridge network. Logs stream live to the GitHub UI.

By default all files live under `~/.chimera`. To place large files on a separate
disk, set `data_root = "/Volumes/Build SSD/chimera"` above the first table in
`config.toml`. Use an existing absolute directory dedicated to this daemon.
Workspaces, temporary files, cached actions, tools, Node runtimes and the
Actions cache move there on the next start. Existing files are not migrated.
Configuration, registration credentials, PID and status stay under `--root`.

An unavailable or already locked data directory prevents startup. Chimera checks the directory's
device and inode before job setup. Stop the daemon before unmounting a volume
and restart it after remounting. These checks cannot protect in-flight writes.

## CLI

```
chimera register --url <url> --token <token> --name <name> [--labels a,b] [--root ~/.chimera]
chimera unregister --name <name> [--root ~/.chimera]
chimera start [--once] [--root ~/.chimera]
chimera status [--root ~/.chimera]
```

**register** — Register a runner with GitHub. Token comes from Settings > Actions > Runners.

**unregister** — Remove a runner from GitHub and delete its local credentials.

**start** — Start all registered runners concurrently. 

Pass `chimera start --once` to a supervisor that reserves one job at a time.
Use a root with exactly one registered runner. The process disconnects after
the first assignment, including a failed acquisition, without restarting the
listener. Registration persists. Treat the workflow conclusion reported to
GitHub as authoritative. The process exit code describes the runner lifecycle.

**status** — Show daemon uptime, per-runner phase (Idle/Running/Stopped), and current job info.

## Config

`~/.chimera/config.toml` (managed by `register`):

```toml
runners = ["runner-0", "runner-1"]

[daemon]
log_format = "text"           # "text" or "json" (json works well with journald)
shutdown_timeout_secs = 300
```

## Supported features

- Host and container step execution (`run:`, `container:`, `services:`)
- All action types: Node.js, Docker, composite
- Full `${{ }}` expressions — `success()`, `failure()`, `hashFiles()`, `contains()`, `format()`, all contexts
- All workflow commands (`set-output`, `add-mask`, `save-state`, `stop-commands`, etc.; `set-env`/`add-path` only with `ACTIONS_ALLOW_UNSECURE_COMMANDS=true`, as on GitHub)
- Step conditions, timeouts, `continue-on-error`, cancellation
- Per-job Docker network, port mapping, volumes, `--privileged`/`--cap-add`
- Live log streaming, job outputs, heartbeats
- Support for `actions/cache/v4`

Chimera-only features:
- Multi-runner concurrency with independent error isolation
- Local `actions/cache` server for faster caching and no external dependencies
- Automatic cleanup of old workspaces, containers and orphaned processes
- Configurable LRU cache (default 10GB)

## Running as a macOS LaunchAgent

Register a runner first. Use a dedicated, non-admin account and trusted workflows.
A LaunchAgent runs with that user's permissions during a graphical login session.
It won't start at boot before login. Stop any foreground daemon using the same root.

From the source checkout, install the example for the default root. Use an absolute
path to a stable Chimera binary. The agent does not load your shell profile.

```bash
(
  set -eu
  umask 077
  label=io.github.chimera.runner
  plist="$HOME/Library/LaunchAgents/$label.plist"
  binary="$(command -v chimera)"
  case "$binary" in /*) ;; *) exit 1 ;; esac
  test -x "$binary"
  test -f "$HOME/.chimera/config.toml"
  mkdir -p "$HOME/Library/LaunchAgents" "$HOME/Library/Logs/chimera"
  target="$plist"
  plist="$(mktemp "$HOME/Library/LaunchAgents/.$label.XXXXXX")"
  trap 'rm -f "$plist"' EXIT
  cat "docs/$label.plist" > "$plist"
  plutil -replace ProgramArguments.0 -string "$binary" "$plist"
  plutil -replace WorkingDirectory -string "$HOME/.chimera" "$plist"
  plutil -replace StandardOutPath -string "$HOME/Library/Logs/chimera/stdout.log" "$plist"
  plutil -replace StandardErrorPath -string "$HOME/Library/Logs/chimera/stderr.log" "$plist"
  plutil -lint "$plist"
  # Publish only a complete file, without replacing an installed agent.
  ln "$plist" "$target"
  launchctl bootstrap "gui/$(id -u)" "$target"
)
```

Check the service and runner phases with `launchctl print "gui/$(id -u)/io.github.chimera.runner"`
and `chimera status`. Run a host job with `uname -m` and, for Apple builds,
`xcrun --find xcodebuild`. Add any required tool directories to the plist's PATH.
Keep credentials out of the plist and arrange log rotation. If you increase
`shutdown_timeout_secs`, set ExitTimeOut above that value plus 60 seconds.

To drain and restart, use `launchctl kill SIGHUP "gui/$(id -u)/io.github.chimera.runner"`.
KeepAlive restarts the daemon after it exits. To uninstall without removing registration,
wait for jobs to finish, then run the following commands.

```bash
launchctl bootout "gui/$(id -u)/io.github.chimera.runner" &&
  rm "$HOME/Library/LaunchAgents/io.github.chimera.runner.plist"
```

## Running as a systemd service

Create the unit file:

```bash
sudo tee /etc/systemd/system/chimera.service > /dev/null <<'EOF'
[Unit]
Description=Chimera GitHub Actions Runner
After=network-online.target docker.service
Wants=network-online.target
Requires=docker.service

[Service]
Type=simple
User=chimera
ExecStart=/usr/local/bin/chimera start
ExecReload=/bin/kill -HUP $MAINPID
Restart=always
RestartSec=5
# Must exceed shutdown_timeout_secs + 60s, the time chimera takes to cancel
# running jobs, or systemd kills it before the jobs are reported to GitHub.
TimeoutStopSec=420
Environment=RUST_LOG=info

[Install]
WantedBy=multi-user.target
EOF
```

Then enable and start it:

```bash
sudo systemctl daemon-reload
sudo systemctl enable chimera
sudo systemctl start chimera
```

## Upgrading

Install the new version, then reload the service:

```bash
curl -fsSL https://raw.githubusercontent.com/quinck-io/chimera/main/install.sh | sh
sudo systemctl reload chimera
```

On reload, runners stop taking new jobs and chimera waits for the running ones to
finish, however long they take, then exits and systemd starts the new binary.
Jobs queue on GitHub in the meantime. A `systemctl stop` or `restart` instead
waits only `shutdown_timeout_secs`, then cancels the jobs still running.

Check status and logs:

```bash
sudo systemctl status chimera
journalctl -u chimera -f
```

> Set `log_format = "json"` in `config.toml` for structured journald output.

## Out of scope or unsupported features

- GHES (GitHub Enterprise Server)
- Windows — not in scope but may work (untested)

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[MIT](LICENSE)

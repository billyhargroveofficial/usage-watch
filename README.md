# usage-watch

Lightweight background Rust daemon and CLI that tracks quota usage and local token consumption for **Antigravity** and **Codex**, separated per **T3 Code** account.

## Zero Direct API Calls (Ban-Safe by Design)

`usage-watch` has **no HTTP or networking crates** in `Cargo.toml`. It never reads OAuth tokens or calls Google / OpenAI HTTP endpoints directly:

- **Antigravity quota**: polled exclusively through the official CLI via `agy -p "/usage" --output-format json` (0 model tokens spent, exact remaining fractions and reset times).
- **Codex quota**: polled exclusively through the official CLI via `codex app-server --listen stdio://` (`account/read` + `account/rateLimits/read`), with automatic fallback to local `~/.codex/sessions/**/*.jsonl` `rate_limits` events.
- **Token counts**: parsed incrementally from local JSONL logs only (`transcript.jsonl` for Antigravity, `rollout-*.jsonl` for Codex) and cached in local SQLite (`~/.local/share/usage-watch/usage.db`).

## Features

- **T3 Code multi-account discovery**: reads `~/.t3/userdata/settings.json` on every poll and maps each `providerInstances` entry to its isolated data directory (`~/.t3/userdata/providers/<driver>/<sha256(instanceId)>`).
- **Separate standalone tracking**: keeps `~/.gemini/antigravity-cli` / IDE usage separate from T3 Code instances, and prints a combined per-email summary when multiple local sources share one account.
- **Isolated multi-account login for Antigravity**: `usage-watch login <account>` runs official `agy` inside `~/.local/share/usage-watch/agy-profiles/<id>` with `ANTIGRAVITY_GEMINI_DIR` + `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` so extra accounts do not overwrite the system Keychain.
- **Per-window token correlation**: computes tokens burned inside the active quota window (`reset_at - window_duration`), 5h window, today, 24h, 7d, and all-time, plus per-model breakdown and approximate API-equivalent cost.
- **History & JSON output**: stores snapshots in SQLite (`usage-watch history`) and atomically writes `~/.local/share/usage-watch/latest.json` on every tick.

## Build & Install

Requires Rust (`cargo`), plus official `agy` and/or `codex` CLIs installed on the machine.

```sh
cargo build --release
mkdir -p ~/.local/bin
cp target/release/usage-watch ~/.local/bin/usage-watch
```

## Usage

```sh
usage-watch status               # instant summary from latest.json cache
usage-watch status --fresh       # run a live poll right now
usage-watch status --json        # raw JSON report
usage-watch history --hours 24   # quota % delta and token burn over time
usage-watch accounts             # list discovered T3 Code & local accounts
usage-watch login <id|name>      # bind an isolated agy profile for an extra account
usage-watch once                 # single poll + print
usage-watch daemon --interval 300
```

### Optional Custom Accounts

Add extra non-T3 accounts (e.g. a second `CODEX_HOME` or extra Antigravity profile) in `~/.config/usage-watch/accounts.json`:

```json
{
  "accounts": [
    {
      "id": "codex_work",
      "provider": "codex",
      "display_name": "Codex Work",
      "codex_home": "/path/to/.codex-work"
    }
  ]
}
```

## Background Service

### Linux (`systemd --user`)

```sh
mkdir -p ~/.config/systemd/user
cp contrib/usage-watch.service ~/.config/systemd/user/usage-watch.service
systemctl --user daemon-reload
systemctl --user enable --now usage-watch.service
```

### macOS (`launchd`)

Edit `YOUR_USER` in `contrib/com.local.usage-watch.plist`, then:

```sh
cp contrib/com.local.usage-watch.plist ~/Library/LaunchAgents/com.local.usage-watch.plist
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.local.usage-watch.plist
```

## License

MIT

# Minecraft Server Manager

A self-hosted Minecraft server manager built in Rust. Runs a local web dashboard for managing NeoForge, Forge and Fabric servers, with an optional Discord bot for remote control.

## Features

### Instance Management
- NeoForge, Forge (Minecraft 1.17 and newer) and Fabric servers; Quilt isn't supported
- Keep as many servers as you like and switch between them (one runs at a time)
- Create a server from scratch, from a Modrinth or FTB modpack, or from a server folder you already have
- Auto-discovery: drop a server folder into `~/.local/share/msm/instances/` and it appears automatically
- Per-instance Java version override (useful when different modpacks need different JVM versions)
- Per-instance max RAM (`-Xmx`) from the Java settings, applied on next server start
- [Updates](#updates) for the loader, Minecraft, modpacks, mods and datapacks: a backup first, a test start after, and undone automatically if the server doesn't start
- Duplicate a stopped server — files, mods, config and world — e.g. to try a pack update on a copy first (player mod sharing starts off on the copy)
- Delete a stopped server, optionally with its server files and backups (refuses to delete a folder another instance uses). Server files you keep are moved to `~/.local/share/msm/servers/<name>/`, unless you chose their folder yourself
- Each server is [one folder](#where-servers-are-stored) you can move to another machine

### Web Dashboard
- Works on phones as well as desktops: bottom navigation, full-size touch targets, and the browser's back button works
- Overview page per server: who is online, TPS and memory now, charts, and recent starts, stops and crashes
- Start, stop, restart or switch servers with step-by-step progress; anything that would disconnect players asks first
- A server's own `server-icon.png` is used as its icon in the dashboard
- Real-time console log with level filtering (All / Info / Warn / Error) and free-text search, plus your own quick-command buttons
- Live player list, TPS, memory and CPU, with charts for the last hour, day or week (TPS on Fabric needs Minecraft 1.20.3 or newer)
- Server properties editor (preserves comments and ordering in `server.properties`)
- Config file editor for `config/`, `defaultconfigs/`, `kubejs/` and the world's `serverconfig/` (text files only; saves are atomic)
- Players page: every player with saved data, their last position, a read-only inventory / ender chest view, and "Move to spawn" for players stuck somewhere (server must be stopped; the old player file is kept as `.msm-bak`)
- Kick players and make or remove operators
- Setup wizard for new instances — pick NeoForge, Forge or Fabric, then choose the Minecraft and loader versions from dropdowns
- Disk usage per server, and a warning when a disk is nearly full (below 10 GB unless you set `alert_below_gb` — see [Low disk space](#low-disk-space))
- Daily check for newer versions: a badge shows how many updates a server has. Nothing is installed by itself

### Backups
- zstd-compressed tar archives
- Scheduled backups while the server is running (daily at 03:00 unless you set another cron schedule), or on demand
- Configurable retention (keep N most recent backups)
- [Checks that each backup is a working server](#verified-backups), and never rotates out the newest one that is
- Optional encrypted copies in your [Proton Drive](#cloud-backups), which you can restore from on a new machine
- World-only or full-server backup
- Restore from any listed backup — the server is made to match the backup exactly (files added since are removed), and MSM's version/loader/Java settings and mod list are put back too
- Restore a full backup as a new server: one of an existing or deleted server, or a file downloaded from another MSM. Memory, schedules, alerts and the other settings come along
- Restoring into an existing server first saves the current state as a backup, so a restore can be undone
- Every modpack, loader, mod or datapack update first takes a full, labelled backup, with a one-click **Roll back** on the Backups page
- Backups from before updates and restores are kept outside the normal rotation (newest 3)
- A backup or update that wouldn't fit on the disk is refused before anything is touched
- If the server stops while it's being backed up, that backup is discarded and reported as failed; scheduled restarts wait for a running backup

### Mods, datapacks & modpacks
- Import modpacks from Modrinth or FTB
- Scans installed mods and checks Modrinth for updates
- Update the mods you choose; libraries the new versions require are installed with them
- Moving a server to a newer Minecraft version brings its mods along: MSM first shows which mods have a matching version, which don't yet (they get disabled, not deleted) and which it can't check, then updates everything in one go. Libraries the new versions require are installed with them
- Add mods from Modrinth (with a warning for client-only mods); disable, re-enable or remove any mod
- Add datapacks from Modrinth and keep them up to date
- Update a Modrinth or FTB modpack to a newer version, keeping your own mods, choices and config edits — see [Updates](#updates)
- [Share the server's mods with players](#sharing-mods-with-players): a join page with a self-updating Prism Launcher instance and a `.mrpack` download

### Whitelist & Bans
- Global whitelist synced across all server instances
- Player and IP ban management synced across all instances
- Mojang UUID lookup by username

### Crash Recovery, Schedules & Alerts
- Auto-restart on crash with configurable max attempts and delay
- Crash summary in the dashboard and on Discord: what went wrong and which mods are suspected
- Cron-based scheduled restarts with in-game countdown warnings (5 min / 1 min / 30 s / 10 s)
- Console commands sent at a fixed interval while the server runs
- Discord alerts when TPS stays low, memory use is high or a disk is nearly full

### Discord Bot
| Command | Description |
|---------|-------------|
| `/status` | Show the currently running server and uptime |
| `/list` | List all instances and their status |
| `/start <instance>` | Start a stopped instance |
| `/stop` | Stop the running instance |
| `/restart` | Restart with a 30 s in-game warning |
| `/switch <instance>` | Stop current and start another instance |
| `/players` | List online players |
| `/lastdeath <player>` | Show where a player last died |
| `/seed` | Show the running server's world seed |
| `/mods` | List the installed mods with versions and Modrinth links |
| `/backup` | Trigger a backup of the running instance |
| `/cmd <command>` | Send a command to the server console |
| `/ip` | Show the server's current public IP address |
| `/modpack [instance]` | Get the server's modpack: the `.mrpack` for any launcher, plus the self-updating Prism instance when `public_url` is set (reply visible only to you) |

The bot also posts notifications to a configured channel when servers start, stop or crash, backups finish or fail, mods or datapacks are installed, and health alerts fire. It can also announce available updates (off by default). Choose which ones under **Discord** in the dashboard.

## Requirements

To run MSM directly (with [Docker](#docker), everything is included in the image):

- Linux
- Rust 1.89 or newer and a C compiler, to build it
- Java — whichever version your modpack requires (configurable per instance)

MSM starts servers through the `run.sh` in their folder. NeoForge and Forge 1.17+ installers create it, and MSM writes one for the Fabric servers it installs. For an existing Fabric server without one, add:

```bash
#!/usr/bin/env bash
exec java -jar fabric-server-launch.jar "$@"
```

MSM sets `eula=true` in `eula.txt` when it starts a server, so by using it you accept the [Minecraft EULA](https://www.minecraft.net/eula).

## Installation

```bash
git clone https://github.com/LithianFI/minecraft_server_manager.git
cd minecraft_server_manager
cargo build --release
```

The binary is at `target/release/minecraft_server_manager`.

## Configuration

All data lives in `~/.local/share/msm/`.

### Web dashboard

Runs on port `8080` by default. Open `http://localhost:8080` after starting.

To change the port, create `~/.local/share/msm/config.toml`:

```toml
[web]
port = 7331
```

### Dashboard password

Without a password, anyone who can reach the dashboard can control your servers (MSM logs a warning at startup). Set one in `config.toml`:

```toml
[web]
password  = "a long random password"
api_token = "another long random string"   # optional — for the Homepage widget
```

The dashboard then shows a login page; sessions last 30 days (or until MSM restarts). After 10 wrong passwords, an address has to wait 15 minutes. The `api_token` is sent as `Authorization: Bearer <token>` and only gives access to `GET /api/homepage`.

Requests that change something are always refused when a browser marks them as coming from another website, so other pages you visit can't drive MSM through your browser — with or without a password.

Without a password, the dashboard only opens at IP addresses and local names (`sol`, `sol.lan`, `sol.local`), because other sites could otherwise reach it through a domain of their own. If you open it at another host name, set a password or list the name:

```toml
[web]
allowed_hosts = ["sol.your-tailnet.ts.net"]
```

**Remote access:** use a VPN such as WireGuard or Tailscale rather than forwarding the dashboard's port. Anyone who gets into the dashboard can run programs on the machine, and MSM itself doesn't serve https.

### Environment variables

Every secret and the port can also be set through environment variables, which override `config.toml` (handy for Docker). They are never written back to the file.

| Variable | Overrides |
|----------|-----------|
| `MSM_WEB_PORT` | `[web] port` |
| `MSM_WEB_PASSWORD` | `[web] password` |
| `MSM_API_TOKEN` | `[web] api_token` |
| `MSM_PUBLIC_URL` | `[web] public_url` |
| `MSM_PACK_PORT` | `[web] pack_port` |
| `MSM_ALLOWED_HOSTS` | `[web] allowed_hosts` (comma-separated) |
| `MSM_DISCORD_TOKEN` | `[discord] token` |
| `MSM_DISCORD_GUILD_ID` | `[discord] guild_id` |
| `MSM_DISCORD_CHANNEL_ID` | `[discord] channel_id` |

MSM refuses to start if `config.toml` can't be parsed or contains an unknown section or an unknown key in `[web]`, so a typo can't silently disable the password.

### Discord bot

Add a `[discord]` section to `config.toml`:

```toml
[discord]
token      = "YOUR_BOT_TOKEN"
guild_id   = 123456789012345678
channel_id = 123456789012345678
```

**Getting these values:**
1. Create an application at [discord.com/developers/applications](https://discord.com/developers/applications) → Bot → copy the token
2. Enable Developer Mode in Discord (Settings → Advanced) then right-click your server → Copy Server ID (`guild_id`) and right-click your notification channel → Copy Channel ID (`channel_id`)
3. Invite the bot via OAuth2 → URL Generator with scopes `bot` + `applications.commands` and at minimum the **Send Messages** permission

### Low disk space

MSM checks the disks holding servers and backups every 10 minutes and warns on the dashboard and on Discord below 10 GB of free space. To change the limit (0 turns the warning off):

```toml
[disk]
alert_below_gb = 25
```

### Adding a server instance

**Option A — Setup wizard:** open the dashboard, click **Add server** and choose **New server**. Pick a loader and versions; the server is installed to `~/.local/share/msm/instances/<name>/server/` unless you enter a different directory.

**Option B — Modpack:** click **Add server** and choose **Modrinth modpack** or **FTB modpack**. MSM installs the loader and the pack's server files.

**Option C — Existing server folder:** click **Add server** and choose **Existing server** to use a folder where it is.

**From a backup:** click **Add server** and choose **Backup**, then pick a backup or upload a `.tar.zst` file downloaded from MSM.

**Option D — Auto-discovery:** copy an existing NeoForge, Forge or Fabric server folder into `~/.local/share/msm/instances/`. The manager will detect it on the next scan (within 30 seconds), generate an `msm.toml` from `run.sh` and `server.properties`, and move the server files into a `server/` folder below it. For a large server, copy it elsewhere on the same disk first and then move it in, so MSM doesn't pick up a half-copied folder.

MSM reads the loader and its version from the server's files. For Fabric Loader 0.12.5 and older it can't tell the version; set `loader_version` in `~/.local/share/msm/instances/<name>/msm.toml` and restart MSM.

**Option E — Manual config:** create `~/.local/share/msm/instances/<name>/msm.toml`:

```toml
[instance]
name              = "my-server"
display_name      = "My Server"
minecraft_version = "1.21.1"
loader            = "neoforge"   # or "forge" / "fabric"
loader_version    = "21.1.172"
port              = 25565

[server]
path = "/path/to/server"   # or "server" for a folder next to this file

# Optional: use a specific Java installation
# java_path = "/usr/lib/jvm/java-21-openjdk/bin/java"

# Optional: extra JVM flags
# java_opts = "-Xmx8G -Xms2G"

[backup]
enabled    = true
keep_count = 10
world_only = false
# schedule = "0 3 * * *"   # the default: daily at 03:00 local time

[restart]
auto_restart  = true
max_attempts  = 3
delay_secs    = 10
warning_secs  = 300
# schedule    = "0 4 * * *"   # restart daily at 04:00 local time (cron, 5 or 6 fields)
```

### Where servers are stored

```
~/.local/share/msm/
├── instances/
│   └── survival/          # everything about one server
│       ├── msm.toml       # MSM's settings for it
│       ├── mods.lock.toml
│       └── server/        # run.sh, world, mods, configs …
├── backups/
│   └── survival/
└── servers/               # files kept from servers you removed from MSM
```

To move a server to another machine, stop it and copy its folder into the other MSM's `instances/`. As with [auto-discovery](#adding-a-server-instance), copy a large one elsewhere on the same disk first and then move it in. Downloading a backup and choosing **Add server → Backup** on the other MSM works too, also while the server is running.

To back up with your own tools, use the files in `backups/`, or copy `instances/` while no server is running: a copy of a running server's world may be damaged.

Older MSM versions kept server files in `servers/`. MSM moves them into `instances/` when it starts. Servers in folders you chose yourself stay there, and so does one that can't be moved, e.g. because `servers/` is on another disk; the log says why. If a start script or Java option of yours has the old path written out, update it.

## Running

```bash
./target/release/minecraft_server_manager
```

When started from a terminal, the dashboard opens in your browser automatically. Logs go to stdout.

## Updates

Open the server's **⋮** menu and choose **Update version**, or update mods and datapacks on the **Content** page. The server can keep running while you do. MSM then:

1. checks and downloads everything
2. warns players in game, if anyone is online, and stops the server (you can cancel until then)
3. takes a full backup and installs the update
4. starts the server to check that it works. After a loader or Minecraft update, older builds of the loader are tried if it crashes
5. leaves the server running if it was running before

If something goes wrong, the backup is restored and the server is started again if it was running. If another server is running, the test start is skipped, because only one can run at a time.

An update needs free disk space for the backup plus another copy of the server, because undoing it unpacks the backup next to the current files. MSM checks this before it warns anyone.

**Available updates** are looked for once a day and listed on the **Overview** page. For a modpack server that's the pack and the mods you added yourself; otherwise the loader and all mods. Datapacks are always included. Only versions for your current Minecraft version count.

**Modpacks** from Modrinth and FTB are updated as a whole. The dialog first shows what changes:

- The pack's version of a mod replaces yours if you had updated or added it yourself. Other mods you added are kept.
- Pack mods you disabled stay disabled, and ones you removed stay removed.
- Config files you edited are kept if the pack didn't change them. If it did, the pack's version is used and yours is saved next to it with `.msm-old` added to the name.
- `server.properties`, player lists and the world are never replaced.

For FTB packs imported before MSM recorded the pack, choose the pack and installed version once under **Update version** → **Is this server from an FTB modpack?**

## Verified backups

A backup of a broken server is no use, so MSM checks every automatic and manual backup. It's marked **Verified** when:

- the server ran for at least 15 minutes, 10 of them after the backup, and didn't crash
- it crashed at most twice in the last day
- its mods and start files hadn't been changed since it was started, so they're known to work
- the whole backup file could be read back, and has a readable world in it

Otherwise the **Backups** page says what was wrong, and Discord too if the server was running. The newest verified backup is never rotated out, so a server that breaks unnoticed can't push out your last good copy. You're also warned when a server in use, or one that has crashed, has had no verified backup for 3 days (longer if its backups are less often than daily).

MSM doesn't start the backup itself to test it. The best test is still to restore one as a new server now and then.

## Cloud backups

MSM can copy verified backups to Proton Drive with [Proton's own command-line tool](https://proton.me/blog/proton-drive-cli). They're end-to-end encrypted.

1. Set a [dashboard password](#dashboard-password).
2. Open **Cloud backups**, choose **Connect Proton Drive** and sign in on Proton's page.
3. In the server's **Settings → Automation → Backups**, turn on **Upload to Proton Drive**.

Each automatic backup is uploaded to `MSM backups/<server>/` once it's verified. The newest 7 are kept unless you change that; older ones are deleted for good, but only if MSM uploaded them. A failed upload is tried 3 times before you're warned.

To copy a server that isn't in use, choose **Back up now** next to it in **Cloud backups**. It works with automatic uploads off too. You can also upload an existing backup from its menu. These don't have to be verified: MSM only checks that the file is complete and has a world, not that the server starts. They have their own limit of the same size, so they never replace automatic ones.

To restore one, choose **Add server → Backup**. This works on a new MSM too, after connecting it.

- **The login covers your whole Proton Drive**, and Proton has no way to limit it. It's stored in `~/.local/share/msm/cloud/` along with its key, so protect that folder and any copies of it.
- **Uploads can use all of your upload bandwidth**, which players may notice. Schedule backups for a quiet time.
- Without Docker, install [`proton-drive`](https://proton.me/download/drive/cli/index.html) 0.9.0, `gpg` and `pass` yourself.

## Sharing mods with players

Open the server's **⋮** menu, choose **Share mods with players** and turn sharing on. MSM works out what players need and gives you a join page link to send them:

- **What players get:** for Modrinth modpacks, the pack's client files (including client-only mods and configs) minus anything you removed from the server; plus mods you added to the server that Modrinth says are needed on clients. Server-only mods are left out. Jars that aren't on Modrinth are off by default — tick the ones players need. Any automatic choice can be overridden.
- **Prism Launcher (recommended):** the join page offers a ready-made instance. Players drag it into Prism and press Launch. On every launch, [packwiz-installer](https://packwiz.infra.link/) syncs the mods with the server — new mods are downloaded, removed ones deleted — and moves the instance to a new Minecraft or loader version when the server changes. The server is already in the multiplayer list.
- **Other launchers:** a `.mrpack` of the current mod list, for the Modrinth App and other launchers. It doesn't update itself; players download it again after changes.
- **Discord:** `/modpack` hands players the `.mrpack` (and the Prism instance when `public_url` is set) right in Discord. After a modpack or loader update, the bot announces it with the new `.mrpack` attached, so players on other launchers can just re-import it. Files over Discord's 10 MB bot limit are replaced by the join page link.

Mods on Modrinth are downloaded from Modrinth; MSM only serves the mod list, configs and jars that aren't on Modrinth. Anyone with the link can download the mods — **New link** replaces it (players then need to download the Prism instance again).

For players outside your network, MSM must be reachable from the internet. Rather than exposing the dashboard, give the player pages their own port and forward only that:

```toml
[web]
pack_port  = 8081                          # serves only /pack/… (join page and downloads)
public_url = "http://your.public.address:8081"
```

## Docker

The image bundles Java 8, 17, 21 and 25 (Temurin) so modpacks for any Minecraft version can run. Java 21 is the default; MSM picks the right one automatically for new servers and modpack imports, and you can choose any of them per instance in **Settings**.

The image is built on your machine from the cloned repository. The first build takes several minutes; later ones reuse most of it.

```bash
docker compose up -d --build
```

Then open `http://localhost:8080`.

To update, run this in the cloned repository:

```bash
git pull && docker compose up -d --build
```

- **Data:** everything lives in the `msm-data` volume, mounted at `/data`. MSM's data directory is `/data/msm` (config, instances, backups). When creating a server with the setup wizard, leave the directory blank, or use one under `/data` so it's kept in the volume.
- **Config:** set the [environment variables](#environment-variables) under `environment:` in `docker-compose.yml`, or put a `config.toml` at `/data/msm/config.toml` (`docker compose cp config.toml msm:/data/msm/config.toml`, then restart).
- **Time zone:** backup and restart schedules follow `TZ` in `docker-compose.yml`; containers use UTC without it.
- **Ports:** `8080` is the dashboard; each Minecraft instance's port must also be published. Add a line under `ports:` for every port your instances use.
- **Stopping:** on `docker stop` / `docker compose down`, MSM stops any running server with `stop` so the world is saved. MSM waits up to 3 minutes for the save; the compose file allows 3½ minutes (`stop_grace_period`), and with plain `docker run` pass `--stop-timeout 210`.
- **Bind mount instead of a volume:** the container runs as UID 1000, so the host directory must be writable by it: `mkdir data && sudo chown 1000:1000 data`, then use `./data:/data`.

## Homepage integration

MSM exposes `GET /api/homepage` for [Homepage](https://gethomepage.dev)'s `customapi` widget:

```json
{
  "status": "running",
  "server": "Survival SMP",
  "minecraft_version": "1.21.1",
  "players": 3,
  "tps": 19.98,
  "ram_mb": 6144,
  "cpu_pct": 12.5,
  "uptime_secs": 7260,
  "instances": [{ "name": "Survival SMP", "status": "running" }]
}
```

`status` is `starting`, `running`, `stopping` or `offline`; when nothing is running, `players` is `0` and the other active-server fields are `null`. If you set a [dashboard password](#dashboard-password), give Homepage the `api_token`.

**Docker labels:** the included `docker-compose.yml` already carries Homepage labels. If Homepage has [Docker discovery](https://gethomepage.dev/configs/docker/) enabled and shares a Docker network with MSM, the service appears automatically. Adjust `homepage.href` to the URL you open the dashboard at.

**services.yaml:** or add it manually:

```yaml
- Games:
    - Minecraft:
        icon: minecraft.png
        href: http://your-host:8080
        description: Minecraft Server Manager
        widget:
          type: customapi
          url: http://your-host:8080/api/homepage
          headers:
            Authorization: Bearer your-api-token   # only if you set a [web] password
          mappings:
            - field: status
              label: Status
            - field: players
              label: Players
            - field: tps
              label: TPS
              format: float
            - field: uptime_secs
              label: Uptime
              format: duration
```

To list every instance and its status instead, use `display: dynamic-list` with `mappings: { items: instances, name: name, label: status }`.

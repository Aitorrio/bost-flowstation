# Install & first-run setup (bost-flowstation)

Automated install for Raspberry Pi OS / Debian **arm64**, plus a web Setup wizard so the station comes up **without an SDR** and you finish configuration from the browser (no SSH required after install).

## One-command install

On the Pi:

```bash
curl -fsSL https://raw.githubusercontent.com/Aitorrio/bost-flowstation/main/contrib/install/install-bost.sh | sudo bash
```

Or from a local checkout of the `bost` branch:

```bash
sudo ./contrib/install/install-bost.sh
```

### What the script does

1. Installs build tools + SoapySDR tools/libs (and Lime modules if available in apt).
2. Clones or updates `/opt/bost-flowstation` (branch `main` by default; set `BOST_BRANCH=beta` for the preview channel), unless `BOST_SRC` points at an existing tree. Updates use `git fetch` + `reset --hard` (same idea as dashboard OTA) and set `[dashboard] ota_channel = "installed"`, so the dashboard update follows the installed repository and branch (`BOST_REPO` / `BOST_BRANCH`, forks included).
3. Builds `bluestation-bs` with Cargo and installs it to `/usr/local/bin/bluestation-bs`.
4. Writes `/etc/flowstation/config.toml` if missing, with:
   - `phy_io.backend = "None"` (web always starts)
   - `[dashboard]` ports from the installer preset (**standard** `:80`→`:443` or **high** HTTPS `:8443` only), login `admin` / `1234`
   - `service_name = "bluestation-bs"`
   - sibling `config.toml.fallback` and `setup.json` (`setup_complete=false`)
5. Installs `bost-setup-helper.sh` + a sudoers drop-in (allowlisted actions only).
6. Installs NetworkManager drop-in `bost-wifi.conf` (Wi-Fi powersave off) when NM is present.
7. Enables and starts `bluestation-bs.service`.

### Wi-Fi resilience (Raspberry Pi)

Stations that reach the dashboard only over Wi-Fi can look “dead” when the association drops (GUI unreachable, radio still in LST) even though Bost is running. Install applies `/etc/NetworkManager/conf.d/bost-wifi.conf` (`wifi.powersave=2`). The dashboard also:

- sets `autoconnect` + disables per-profile powersave when you Connect;
- uses `connection down` for Disconnect (does not inhibit NM autoconnect);
- runs a light watchdog that re-ups a saved profile if the link stays down while Wi-Fi radio is on.

Check on the Pi:

```bash
iw dev wlan0 get power_save
nmcli -f connection.autoconnect,802-11-wireless.powersave connection show <ssid>
```

If you installed before this drop-in existed, **OTA to v0.2.3+** (or restart the service after updating the tree) installs it automatically when the unit runs as root. Manual fallback:

```bash
sudo install -m 644 /opt/bost-flowstation/contrib/install/networkmanager/bost-wifi.conf \
  /etc/NetworkManager/conf.d/bost-wifi.conf
sudo systemctl reload NetworkManager
```

### Useful environment variables

| Variable | Meaning |
|---|---|
| `BOST_SRC` | Existing source tree (skip clone) |
| `BOST_BRANCH` | Git branch (default `main`; use `beta` for previews) |
| `BOST_REPO` | Git URL |
| `BOST_FORCE_CLEAN=1` | Delete `/opt/bost-flowstation` and re-clone (keeps `/etc/flowstation`) |
| `BOST_SKIP_BUILD=1` | Reuse an already-built `target/release/bluestation-bs` |
| `BOST_SERVICE_USER` | User for rustup/build (default `bts`) |
| `BOST_DASH_PORTS` | `standard` (HTTP 80 → HTTPS 443) or `high` (HTTPS 8443 only). Prompted on a TTY when unset; only applies to **new** configs |

## First login

The Setup wizard starts with the station language. It is stored as `[dashboard] language` and is the default for the dashboard and the login page; a browser that picked its own language in the menu keeps it, and without a station language the browser language is used (English when the dashboard has no strings for it). The update notes in System → OTA come from `CHANGELOG_en.md` for every station language except Spanish (`CHANGELOG.md`).

1. Open the URL printed by the installer:
   - **Standard:** `https://<pi-ip>/` (or `http://<pi-ip>/` — redirects to HTTPS)
   - **High port:** `https://<pi-ip>:8443/`
2. Log in with `admin` / `1234` (change password in System → Panel access when convenient)
3. The **Setup** wizard appears if `setup.json` has `setup_complete=false`
4. Steps: welcome → SDR scan / install driver (SXceiver / Lime / µCell / USRP) → frequency → Brew server: simple set-up (or skip) → enable RF + restart → ensure systemd autostart → finish

**Brew server: simple set-up.** Enter the Brew server (name, port, TLS) and your Brew login and press Connect. With "Telemetry and control automatic" on (the default) nothing else is entered: a Brew server that supports it (brew-server 2.0.11 or newer) tells the station at the Brew login where its telemetry and control channels are, and the station connects there with the Brew login. The step shows Brew, telemetry and control as they connect, or why one does not (the server names no address, or your login is not released for it). With the "Fleet Control" switch set, Fleet Control goes on by itself once all three are connected; it stays off otherwise and can be switched on later on the Infrastructure page. A new installation already has both links on automatic (`[telemetry]` / `[command]` `automatic = true`); they connect nowhere until a Brew login over TLS is entered and the server names an address for it.

You can switch presets later under **System → Panel access → Dashboard ports** (applies config and restarts the service). Existing installs keep their current ports until you change them.

## Packet data (WAP / SNDCP)

To let a WAP-capable radio browse a live status page over packet data, see
[wap-setup.md](wap-setup.md). It is off unless you add the `[cell_info.wap_ip]`
section to `config.toml`.

## Degraded boot (no SDR)

If `backend = "None"` or SoapySDR open fails, the process **keeps running**. The dashboard exposes RF state in `/api/system` (`rf_status`: `online` | `offline` | `error` | `starting`) and shows a banner when RF is not online.

## Privileged helper

The dashboard never runs free-form shell. Driver install and systemd ensure go through:

`/usr/local/sbin/bost-setup-helper.sh`

Allowed actions: `install-driver sx|lime|mucell|uhd|pluto`, `enable-service`, `restart-service`.

**Pluto (`pluto`):** builds SoapyPlutoSDR with timestamped streaming from [pgreenland/SoapyPlutoSDR](https://github.com/pgreenland/SoapyPlutoSDR) (branch `sdr_gadget_timestamping`) in `/opt/SoapyPlutoSDR` (deps `libiio-dev`, `libad9361-dev`, `libusb-1.0-0-dev`). Override with `BOST_PLUTO_GIT` / `BOST_PLUTO_BRANCH` / `BOST_PLUTO_DIR`. Installed on demand like the other drivers (Setup wizard → Install Pluto); the installer does not build it. Device string: `driver=plutosdr`, over the network `driver=plutosdr,uri=ip:192.168.2.1`.

**SXceiver (`sx`):** clones and builds [tejeez/sxxcvr](https://github.com/tejeez/sxxcvr) into `/opt/sxxcvr` (SoapySX module), then `ldconfig`. Override with `BOST_SOAPY_SX_DIR` / `BOST_SOAPY_SX_GIT` if needed. Hardware must be stacked on the Pi HAT for `SoapySDRUtil --find` / `--probe=driver=sx` to see it.

**µCell (`mucell`):** clones and builds [Jankyneering/mu-cell-bb-drivers](https://github.com/Jankyneering/mu-cell-bb-drivers) into `/opt/mu-cell-bb-drivers` (SoapyMuCell module + `mu-cell-bb_raspberrypi` device-tree overlay). Override with `BOST_MUCELL_DIR` / `BOST_MUCELL_GIT`. The overlay is only read at boot, so a successful install prints `NEED_REBOOT`; the wizard applies `device = "driver=mucell"` and offers a host reboot via `POST /api/system/reboot`. Same gain stages as SXceiver (`dac`/`mixer`, `lna`/`pga`).

## Updating an existing Pi carefully

If a cell is already on air, prefer a maintenance window:

```bash
export BOST_SRC=/path/to/checkout   # optional
sudo BOST_SKIP_BUILD=0 ./contrib/install/install-bost.sh
```

The script **does not overwrite** an existing `/etc/flowstation/config.toml`. To force wizard again, set `"setup_complete": false` in `/etc/flowstation/setup.json`.

## Station backup & profile packs

| Format | Where | Contents | Restart |
|--------|--------|----------|---------|
| `.bptbs` | **System → Backup** | Live config, profiles, setup/fallback, sibling TOMLs, Wi-Fi SSIDs+PSKs | Yes (import) |
| `.ptbs` | **Config → TMO profiles** | Cell/Brew profile tree only | No |

On station import the destination **OTA channel** is preserved; invalid `source_dir` from another machine is scrubbed. Wi-Fi networks are merged by SSID (existing PSKs updated; nothing deleted). Prefer a maintenance window before importing `.bptbs` onto a live cell.

## Upgrading from v0.2.x to v0.3.0

1. Prefer **System → Update** on the dashboard (channel **Estable**), or re-run `install-bost.sh` on the Pi.
2. After restart, open **`https://<pi-ip>/`** (or `:8443` if you use the high-port preset). Boot only migrates purely legacy `[dashboard] port = 8080` **without** `https_port` → `80` + `https_port = 443`; configs that already set `https_port` are left alone.
3. LST voice needs the tetra-codec linked build; if missing, OTA offers a codec rebuild.
4. Existing Cell/Brew profiles and whitelist entries are kept (config.toml is not wiped by the installer).

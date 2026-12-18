# Optional native telemetry reports

## Choosing a mode

Open **Infrastructure → Telemetry**. Changes take effect when you save.

- **Off** stops the telemetry connection and keeps saved manual settings.
  An absent `[telemetry]` section also leaves the link off.
- **Automatic** uses the station's active HamTetra Brew profile. The panel
  shows the destination before you save. The station connects to
  `wss://core.hamtetra.pt:443/` using the system trust store and its full
  Brew login. The password stays in the Brew profile. The telemetry form
  never receives a copy of it.
- **Manual** uses a separate receiver and its own credentials. Existing
  configurations with a host and port keep their previous behaviour.

To select Automatic in a configuration file, use

```toml
[telemetry]
automatic = true
```

The station must run in BS mode with Brew TLS enabled, a valid station ID
and password, the exact HamTetra Core host and all cells on the same
network. Changing to an incompatible profile suspends the link until the
profile is eligible again. A recovery boot also suppresses automatic
telemetry. Saved manual settings, including a custom CA, cannot override
the automatic destination or affect its TLS verification.

Automatic enables the three reports below and sends station and RF health,
cell and radio status (including radio IDs), group membership and group
activity. It excludes voice, SDS, position reports, individual call events,
driver details and unrecognised sensor labels. Selecting Off sets
`enabled = false`. Switching back to Manual uses the saved manual fields.

## Manual receiver

The existing `[telemetry]` link sends JSON events in WebSocket binary messages
using `bluestation-telemetry-v2`. Enable each extension only if the receiver
supports it. These options work independently and default to `false`.

```toml
[telemetry]
host = "telemetry.example.net"
port = 443
use_tls = true
# Set the username and password provided by your telemetry operator if required.
radio_state_snapshot = true
report_link_latency = true
report_system_resources = true
```

The telemetry connection uses its own credentials and connects to `/`. The
optional `ca_cert` setting uses the existing TLS trust configuration. Bind events
to the authenticated connection when receiving reports from multiple stations.

## Radio and control-channel snapshots

`RadioStateSnapshot` reports attached radios from local mobility management.
`CellControlSnapshot` reports the common-control slots assigned by the cell's
running scheduler. An empty list means the station explicitly reported no
registered radios or no MCCH slots on that cell, respectively.

```json
{"RadioStateSnapshot":{"cell":0,"generation":2,"radios":[{"issi":1234567,"energy_saving_mode":1,"rssi_dbfs":-33.5,"last_uplink_age_ms":1500,"authenticated":null,"registration_encrypted":false}]}}
{"CellControlSnapshot":{"cell":0,"generation":2,"mcch_slots":[{"carrier_num":1527,"ts":1}]}}
```

Snapshots are emitted about every five seconds and refreshed after the
telemetry link reconnects. Radio registration changes can trigger an earlier
report, coalesced over 200 ms. `generation` is scoped to the running station
process. Treat old data as stale after loss of the link. Identity for each slot
is station, cell, carrier and one-based timeslot. The scheduler assignment does
not measure RF power or verify that packets went out on the air.

`energy_saving_mode` is the mode granted by the cell (0 is StayAlive; 1–7 are
energy groups). `last_uplink_age_ms` is the elapsed time since the latest
accepted registration or observed uplink in the local state. Use `MsRssi`
observations separately for when a new signal measurement was received.
`rssi_dbfs` is relative to digital full scale. Registration encryption reflects
the decision retained for an accepted registration. It is separate from
observing encrypted traffic. A missing registration decision is `null`, and
the `authenticated` field remains `null` pending registration-scoped proof.

## Telemetry link latency

```json
{"TelemetryLinkLatency":{"rtt_ms":47,"source":"station_websocket_ping_pong"}}
```

The station measures round-trip time from a matched Ping/Pong on the current
telemetry WebSocket using its monotonic clock. With this option the link sends a
heartbeat every two seconds using the existing heartbeat mechanism. No fresh
reply for about three seconds yields `rtt_ms: null`, which clears the previous
reading. Clear readings when the connection ends. This measures the WebSocket
path, including local scheduling (the worker polls every 20 ms while enabled
and connected), and does not measure RF or one-way latency.

## Host resources

```json
{"SysResourceSnapshot":{"generation":2,"cpu_logical_cores":4,"cpu_busy_percent":25.0,"memory_total_bytes":8000000000,"memory_available_bytes":6000000000,"board_model":"Raspberry Pi 5 Model B Rev 1.0","memory_installed_bytes":8589934592}}
```

The station samples bounded Linux kernel files off the RF thread, about every
two seconds. The first CPU reading after a reconnect, a CPU-count change or a
counter reset can have an unknown busy percentage. Usable memory and available
memory come from Linux `MemTotal` and `MemAvailable`. Nominal installed capacity
is separate and obtained only from a supported Raspberry Pi DeviceTree revision.
The report includes neither the board serial number nor the revision code. Missing
or unsupported values remain `null`. Expire this report independently of RF and
latency.

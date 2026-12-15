# Changelog — Bost FlowStation → PTBS (English)

Operator notes. English version of [`CHANGELOG.md`](CHANGELOG.md) (Spanish), which the dashboard OTA reads and shows the sections after your current version from. Both files carry the same entries.

## Unreleased — Temporary disabling of radios; guests and own radios in one group on a station with its own MCC/MNC; a guest's call stays in its network; a handover while transmitting is no longer a station warning; retransmission warnings on Telegram limited; a Brew server update is one Telegram message instead of "offline", with a tile in the menu; RX alignment: receive levels in dBm and as S value from a measured table; "Apply & Restart" no longer puts the first-boot settings back; a signed-off radio is no longer asked at every presence check; SDS log keeps umlauts, German dashboard complete, English texts proofread

- **Fix: umlauts and accents were missing in the SDS log.** A text such as "Gerät" showed as "Gert", because the log kept plain ASCII only. The log now reads the text coding scheme of the message (ETSI TS 100 392-2 table 29.29: Latin 1, ISO 8859-15, UCS-2) and skips the time stamp when the message carries one (table 29.28). The radios always received the right text; only the display on the station was wrong. Texts in the 7-bit alphabet are shown as before.
- **Replies the station sends itself keep their special characters** (for example "°" in the host temperature): every Latin 1 character is sent as one character.
- **German dashboard complete.** 1168 texts had no German translation and were shown in English; all of them are translated now, and the page counter under the logs and the key count on the Security page follow the language. 31 older German texts were corrected or brought in line with the English ones ("Funkgeräte" and "Rufe" instead of "Radios" and "Anrufe", "Notruf" instead of "Notfall", informal address everywhere).
- **English texts proofread.** 19 corrections: four Spanish texts that sat in the English table ("Inicio", "Apagado", "Sin conexión con BS", "BS sin respuesta") are English now and stay Spanish in the Spanish dashboard; one spelling for "neighbour" and "centre"; small grammar fixes.
- **Fix: a radio signed off by the presence check was asked again at every check, for ever.** It was signed off correctly, but the station kept sending it a registration command about once a minute; with the radio switched off every command went unanswered and left a retransmission warning. Now a signed-off radio is still asked for 10 minutes, so a radio that was only out of coverage for a moment is registered again with its groups as soon as it answers (within its registered area a radio does not register by itself, TS 100 392-2 clause 18.3.4.7.1a), and is then left alone. After that it is back as soon as it registers (switched on, back in coverage) or the station hears it transmit.
- **No warning for these follow-up checks.** A missing answer from a radio that is already signed off is logged as information only, no retransmission warnings.

- **Fix: after Setup, "Apply & Restart" reset frequency, duplex, MCC/MNC and set the SDR backend to None.** The Cell profile "Default" was taken once from the config the station had when the dashboard was first opened, which on a new installation is the installer's first-boot config. Setup, the Config page and the Security page change only `config.toml`, so the profile kept the first-boot values, and **Apply & Restart** (Home "Quick profiles" or Config) wrote them back. The selected Cell profile and Brew selection now follow the live config: when `config.toml` was saved after the profile, the profile is taken from it again. A profile you edited on its sheet after the last config save is still applied as edited.
- Stations that already have the stale profile are fixed on the next opening of the dashboard; nothing to do by hand.

- **A measuring table per cell turns dBFS into dBm.** New card **RX alignment (dBm)** on the RF page. Feed a continuous TETRA test signal of a known level into the RX input of the SDR (transmitter on a dummy load, after a warm-up of about 25 minutes; the level is the mean power in the channel, so it needs a vector signal generator), enter the level and press **Take over**: the station stores it with what it measures at that moment (mean of about one second on the main carrier, with how much it moved). Repeat in 1 dB steps (5 dB steps work, with less to say between the points; the card says so). From two points on the card and the radio list show levels in dBm with the S value (above 30 MHz, IARU Region 1: S9 = -93 dBm, 6 dB per S unit), for example `-85.0 dBm · S9 + 8 dB`. Between the points the station interpolates linearly; outside the measured range the outermost line is continued and the value is marked with `≈`.
- **The table belongs to the receive settings it was measured at.** Frequency, device, antenna, sample rate and RX gain are part of it: after a change the table no longer applies, the card says so and everything shows dBFS again until a table for the new settings exists. A change of hardware in front of the SDR (cable, filter, preamplifier, another unit of the same type) cannot be detected: measure again after it. Several tables per cell, export and import as CSV; an imported file marked `kind: type` is a table of the device type that was not measured on this device and its values are marked `≈`.
- **One correction value for everything in front of the SDR.** The table is measured at the input of the SDR. Duplexer, cables, filters and a preamplifier go into one value in dB per cell (**Correction in front of the SDR**); with it the level is the one at the point the value was measured to, and the display says which it is.
- **The server gets the level in dBm too.** New Brew extension `rssi-dbm` (listed under Server features): to a server that offers it, the RSSI message carries `rssi_dbm` next to `rssi_dbfs` (plus `dbm_cont`, `dbm_ant`, `dbm_type` when they apply). brew-server shows it from 2.0.6 on. A server without it gets exactly what it got before.
- **Nothing is estimated from data sheets or gains.** Without a valid table levels stay in dBFS. Where a table applies it comes first; the calibrated one-point estimate (`FLOWSTATION_RSSI_REFERENCE_*`, #127) is only used where no table applies. The spectrum stays in dBFS (a table measured with a TETRA signal in the channel says nothing about a single FFT bin).
- Tables are kept in `<config>.rx-levels.json`. Where the arithmetic lives: `tetra_core::rx_level` (`convert`, `s_value`), on the page `rxlConvert` and `rxlS`.
- Tested and in use on our network since 3 December 2026, merged now. Screenshots in the README (RX alignment).

- **A planned update or restart of the Brew server is no longer reported as an outage.** A server that supports it (extension `server-notice`, brew-server from 2.0.5 updated with its `update.sh` or the button on its dashboard) tells the station when an update starts, when it restarts and when it is back. The Telegram bot then posts one message "Brew server update is running" with the two versions, and edits that same message: "restarting", then "update finished" with begin, end and how long the connection was down. The usual "Brew backhaul disconnected / connected" pair and the "Station error" lines about the lost connection are left out for that restart. If the server does not come back within 10 minutes the message says so and the ordinary outage alert follows. A failed or rolled-back update is said as well. It belongs to the "Brew backhaul up/down" alerts (`alert_backhaul`).
- **The new messages are in the station's language** (`[dashboard] language`: en, de, es, fr, pt, ro, hu, zh; English when none is set). The other bot messages stay as they are.
- **Dashboard: tile in the menu while the Brew server is updated.** Below the "Update available" badge: "Brew server update in progress" with the versions, "restarting", and for one minute the result.
- **Fix: "Brew backhaul connected" on Telegram after a short interruption.** When the server was back within `backhaul_hysteresis_secs`, "disconnected" was sent but never "connected".
- A server restarted in another way (`docker restart`, a crash) and servers without the extension are reported as before.
- **`[security] swmi_initiated_ciphering = true` (opt-in).** On a class 2 cell, a radio that advertises SCK capability but registers with cipher control off is ciphered by the network anyway: its D-LOCATION UPDATE ACCEPT carries the cell's ciphering parameters (KSG, SCKN) and the downlink switches to the SCK after the accept is acknowledged. Off by default and taken only by radios that registered clear (observed with Hytera PT580H, which never requests ciphering itself), so Motorola terminals, which request it themselves, never see the element. A radio that does not send an encrypted uplink within 20 s is returned to clear and not retried until its next ITSI attach.
- **TEA set B key stream generators (TEA5–TEA7).** The set B generators of ETSI TS 104 053-2 (TEA5, TEA6, TEA7 — 192-bit keys, Rijndael-256 based) and the Rijndael-256 primitive they use are implemented and checked against the specification, and registered as KSG numbers 4–6. The cell does not offer them yet: the class-2/3 air interface for set B (the 192-bit SCKX, the 80-bit IV with carrier/LA/colour code/PDU counter, address encryption and K2 authentication, TS 100 392-7 V4.1.1) is not wired, so the security page lists TEA5–TEA7 as unavailable.
- **Stun and unstun a radio from the Brew server.** With a server offering `ms-disable`, the station sends D-DISABLE (temporary only) or D-ENABLE (TS 100 392-7 clause 5.4), tells the server what the radio answered (U-DISABLE STATUS) and serves no calls, SDS or status from a disabled radio (location reports still pass). The command is not authenticated. Not yet tested on air.
- **Station with an MCC/MNC the Brew server has no link for: its groups and the server's are one.** A station may broadcast another MCC/MNC than its Brew server (for example 901/1234 on a server of 901/9999). The server has no link for that network and treats it as its own. The station kept the two apart: a radio of the server's network that migrated onto the cell got an address of its own ((V)GSSI) for "its" group 9, the cell's own radios listened on GSSI 9, so in a call only one of the two heard it, and a group call from the server was dropped when no migrated radio had the group ("not this cell's network, dropped" in the log). On such a station group 9 of the server's network and group 9 of the cell are now one group: the migrated radio gets the cell's GSSI 9 as its (V)GSSI (TS 100 392-2 clause 16.8.7; the visited network chooses the value, EN 300 392-1 clause 7.2.2), and calls from the server go out on it, with any server version. Both kinds of radios hear each other and the network, and both can talk. A network the server links to (for example TetraPack) stays apart as before. A radio registered before the update gets the new address when it registers again (it does so after the restart). Not yet validated on air.
- **A guest calling its home group: the call stays in its network.** A radio of another network registered here as a guest (migration) names the network when it calls one of its home groups. The station looked only at the group number, so the call ran in this cell's group of the same number and went to the Brew server as a group of this network. Now it runs on the address the guest has for that group ((V)GSSI) and goes to the server as that network's group; a call to a group of another network that nobody here has is refused (TS 100 392-2 clause 14.2.3). Only with Multi Network on. Found in the code, not seen on air.
- **A handover while transmitting is no longer a station warning.** When a radio that is talking moves to another station (for example an announced type 3 cell change), the station it leaves ends its over as before, but logs it as information ("talker left the cell (handover)") instead of the warning "UL inactivity timeout", and it no longer reaches Telegram as a station warning. An over that breaks off without a handover is still a warning.
- **Telegram: one retransmission warning per radio every 10 minutes.** A radio that cannot be reached (switched off, out of coverage or being programmed) answers no presence check, and each one put the warning "exhausted retransmissions" on Telegram, with `presence_check_secs = 30` one a minute. Now at most one per radio every 10 minutes reaches Telegram; the log still has them all.
- **Dashboard and JSON telemetry: optional RSSI estimate in dBm.** A measured one-point reference for a fixed single-cell receive path can show dBm in the existing RSSI column and add optional fields to JSON telemetry. dBFS remains the default. See [the reference guide](Docs/rssi-reference.md).
- **Optional native telemetry reports.** Stations can send radio and MCCH snapshots, WebSocket round-trip latency and host CPU and memory figures to a compatible receiver. See [the telemetry guide](Docs/native-telemetry.md).

## v0.8.0 — Status, emergency and SC3 security, System page

- **Dashboard: warning when the presence check is on.** After every login the dashboard checks whether the presence check runs on any cell (running station or saved config). If it does, it warns that the check causes trouble with many radios and strongly recommends switching it off: "Switch off now" sets it to 0 on every cell and reads the result back. Keeping it on needs a confirmation that errors can occur and that the check is the first thing to switch off then. The warning also says what switching it off means: a radio that loses the connection without signing off stays active until the next periodic registration check signs it off (interval from `periodic_registration_secs`, shown in hours or minutes). The answer is stored (`setup.json`), so the warning does not come again. In all dashboard languages.
- **System page: CPU name on the Raspberry Pi.** On top of PR #120 (`lscpu` for ARM64 hosts without `model name`), the page now names the board, the core and the highest clock, for example "Raspberry Pi 4 Model B Rev 1.4 · Cortex-A72 · 1.8 GHz"; `lscpu` is asked once, only for a core the station does not know itself.
- **System page: CPU clock and power supply.** New rows: the clock now and the highest clock, and on a Raspberry Pi what the firmware reports about the supply (`vcgencmd get_throttled`): under-voltage, clock capped, throttled or temperature limit, now (red) or since start (orange), else OK.
- **More values from a Raspberry Pi 4.** The Pi 4 has no power chip like the Pi 5, but its firmware reports the core voltage and three SDRAM voltages (`vcgencmd measure_volts`); they now appear under Host hardware sensors. New labels in all dashboard languages; seen on a Raspberry Pi 4.
- **SC3: a radio no longer goes deaf after one lost acknowledgement.** Each authentication gives the radio a new key (DCK). When the radio's acknowledgement of the registration accept got lost on air, the station kept the old key while the radio already used the new one; from then on neither understood the other (talkgroup change and PTT did nothing) until the radio was switched off and on. The station now takes the new key after the last repeat of the accept, as EN 300 392-7 clause 4.5.5.1 says.
- **The presence check no longer gives every radio a new key.** With `presence_check_secs` set, every answer to the presence check was authenticated again, so an SC3 radio got a new key every 30 seconds. A radio that answers encrypted under its current key is now authenticated again only after the periodic registration interval (`periodic_registration_secs`, default one hour).
- **SC1 with K.** The accept of an authenticated registration now carries the authentication result, as with SC3 (EN 300 392-7 clause A.7.1). A radio that challenges the station itself while registering (an MTP850Ex showed "authentication failure") is now answered both ways and registered; with `mutual_authentication = false` it got no answer at all. With `authentication = "required"` the cell now also broadcasts "authentication required".
- **SC3: registration without encryption.** A radio that tries to register in clear on an SC3 cell is now refused with "ciphering required" (EN 300 392-7 clause 6.7.4), so it can retry encrypted, instead of "requested cipher key type not available". These four changes are simulated, not yet tested on air.
- **Group call: the local radios hear each other again after a network talker.** When somebody on the network (Brew) had talked in a group call and a radio of this station keyed up during the hang time, the other radios here showed the call but heard nothing; the voice only went to the network. The station now hands the channel back to its own radios as soon as a local radio gets the floor. Seen with an MTM5400 and an MTP850 on one station; simulated, not yet tested on air.
- **Text messages are no longer lost while the Brew server is away.** A text SDS a radio sent to the network while the Brew link was down was dropped, and the radio got no failure. The station now keeps such text messages (at most 200, each for 30 minutes) and sends them when the link is back, in the order they were sent. Only text is kept (simple text and SDS-TL text messages, TS 100 392-2 V3.10.1, 29.4.3.9); positions, status and delivery reports are not sent late. A Brew server that offers `sds-time` (brew-server 1.22.25) also gets the time the station received each message and shows it in its SDS log.
- **Emergency calls from the network reach the radios as emergency calls.** A network group call with priority 15 (for example the SOS of an app on the Brew server) went out on the air with priority 0 in its D-SETUP, so the radios did not show it as an emergency. The D-SETUP now carries the network's priority (TS 100 392-2 V3.10.1, 14.8.12, table 14.46).
- **Emergency calls of a radio reach the network as emergency calls.** The station sent the GROUP_TX of a local call always with priority 0, so the server, the apps and the other stations did not see an emergency call. It now carries the call's priority (15 for an emergency).
- **Clear emergency also ends the emergency call.** The control channel command (and the dashboard button) only cleared the alarm; it now also releases that radio's running emergency call with D-RELEASE "SwMI requested disconnection" (14.5.2.3.2, 14.8.18), so the group is free again. It does not change the emergency mode in the radio itself: the radio may transmit again. The Brew server uses it from version 1.22.24 with "End emergency".
- **Ending the emergency at the radio ends the emergency.** When the user ends the emergency at the radio during its emergency call, the radio, owner of the call, releases it with U-DISCONNECT "user requested disconnection" (TS 100 392-2 V3.10.1, 14.5.2.3.1; seen on a Motorola MTP6650). The station then clears that radio's alarm at once, without waiting for `clear_timeout_secs`, and tells a Brew server that offers `emergency-end` (brew-server 1.22.27), which stops showing the radio as an emergency. No ETSI message says "emergency over": if the radio leaves its emergency mode outside a call, the station does not learn of it.
- **A status stays a status.** A pre-coded status a radio sent (U-STATUS) to a radio on another station arrived there as short data (D-SDS-DATA with 16 bits), which radios show differently or not at all. With a Brew server that offers `status-msg` (brew-server 1.22.29) it now arrives as D-STATUS (TS 100 392-2 V3.10.1, 14.7.1.11), also between the cells of one station. Other servers get the same 16 bits as before.
- **Status to a group.** A status addressed to a group was not delivered to the members on the same station. They now get it as one D-STATUS to the group.
- **Status acknowledgement.** The station answers (`[status] ack`, on by default) a radio's status as the TETRA Interoperability Profile describes it (TCCA TTR 001-01, 11.2 table 11 and 11.3): FE00 "General status acknowledgement" once the called radio acknowledged the status on layer 2, FE05 "Destination not reachable" when it did not or when nobody has that address. A status to a group and an emergency request are acknowledged at once by the cell that received them. The answer comes from the called address and is itself never answered. On by default; if your radios show these values as an incoming status, switch it off with `[status]` `ack = false` or in Fleet Control of the Brew server (edit the station, *Status at the station*).

## v0.7.1 — Group talkers and the top bar on the iPhone

- **Installed app on the iPhone: top bar and status bar area in one colour, sharp from the start.** In the dashboard installed on the iPhone (Add to Home Screen) the top bar was blurred until the menu had been opened, and afterwards a darker strip stayed behind the status bar. iOS tints that strip with the page background, or with a fixed or sticky bar at the top edge, and blurs softly while there is none. On phones and in the installed app the top bar now has the colour of the page, is fixed at the top edge and has no backdrop filter, and the status bar area is filled in the same colour from the first paint. On a desktop browser nothing changes.
- **Groups: only the listed radios talk.** The Brew server can give a group a list of ISSIs that talk (`talk_issis` in the `group-access` table): every admitted radio hears the group, and only the listed ones get the floor. The station refuses the call set-up or the request to talk of any other radio with D-TX GRANTED "transmission not granted" (TS 100 392-2 V3.10.1, 14.5.2.2.1 b), table 14.80), also on local calls. Emergency calls always pass. Without the list nothing changes; the Brew server has to send it.

## v0.7.0 — Group SDS, live SDR switch and call fixes

- **Presence check off by default, with a field on the Config page.** The presence check sends every radio that was silent for `presence_check_secs` a D-LOCATION UPDATE COMMAND (TS 100 392-2 clause 16.4.3) and the radio registers again. It ran every 30 seconds on every station that did not set the value. Some radios show that as a short loss of signal or a new registration at every check (reported with a Hytera Z1p and a Motorola MTP3350). A station without `presence_check_secs` in its config now runs no presence check; a radio that disappears without switching off then stays listed until the periodic registration runs out. **Stations that relied on the old default set the value themselves** (30 for the old behaviour). The value is on the Config page with the cell timers ("Presence check (s)", 0 = off, 5 to 3600) with an info text, and as before on the Infrastructure page, which now takes the same range (it accepted up to 86400 although the station reads at most 3600). The info text names clause 16.4.3 (it said 16.4.4). The check itself is unchanged.
- **Text messages (SDS) to a talkgroup reach the other stations (Brew `group-sds`).** An SDS a radio sent to a talkgroup stayed on its station whenever another radio of the group was there; it went to the Brew server only when nobody local was in the group. And an SDS for a talkgroup that came from the server was dropped ("dest ISSI not registered"), because only individual destinations were accepted. Towards a Brew server that offers `group-sds` the station now also sends the server a group SDS it delivered to its own radios, once, and the server passes it to every other station with radios of that group. An SDS for a talkgroup arriving from any Brew server is sent on air when the group has radios here (on a station with several cells: on the cells where they are) and reported to the server; with no radio of the group it is dropped without a report, as before. `[brew] feature_sds_enabled`, `whitelisted_ssis` and `local_ssi_ranges` apply as for every SDS over Brew. The extension has no message of its own (the SDS travels as `SHORT_TRANSFER` + `SDS_TRANSFER`), and servers that do not offer it get what they always got. "group-sds" is listed among the server features on the Infrastructure page. Simulated with 10 stations and 30 radios; not tested on air. The station names `group-sds` in its capabilities (`BTS_INFO`), so the server's dashboard shows which stations take group SDS.
- **Links to the server come back by themselves after a server outage.** When the Brew server's host went away while a station was connecting (reboot, network gone: the connection is accepted and then nothing answers), the station waited for the answer to the WebSocket upgrade without a time limit. The telemetry and control links then never reconnected, the station stayed "offline" in Fleet Control although it was running, and only restarting the station service helped; the Brew link could hang the same way. The upgrade (TLS handshake included) now has 10 s; after that the attempt fails and is repeated every 15 s as before. Tested with the real station and server processes and a relay that swallows the traffic for 60 s: the old version stayed offline, the new one was back 14 s after the server.
- **Brew voice jitter: a warning only for repeated dropouts or really high jitter.** The playout buffer counted running empty at the end of every over, when the server's GROUP_IDLE came after the last voice packet, and at every pause in an individual call, as an underrun. A single underrun was enough for the warning "BrewEntity: high jitter", which also went out by Telegram, even at 4 ms of jitter. An empty buffer now counts as a dropout only when voice resumes within 1 s; later it is a new over and counts neither for the warning nor for deepening the buffer. One or two dropouts in a call are logged at info ("voice dropout"); the warning comes with the third dropout in the same call ("repeated voice dropouts") or when the buffer depth reaches 8 frames ("high jitter"), and names the talker's ISSI and the GSSI. Each network talker gives at most one warning every 10 min; the lines in between stay at info, so a bad link gives one Telegram message per conversation. Jitter (`jitter_ms`) is now measured against the nearest speech cadence (one 56.67 ms TDMA frame, 60 ms, and the frame-18 gap), so a clean stream reads about 0 ms instead of 3.3 ms, and a pause between overs no longer inflates it. No change to the Brew protocol or the air interface.
- **No "blk2_stolen" warning at every PTT release.** When a radio releases the PTT, the first half of its last slot says that the second half is stolen too. The station kept that note until the next burst on the timeslot and then logged "blk2_stolen set when receiving block1, resetting" (or "… on non-traffic burst"), which also went out by Telegram at every PTT release. The note holds for its own slot only (TS 100 392-2 clause 23.8.4.1.4); it is now tied to that slot and dropped afterwards, so the warning no longer appears. Calls were not affected.
- **Group call end: the D-RELEASE on the traffic channel sends the radios to the control channel (Motorola MTP700).** A group call ends with a D-RELEASE on the MCCH and a copy for the radios on the traffic channel. A Motorola MTP700 (firmware R03) that received that copy showed "no service" about 10 s later, after every group call, and stayed away until it was switched off and on; on the original FlowStation, which sends no copy on the traffic channel, it works. The copy now carries a channel allocation with "timeslot assigned" 0000, which tells the radios to go to their common control channel (TS 100 392-2 clauses 21.5.2 and 23.5.4.3.2; the call control accepts the change for a D-RELEASE, clauses 23.5.4.2.3 and 14.5.2.3). After the hangtime the copy also goes out as ordinary signalling (SCH/F) instead of on a stolen slot, because the channel is in signalling mode then and stealing only exists in traffic mode (clauses 19.4.4 and 19.4.3.2); the channel is closed after it has gone out. Field tests 2026-11-28: the MTP700 stays in service, an MTP6650 behaves as before (calls, listening, presence check). Not tested on air: Sepura and Miura radios, and a call that ends while somebody is talking (the copy is then still stolen, now with the same channel allocation).
- **No "UL inactivity timeout" warning when nobody talks locally.** During a network talker's over a stray burst on the uplink of the traffic channel counted as speech, and 3 s later the station logged the warning "UL inactivity timeout … sending notification to CMCE", which also went out by Telegram. Call control already ignored it (no local talker) and the call went on. The line is now logged at debug; the warning only comes when a local talker is really gone and the station takes the floor away or releases the call.
- **Group change of a radio dropped by the presence check.** A radio that did not answer the presence check is deregistered, but still believes it is registered. When it then changed group, the station answered with a rejecting D-ATTACH/DETACH GROUP IDENTITY ACKNOWLEDGEMENT without a group list. By TS 100 392-2 (clause 16.8.2 and annex G, rules 7 and 8) an acknowledgement without a list means every requested group was accepted, so the radio took the new group as attached while the station attached it nowhere, and heard nothing until the next group change. The request is no longer acknowledged. The station sends a single D-LOCATION UPDATE COMMAND (clause 16.4.3), without a group report request, the same as for any returning radio, and notes that this radio owes a group change (for 60 s). Once the radio has registered: if it sent its groups with the registration, nothing more is needed; otherwise the station asks for its group report with D-ATTACH/DETACH GROUP IDENTITY (clause 16.8.3). A radio that only returns, without a group change, does not get that request. A radio that repeats the group change gets the next command once the reactive recovery cooldown has lapsed (`reactive_cooldown_secs`, default 10 s). An unknown radio (for example after a station restart) gets, as before, the command with a group report request from reactive recovery, and no longer the acknowledgement; with reactive recovery switched off it gets no answer. Not yet tested on air.
- **Radio power-on: no needless registration command.** When an unknown radio transmitted, the station at once sent a D-LOCATION UPDATE COMMAND with a group report request. The first thing a radio sends after power-on is its own registration, in two fragments, so the command went out on the first fragment: the radio abandoned the registration it had started, sent it again from the beginning (about 0.2 s) and reported its groups a second time, right while a running call was being set up. The station now waits four TDMA frames (about 0.23 s) after the burst; a radio that has registered meanwhile gets no command, and one that sent something else gets it as before. Seen in a field log with an MTP6650; the fix is not yet tested on air.
- **Channel allocation of a fragmented downlink message goes in the MAC-END.** When a message with a channel allocation did not fit in what was left of the slot, the station fragmented it and sent the channel allocation in the MAC-RESOURCE with the first fragment. TS 100 392-2 clauses 23.4.2.1.1 and 23.5.4.2.1 require it in the MAC-END PDU and forbid it in the MAC-RESOURCE; the usage marker stays in the MAC-RESOURCE. A late-entry D-SETUP that shared the MCCH slot with an individually addressed answer (registration accept, group attachment acknowledgement) was fragmented this way, and the radio did not follow it: after a station change while listening it joined the group call only at the next periodic D-SETUP (field test 27 Nov: D-SETUP repeated 0.6 s and 1.0 s after first contact, both fragmented, radio still on the MCCH 4.9 s after first contact, the periodic D-SETUP, not fragmented, followed at 5.4 s). The channel allocation now moves to the MAC-END, encrypted with the TM-SDU where the PDU is encrypted (EN 300 392-7 clause 6.7.1.2).
- **"network call start changed brew_uuid" warning is now debug.** Every over of a network call has its own Brew UUID; a new over on a circuit kept through hangtime is the normal case and is no longer logged as a warning (it arrived as a Telegram station warning on every speaker change).
- **Station change while listening to a group call: immediate rejoin again.** A radio that arrives on a cell during a group call is first registered on the station's command (D-LOCATION UPDATE COMMAND), then does its own roaming registration and attaches its groups again (TS 100 392-2 clauses 16.4.1.1 a), 16.8.2); it ignores the late-entry D-SETUP sent before that. Since the SC3 merge (v0.5.x, 9 November) MM no longer told CMCE about a group the radio attaches again without a change, so the D-SETUP was not repeated and the radio stayed out of the call until the periodic D-SETUP, up to 5 s later (field test 26 Nov: 5.1 s instead of 0.9 s). MM reports those groups again, to CMCE only; the Brew server still gets no duplicate affiliation.
- **Call in progress: random access without a capacity request acknowledged.** In a call's hangtime a listening radio that only acknowledges a downlink message sends a stand-alone BL-ACK by random access on the traffic channel, without a capacity request; often it is an access begun on the MCCH whose acknowledgement the radio missed because the D-SETUP sent it to the traffic channel first (clause 23.5.1.4.11). The station acknowledged random access there only with a capacity request, so the radio repeated the access five times (TS 100 392-2 clauses 23.5.1.4.8 and 23.5.1.4.12) and every copy was logged as a "received unexpected ACK" warning (Telegram too). The station now acknowledges it with the random access flag in a MAC-RESOURCE of its own while the call's downlink is in signalling mode (hangtime); reserved access (clause 23.5.2) is still not acknowledged. Also, an ACK with no message awaiting acknowledgement is no longer a warning (normal per clause 22.3.2.3 j)), nor is the new call on a timeslot replacing the ended call's circuit ("Circuit already exists"). Seen on two stations on 2026-11-26. Not tested on air.
- **Telegram: "System IP info".** New category in Telegram Alerts (`[telegram_alerts] alert_system_ip`, off by default). Once the station is online after a start it sends the host name, the LAN address with its interface, the public (WAN) address and the Wi-Fi network once, and again whenever one of them changes ("network changed"). After a start or a change it waits up to 2 min for the WAN address; if none arrives it sends the message with "n/a". The WAN address is looked up at `ifconfig.me` (`api.ipify.org` as a fallback) only while the category is on, at start and then every 5 min. Replaces home-made "IP at boot" scripts on the Raspberry Pi.
- **Switch additional SDRs off and on live (Cells page).** Every SDR without the primary cell now has an "On/Off" switch on the Cells page. Off writes `enabled = false` into its `[[cells]]` (the settings stay) and applies at once without a restart: only that SDR closes; the station, its other cells, the dashboard and the network links keep running. The cell is retired like a cell removed live: it releases its calls; if another cell of the linked network serves its location area its radios stay registered and that cell keeps carrying their group calls (they reselect there without registering, TS 100 392-2 clauses 16.4.1.0 and 18.3.4.7), otherwise it deregisters them towards the network; after 2 s its thread stops and closes the SDR. On removes `enabled = false`, checks that the cell still fits (carrier free, SDR settings complete), opens only that SDR and the cell joins the running site switch. Switched-off SDRs are listed apart ("Switched off") with their cells. An SDR shared by several cells switches off and on as a whole (the SDR opens once for all of them); a cell on the primary cell's SDR cannot be switched off on its own. A switched-off cell counts for the primary's network link, so switching the only additional cell off or on no longer changes the wiring (removing it needed a restart); a station with a switched-off cell and Brew therefore starts with the site switch. When the change cannot apply live (e.g. switching a cell on while the Asterisk bridge serves several cells) the page says why and asks before restarting. Also fixed: removing a cell of the same location area live made the primary drop the group calls it carried for that cell's radios. API: `POST /api/cells/enable` (`{"ids": [...], "enabled": bool, "allow_restart": bool}`). Tested on air 2026-11-25: switched off and on again without problems.
- **Level of a talking radio.** The level a radio is received at was measured only at its random access, that is once at the PTT press; while it talked there was no reading. The station now also averages the decoded speech frames of the radio that has the floor and reports the mean once a second (17 frames), the same way as the PTT reading: to the subscriber list, to the telemetry link and, with `[brew] feature_rssi_export`, to the Brew server. The Brew export sends at most one reading per radio every 2 s (was 5 s). A server that averages the readings of a call (brew-server 1.22.16: mean of the first 10 s in the call log) gets about five instead of one. Frames that fail their CRC are not counted.

## v0.6.9 — Live configuration

- **Configuration changes apply without a restart.** "Apply & Restart" (live settings, raw TOML, Cell/Brew profiles) now first calls `POST /api/config/reload`: it reads the saved `config.toml` and, if only live-appliable settings changed, loads it into every cell and does not restart (UMAC rebuilds SYSINFO and the cipher; the other entities already read the config on every use). Also live: the telemetry link and the control link (Fleet Control) reconnect with the new settings or close when the section is removed, the health monitor and watchdog, Telegram alerts, the Asterisk bridge (reopens the SIP socket and registers again when no call is up; if it started switched off, switching it on needs a restart), the registration rules of `[security]` (whitelist, limits, authentication, subscriber keys: they apply from each radio's next registration) and the location area (see below). The telemetry stream now always exists, even with no consumer. Brew: each network's link reconnects with the new server, credentials and timers. LST: the console can be switched on and off and its operator ISSI changed (if it started switched off, switching it on needs a restart). `debug_log` opens, changes or closes the log file. `service_name` changes. Dashboard: username, password and public overview. If the change touches something that cannot be applied live, nothing is applied and the station restarts as before, saying why: SDR and hardware (`phy_io`), `stack_mode`, carrier and frequency plan (retune the SDR), additional cells and their SDRs, with several cells, any change to the networks (adding, removing, which cell serves which, gaining or losing the Brew link), the colour code and MCC/MNC, air interface encryption (security class, cipher keys), and the dashboard listener (address, ports, `source_dir`: a wrong port would cut off management access). Not tested on air.
- **ETSI conformity restored for the live reload.** Reviewed against TS 100 392-2 V3.10.1 and EN 300 392-7 V3.5.1 and corrected where the first version did not follow the standard: (1) Security class and cipher keys no longer switch silently: changing them while radios are registered needs D-CK CHANGE DEMAND at an agreed slot with SYSINFO in step (EN 300 392-7 clauses 4.5.5.6 and 4.5.6), so until that is driven from a reload they restart the station. (2) Colour code and MCC/MNC restart too: they form the extended colour code of the scrambling (TS 100 392-2 clauses 8.2.5.2, 23.2.1); a change makes every radio lose the cell and register as in another network (clause 16.4.1.0), which left stale registrations and Brew sessions behind. (3) A live change of the location area now asks every registered radio to register again with D-LOCATION UPDATE COMMAND, one radio per TDMA frame (clause 16.4.3); a radio that stays on the cell has no reselection that would make it register in the new LA. (4) A changed password or key is detected: the change check compared the redacted log form, so a new Brew, telemetry, control or Asterisk password did not reconnect the link. (5) Brew: when a reload changes what the cells announce (location area, neighbours, broadcast values), the station sends its BTS info again on the same connection, so the server's radio locations and cell directory follow without a reconnect (servers with `bts-info` already take a repeated BTS info as the new cell list; plain Brew servers see nothing new).
- **Single-cell station: gaining or losing the Brew link live.** The router accepts entity changes between two ticks (`RouterMailbox`): adding `[brew]` builds the Brew entity and connects it; removing it takes it out. Networks no cell serves are plain configuration. Not applied when LST holds the same slot.
- **Brew: a live change waits for running network calls.** A saved change of the Brew link (server, login, timers) no longer cuts running network calls: the station waits until no call has crossed the link for 5 s, at most `[brew] live_wait_secs` (default 60, 0 to 600), then reconnects anyway. `live_apply_immediately = true` reconnects at once. Both in Config → Brew → Advanced Brew.
- **SDR gains, antennas and ppm correction apply live.** A saved change of `rx_gains`/`tx_gains`, `rx_ant`/`tx_ant` or `ppm_err` (primary cell and additional cells; on an SDR shared by several cells, the first cell's values as at start-up) is set on the running SDR without a restart. A ppm change retunes RX and TX and rebuilds the channelizer for the corrected carrier frequencies while the sample counters carry over, so the cell stays on air and in time (at most one block of a slot is lost). Removing a gain or an antenna, the device, sample rate, channels and centre frequencies still restart.
- **Colour code, MCC/MNC and carrier apply live as a rebuild of that cell only.** These change the cell's identity on air: every radio on it loses the cell and, finding it again, registers as in another network (TS 100 392-2 clauses 8.2.5.2, 23.2.1, 16.4.1.0). Instead of restarting the station, the cell is rebuilt in place: MM deregisters each of its radios towards the network first (groups, then the registration), drops the registrations and key state of the old identity, CMCE releases the cell's calls, UMAC/LMAC switch to the new scrambling and broadcast, the Brew server gets the new cell list, and the radios register again. The other cells, the dashboard and the network links keep running. A carrier change works for a cell on an SDR of its own (the SDR retunes like a ppm change, the site switch routes by the new carrier); with a shared SDR, a different sample rate or a second carrier added or removed it still restarts. The Cells and Infrastructure pages now save through the live reload too ("Save and apply") and only restart when needed.
- **Cells added and removed live.** A cell on an SDR of its own that serves the primary's network now starts and stops without a restart (Cells page, raw TOML, profiles). A new cell gets its own thread and SDR and joins the running site switch; its siblings list it as a neighbour. A removed cell first releases its calls; when another cell of the linked network serves its location area its radios keep their registrations (they reselect there without registering, TS 100 392-2 clause 16.4.1.0, and the switch counts them on that cell), otherwise it deregisters them towards the network first; after 2 s the cell stops and closes its SDR. Still restarting: a cell on a shared SDR, a cell of another network, adding or removing the cell that makes the cells start or stop sharing the network link (from one to two cells or back), adding a cell while the Asterisk bridge serves several cells, and doing it together with gaining or losing the Brew link.
- **Security class and cipher key change live, announced to the radios.** A saved change of the security class (1, 2, 3) or of the cell's key (class 2 SCK number/version/key, class 3 CCK and CCK-id) no longer restarts the station. The cell keeps running the old settings and sends D-CK CHANGE DEMAND to every registered radio, clear ones included, naming the slot of the change: the first slot of the multiframe at least `[security] change_lead_secs` ahead (new setting on the Security page, 5–300 s, default 30) (EN 300 392-7 clauses 4.5.5.0, 4.5.5.6, 4.5.6.1 to 4.5.6.3; to class 1 with key change type "no cipher key"). On that slot SYSINFO and the cipher switch together on the downlink, the uplink two slots later (clause 4.5.5.4), and a few slots after it the change is written into the cell's running config. Per clause 4.5.6.0 radios registered in clear register again when the cell turns encrypted, radios without the new key register again to fetch it, and on a change to class 1 encrypted radios stay registered in clear. Each cell announces its own change. While a change is announced, a different one is refused until it is in effect; one not yet announced can still be replaced or withdrawn. The TEA algorithm of a cell that stays encrypted still restarts. The Security page's "Restart station" button is now "Apply" (live where possible, otherwise restart) and shows a pending change.
- **Fleet Control: configuration applied live.** A configuration Fleet Control sends (`SetConfig`) that the station can take without a restart is now applied live, like a save on the dashboard; a change that needs a restart still restarts. The station announces the new capability `config-live-v1` and answers such a change with code `applied_live`. The confirmation window and the automatic rollback stay as before and run from the moment the change is applied; a server without the capability confirms on the hello the station re-sends.

## v0.6.8 — Maintenance release

- **No functional changes.** Version number bump only.

## v0.6.7 — Cells page and several cells on one SDR

Several cells on one SDR: the multi-cell engine (`SdrHub`) and per-cell security were built by Yiannis Samouhos (ysamouhos); the implementation in the dashboard (Cells page) and the rework of the configuration are by Sebastian, OE4SXM.

- **Multi Network: a network no cell uses may stay in the config.** It is kept but inactive (no Brew link, nothing routed) until a cell selects it; the Networks card marks it "(unused)". Until now the config check refused it ("no cell serves this network"), so a network could not be prepared ahead or kept while its cell was moved. Fleet Control: the station announces `networks-unused-v1`, and the Brew server's config editor allows such a network only for stations that announce it.
- **Cells page — provisional, not yet validated on air.** One page (menu *Cells*, always shown) for every cell of the station, the primary included, grouped by the SDR that carries it. It replaces the SDRs & cells page and its switch (`[dashboard] sdr_manager` is no longer used; an old config with it still loads) and the add / edit / remove parts of the Infrastructure Cells card, which now only lists the cells with a link. Each SDR gets a mode: *one cell*, *multi-carrier* (one cell on two carriers, `secondary_carrier`) or *multi-cell* (several cells on the one SDR); modes combine across SDRs, and a multi-cell cell may also have a second carrier. Per SDR: device (Scan button), sample rate, ppm correction, antennas and gains (*SDR settings*). Every cell is a tile with its frequencies, carriers, colour code and location area, network (MCC/MNC), encryption and live state; a click opens a dialog with four tabs: *Radio* (SDR, main and second carrier, colour code), *Network & area* (network, unused networks marked; location area, empty = as cell 0), *Encryption & access* (own settings on/off, class 1/2/3, KSG, SCK number/version/key, CCK and id, clear groups, ISSI whitelist and mode, authentication, mutual authentication; for cell 0 the station's `[security]`) and *Neighbours* (the same neighbour list and editor as on the Infrastructure page, including filling in from the Brew server's cell list, saved on its own; reselection values stay on Infrastructure). A *Checks* card shows one security class per network, class 3 alone in its network, cells of one network with different location areas, unused networks and the server's check of the whole config; a card links the station-wide settings (Security, Infrastructure, Config). Keys are never shown, an empty key field keeps the one in the file. The centre frequencies are computed (midway between the carriers); saving validates the whole config and restarts the station. It writes the usual format (cells naming the same `device` share the SDR), so profiles, Dual Carrier and Fleet Control keep working. Config → RF no longer shows colour code, location area and Dual Carrier (they are on the Cells page), and the Dual Carrier card on the home page is now called *MultiCell / DualCarrier*, shows the number of cells, and its *Configure…* opens the Cells page; the RF page picks an SDR instead of a cell ("SDR #1 (Cell 0/1)"), since cells on one SDR share its readings (before, a second cell on the same SDR stayed on "waiting"); the RF waterfall draws again (desktop and phone: since the per-cell RF view it read an empty buffer until another cell was picked); the Security page notes that per-cell encryption is set there. `GET /api/sdrs`, `POST /api/sdrs/check`, `POST /api/sdrs` (now with `network` and `security` per cell); `POST /api/sdrs/enabled` is gone.
- **Config → RF: "Sample rate (MHz)" field.** Under "Hardware RF", next to PPM. Empty = the driver's default, which the field shows: Pluto+ 1 MHz, SXceiver/MuCell 0.6 MHz, LimeSDR/USRP 0.512 MHz. Before, the dashboard assumed 0.6 MHz for every SDR, so Dual Carrier offered fewer carriers than fit a Pluto+, and the SDRs & cells page could not turn on multi-carrier when `sample_rate` was missing from the file. Saving on Config no longer drops `tx_center_freq`/`rx_center_freq` and `sample_rate` while Dual Carrier is off (cells sharing one SDR use them); they are only removed as before when Dual Carrier is switched off on the same page.
- **`[cells.security]` — provisional, not yet validated on air.** An additional cell can have its own air-interface encryption and access control: the station's `[security]` with this cell's keys on top. `aie` (class, KSG, SCK/SCKN or CCK, `clear_groups`) replaces the station's `[security.aie]` as a whole (`aie = { class = 1 }` makes the cell clear); `issi_whitelist`, `whitelist_mode`, `authentication` and `mutual_authentication` override one by one. The subscriber key database, E2EE, the registry cap, the rate limit and the detach policy stay station-wide and are refused per cell. Cells of one network must run the same security class (a clear cell next to an encrypted one needs its own network in `[networks]`); the same class with different keys is allowed. Security class 3 is no longer refused with several cells as long as the SC3 cell is alone in its network (it used to be refused with any `[[cells]]`). Not done yet: rules for calls and reselection between cells with different keys. Design in `Docs/multi-cell-plan.md`, Phase 7b.
- **Dashboard: edit a cell's settings and security.** Done on the Cells page (see above), for additional cells and the primary. `GET /api/cells/settings?id=N` and `POST /api/cells/update` stay for scripts.
- **Several cells on one SDR — provisional, not yet validated on air.** Cells that name the same `soapysdr.device` now share that SDR instead of being refused: each keeps its own colour code, location area, network and neighbour list (unlike `secondary_carrier`, which is one cell with two carriers), and Brew sees them as separate cells. The SDR is opened once for the whole group; the cells run in lockstep on its one sample clock and a cell that stops answering is replaced by silence on its carrier after 250 ms so it cannot stall the others. Every cell of the group repeats the same `sample_rate`, `tx_center_freq`, `rx_center_freq` and `ppm_err`, and all carriers must fit the one passband (checked at start). Gains and antennas come from the first cell of the group; TX gain is common to the cells. The Cells card shows "SDR … (shared with cell N)". Design in `Docs/multi-cell-plan.md`, Phase 7.
- **Home: security class and algorithm next to each cell.** The cell header shows "SC2 · TEA2" (or "SC1 · open") from that cell's settings, also with a single cell. `GET /api/cells` carries `security` per cell (`class`, and `ksg` 1–4 = TEA1–TEA4 for an encrypted cell).
- **Cells dialog: the cell's own network is no longer marked "unused".** The network list in the *Network & area* tab only counted the other cells.
- **Fleet Control: RF kill switch.** The Brew server (1.22.9) can switch the transmitter off with the station's Suspend (`SetRfStandby`, capability `rf-standby-v1`) and on again (service restart). The dashboard and Fleet Control stay reachable meanwhile; the hello reports `rf_standby` and is sent again when it changes, also after a Suspend on the dashboard, so the server shows the station as *Standby* instead of offline. The metrics report the cells as `standby`, so no SDR alarm is raised. Older servers ignore the field.
- **Installer: runs on Debian 12 bookworm and 13 trixie (Raspberry Pi OS).** A Rust toolchain already in the service user's home that is too old for this code (edition 2024 needs Rust 1.85) is now updated to the current stable before the build; before, the installer kept it and the build stopped with "failed to parse manifest" (seen on Pis that had Rust installed earlier, typically on bookworm). The installer also installs `sudo` if it is missing (plain Debian without it could not build as the service user). Checked with a full install on Debian 12 and 13, once with an old Rust 1.80 in place.
- **Infrastructure page: CA certificate field for telemetry and remote control.** Both link cards have a *CA certificate (optional)* field (`ca_cert`, e.g. `/etc/ssl/certs/ca.der`) for a server whose certificate comes from your own CA; empty when not used, then the system CAs are trusted as before. Saving checks that TLS is on and that the file exists and is a DER or PEM certificate. A PEM file with several certificates now works too (before only one DER certificate). A missing or broken CA file no longer stops the station at start-up (it used to exit and restart in a loop): the error is logged, that link cannot connect, the radio keeps running.

## v0.6.6 — TEA4 completes TETRA encryption set A

- **TEA4 air-interface encryption.** The fourth key stream generator of ETSI TS 104 053-1 (clause 8) is implemented register by register like TEA1–TEA3: eight-byte output register, seven-byte cipher key register into which the 80-bit key is mixed byte by byte, the P substitution, expander, f1/f2 and BP of Figures 19–24, IV mask 56DC28E3, 35 run-up steps, one key stream byte every 19 steps. `security.aie.ksg = 4` now runs a class 2 or class 3 cell with TEA4 instead of falling back to clear, and the Security page offers TEA4 in the algorithm picker. TEA4 is the export-grade algorithm fitted to many commercial terminals (Hytera among them), which until now could not be served encrypted by this station.
- **Verification.** The tables are checked against the specification's own examples (P(28) = D4, the IV load worked example) and their structural properties (P is a permutation, every S-box is balanced); there are no public TEA4 key stream vectors, so the first on-air registration of a TEA4 radio is the interoperability proof. Please report it.

## v0.6.5 — Group calls no longer drop when the radio repeats its U-SETUP

- **The talker keeps the floor when its U-SETUP arrives twice.** A radio that misses the layer 2 acknowledgement of its U-SETUP sends it again (the basic link does not suppress duplicates, TS 100 392-2 clause 22.3.2.3 NOTE 3). The station took the repeat as a late entry into the call the radio had just set up and sent it a D-CONNECT saying "granted to another user": the radio stopped transmitting and every call ended after 3 s on uplink inactivity without a single voice frame (seen in a field log with two radios). The repeat now gets the D-CONNECT of the original set-up again (transmission granted, call ownership, clause 14.5.2.1.2), with no D-CALL PROCEEDING and no change of floor.

## v0.6.4 — DGNA groups to the Brew server on beta too

- **Merged `main` into `beta`.** The DGNA report to the Brew server (v0.5.19, `main` only until now) is now on `beta` as well; see the v0.5.19 entry below. Nothing else changes.

## v0.6.3 — Registration with authentication and encryption works on Motorola again

- **No Security downlink element in the location update accept.** Since v0.5.15 the D-LOCATION UPDATE ACCEPT of an encrypted registration carried a "Security downlink" element filled with the 10-bit ciphering parameters. EN 300 392-7 clause A.7.3 (Table A.35a) defines that element as the authentication result R1 plus information request flags, and the SwMI may only send it to a radio known to support it (clauses 4.4, 4.4a). On a class 3 cell with TEA2 its first bit said R1 = 0 ("authentication failed") next to R1 = 1 in the Authentication downlink. This is why Motorola radios no longer registered with authentication after v0.5.10; with the fix two Motorola radios register again in security classes 1, 2 and 3 (tested on air). The accept carries the result in the Authentication downlink only again, as up to v0.5.14.
- **No more network-initiated ciphering of a clear registration.** Since v0.5.15 a class 2 cell ciphered a radio that registered with cipher control off when it said it could do SCK. EN 300 392-7 clause 6.6.2.1 has no such case: cipher control off is a class 1 (clear) registration, and the radio does not expect encrypted downlink. Such a radio stays clear again. The security element in SYSINFO (v0.5.15) stays.
- **No second challenge right after an authenticated registration.** Motorola radios follow an accepted demand location update at once with their own roaming update and do not answer a second challenge, so that update was held until T354 ran out and never answered (seen with SC1, SC2 and SC3). A follow-up update that arrives encrypted under the key just agreed within 30 s (one T354), or in clear within 5 s, is now accepted without a new challenge; later clear updates are challenged as before. Authentication at registration is initiated by the SwMI (EN 300 392-7 clause 4.4.2) and is not required on every update.

## v0.6.2 — SC2/SCK ciphering no longer waits on the group report (MTH800 / MTP850)

- **SC2/TEA2 (pre-provisioned SCK) terminals now cipher up on the location-update accept alone.** Air-interface encryption for a security-class-2 radio was held back until its group-report exchange completed *and* a final attach LLC ACK arrived — even after the `D-LOCATION-UPDATE-ACCEPT` itself had already been acknowledged. If the group report stayed in flight, the pending cipher transition timed out at 30 s ("did not receive its required LLC ACK / group-report completion", TX state already *Acknowledged*) and the radio churned through repeated ItsiAttach re-registrations. Older SCK terminals (MTH800 / MTP850) hit this routinely. Now SC2/SCK activates as soon as its own accept is LLC-acknowledged; the group report completes independently. Transmission alone is still not enough — the accept must be ACKed.
- **Only the clear (no-ciphering) transition still waits for the group report.** SC3/DCK activation (tied to the authentication result) and the clear path are unchanged; this narrows the group-report gate to the clear case only. Complements the v0.6.1 basic-link ACK grace window — that fix stops late ACKs being discarded at the LLC, this one stops MM over-coupling SC2 activation to an unrelated exchange.

## v0.6.1 — Basic-link ACK grace window (energy-economy and older terminals)

- **Stable group audio and registration for energy-economy radios and older terminals (MTH800 / MTP850 / Hytera).** In acknowledged mode (basic link) the station retransmitted a PDU across the ETSI T.251/N.252 window (~0.9 s on a single carrier) and, once that was spent, discarded any BL-ACK arriving afterwards as an "unexpected ACK". Energy-economy radios (and some older terminals) ACK a frame or two later, so their ACK always arrived late and was dropped: MM's ciphering and registration transactions were left unconfirmed, forcing constant re-attach (ItsiAttach) that ended in an "undeclared cell reselection" and dropped group audio. Now, when the on-air retransmit budget is spent, the entry **lingers without further airtime** for a grace window (one multiframe ≈ 1.02 s, plus the radio's monitoring cycle if it sleeps) to still accept that late ACK before declaring the PDU lost. MTP3000/6000 radios, which ACK inside the window, are unaffected.
- **The grace window scales with the granted energy-economy mode.** MM mirrors the granted energy-economy cycle (in frames; `None` = always awake) into the shared subscriber registry, and the LLC adds it to the base window, so a radio that only wakes periodically gets proportionally more time to ACK.

## v0.6.0 — WireGuard in the Network tab and time graphs for the system sensors

- **WireGuard from the dashboard (Network tab).** A new card configures the tunnel without editing files: interface (address, listen port, **MTU**, DNS, private key) and peers (public key, endpoint, **allowed IPs / networks**, persistent keepalive, preshared key), with live status (last handshake, bytes in and out), start/stop, start at boot and an automatic restart on save. It uses `/etc/wireguard/wg0.conf` (mode 0600) and `wg-quick`; it needs `wireguard-tools` and root or passwordless `sudo`. Keys are write-only (the dashboard never returns them), every value is validated before it is written, and a config with directives the editor does not manage (`PostUp`, `Table`, …) is not overwritten without confirmation. One tunnel, `wg0`.
- **Time graphs for the host sensors.** The System tab now shows a total-power graph (with min/avg/max) and a small graph on every sensor tile (temperatures, voltages, currents, power) covering the last ~20 min. The history is kept on the station, so graphs are already filled after a page reload or when another browser connects.

## v0.5.19 — The Brew server knows which groups were given by DGNA

- **DGNA groups to the Brew server.** With a server that offers it on the control channel (extension `dgna-report`, brew-server 1.21.9 or newer with `[control]`), the station reports every DGNA assign and remove over the control channel, also those made on its own dashboard, and after each connect it sends every DGNA group it knows. So the server keeps which groups each radio has (also across a restart) and can take them back later. Nothing changes on the air interface, and it does not depend on the Fleet Control switch. A server without `dgna-report` gets nothing new. Shown on the Infrastructure page, "Server features", under groups. See `Docs/fleet-control.md`.

## v0.5.17 — Motorola radios register again on cells without encryption

- **Cells without encryption broadcast SYSINFO as before v0.5.15 again.** Users reported that Motorola MTP6650 and MXP600 no longer registered on v0.5.16 stations without air interface encryption. Why: v0.5.15 changed the SYSINFO rotation from timeslot to frame so the security element reaches the radios on encrypted cells. Since then every cell, also one without encryption, sent the extended-services variant on the control channel (timeslot 1) half of the time, where before only the default definition for access code A went out. On a cell without encryption that element said "security class 1 and 2 supported, SCKN 0", although EN 300 392-7 Table A.104 note 1 requires these fields to be zero when the cell has no air interface encryption. Motorola radios had never seen this element on such a cell. Now a cell without encryption keeps the rotation by timeslot (on the control channel only the default definition, as up to v0.5.14), and the security element's classes and SCKN are zero there. Encrypted cells keep the rotation by frame from v0.5.15. Thanks to DO5MF and DK7TD for testing the fix with their Motorola radios.

## v0.5.16 — Periodic re-registration at the Brew server

- **Periodic re-registration per network.** A station tells its Brew server about a radio once, when it registers; after that (periodic registration, answers to the presence check) it sends nothing more, so a quiet station can go for hours without telling the server about its radios. Some servers stop delivering a group's calls after a while like that (seen with TetraPack). New `reregister_minutes` in each network's `[brew]` (or `[networks.<name>.brew]`): every N minutes (10 to 600, 0 = off, off by default) the station sends every registered radio again with REREGISTER and AFFILIATE with its groups, as when a radio registers again. Nothing is deregistered first, so no group is ever empty at the server, and it waits while a call crosses the link. A Multi Network visitor goes under its home identities. On the Infrastructure page the Networks card has, for every network with its own Brew server (also the single network of a classic station), a **Re-registration** switch and a minutes field; saving restarts the station. Also on the Config page under Brew → **Advanced Brew** (**Re-registration** checkbox and minutes). See `Docs/networks.md`.
- **Docs: the presence check also deregisters at Brew.** An unanswered check sends DEAFFILIATE and DEREGISTER to the Brew server; the radio is registered there again with its groups as soon as it answers the next check (new simulation in the tests). See `Docs/radio-presence.md`.

## v0.5.15 — Class-2 SCK: broadcast the security element + SwMI-initiated ciphering

- **The cell now broadcasts its security information element.** SYSINFO alternated its two variants by *timeslot* parity, but the control channel (and thus almost every SYSINFO on a single-carrier cell) is always timeslot 1 — so the variant carrying the Security Information Element (security class + SCK number) was never sent. Radios that require that element to confirm a class-2 cell (e.g. Hytera) could not engage SCK encryption. The variants now alternate by frame number, so the security element is broadcast regularly on the MCCH.
- **Advertise security class 2 only when there are no clear groups.** A cell with no `clear_groups` no longer advertises class 1 (clear registration), so a key-holding radio registers encrypted instead of falling back to clear.
- **SwMI-initiated SCK ciphering.** A class-2 cell now ciphers an SCK-capable radio that attaches without requesting ciphering itself (`cipher_control = 0`), and the D-LOCATION-UPDATE-ACCEPT carries the Security-downlink element (ciphering parameters) so the radio switches to encrypted. Keyless radios are left clear.
- **Advertise authentication required** in the class-2 SYSINFO security element.
- **Keep the ciphering mode across re-registration.** A class-2 radio re-registers periodically (and the U-LOCATION-UPDATE-DEMAND itself arrives in clear), yet stays ciphered throughout. `subscribers.register()` reset the radio's `encrypted` flag to false on every re-registration, so between the re-registration and the new accept's LLC-ACK ciphering activation the radio was momentarily seen as clear: its calls to encrypted groups were rejected ("group belongs to the other encryption mode") and its individually-addressed downlink briefly went clear. The committed mode is now preserved across re-registration (scanning radios re-register constantly, which made this flap continuously).

## v0.5.14 — Per-ISSI home mode text and resend time in seconds

- **Per-ISSI text.** `[[cell_info.home_mode_display.per_issi]]` (and `sds_broadcast`) sends an individual text to each listed radio while it is registered (right after it registers, then every interval, with an optional own `interval_seconds`), in addition to the group broadcast. Live SDS (`POST /api/live-sds`) accepts `dest_issi` for a single radio.
- **Resend time in seconds.** `[cell_info.home_mode_display]` and `[cell_info.sds_broadcast]` accept `interval_seconds` (takes precedence over `interval_multiframes`; 1 multiframe ≈ 1.02 s).

## v0.5.13 — SCK numbering starts at 0 (matching the standard and the radios)

- **SCK number and SCK version start at 0.** The SCK number (SCKN) and SCK version (SCK-VN) are now numbered from 0, matching the TETRA standard (EN 300 392-7, SCKN 0-31) and the numbers the radios and key-fill devices show. The station used to number SCKs 1-32 and send the on-air field as SCKN − 1 — off by one versus a standard-compliant radio. The SCK number in the config and the dashboard now matches exactly what the radio shows.
- **Migration note.** Set `security.aie.sckn` to the SCK number exactly as the radio shows it (0-31). A config that used `sckn = 1` to reach a radio's "SCK 0" becomes `sckn = 0`. The dashboard version field now also starts at 0.

## v0.5.12 — Improved config editor and validate-before-save

- **The editor no longer eats your comments.** Saving from the visual configurator rewrote the whole `config.toml` from the parsed struct and threw away every comment, blank line and commented-out section. The save is now surgical (via `toml_edit`): only the keys that actually change are touched, and comments, key order and number formatting are preserved. Commented-out sections (e.g. a `# rx_gain = 40` left on purpose) survive every save.
- **A proper TOML editor (no longer a plain text box).** The advanced `config.toml` editor now has line numbers, syntax highlighting — with comments (and commented-out sections) clearly shown in their own colour — current-line highlighting, and two-space tab indentation. All in the dashboard itself, with no external assets (works offline on the Pi).
- **Check before you save (can't brick the station).** A new "Check" button and `POST /api/config/validate` endpoint parse and validate the config **without writing it**: on an error the offending line is flagged in the gutter and scrolled into view. Save and "Apply & Restart" already validated server-side; they now also point at the error line in the editor.

## v0.5.11 — Fleet Control (phases 1 to 7)

- **Fix: Multi Network visitor going back to its own network.** When the MTP went from the cell of another network (as a visitor, on a (V)ASSI) to its own network's cell on the same station, the visitor cell did not notice: the Brew server says "the radio registered elsewhere" with the radio's own ISSI, and there the radio only existed on its (V)ASSI. The old registration stayed for about 30 to 50 s until the presence check. The cell now finds the (V)ASSI behind the notice, drops the registration at once and releases the (V)ASSI, which is invalid after the migration (TS 100 392-2 clause 16.4.7.1). Also, a (V)ASSI the presence check had already deregistered is no longer deregistered a second time when the radio migrates again (that second one reached the server with the bare (V)ASSI), and a visitor's reselection and RSSI reach the server under its own ISSI.
- **Last Heard: Multi Network visitors with their own ISSI.** Like the registered radios list, the Last Heard page (and the LST dispatch activity) now shows a visitor's own ISSI with callsign, the **Guest · network** chip and the (V)ASSI below. The entry keeps that identity, so it stays readable after the radio has left. Display only.
- **Fix: radio silent after sending an SDS during a call.** A radio listening to a group call that sent an SDS (e.g. its LIP position) on the call's timeslot got a slot granted, but without the random access flag. It therefore repeated its access every few frames, gave up and left the call: it stayed silent until PTT, and meanwhile the station held the next network talker back for over 1 s. The grant now carries the flag (TS 100 392-2 clause 23.5.1.4.8) and the granted slot is received as signalling, not as speech. The flag goes only with the grant: if the grant never goes out, it does not turn up later on another message to the radio.
- **Registered radios: Multi Network visitors with their own ISSI.** A radio of another network (migration, TS 100 392-2 clause 16.4.1.1 b)) was listed only with its (V)ASSI on this cell (e.g. 15728641). The list now shows its own ISSI (with callsign), the (V)ASSI below it and a **Guest · network** chip (the network's name when the Brew server gives it, else MCC/MNC). Actions (SDS, DGNA, name, kick) still use the (V)ASSI. Display only; new telemetry event `MsVisitor`, which servers without it ignore.
- **Fleet Control phase 7: load and temperatures for the Brew server's graphs and alarms.** New capability `metrics-v1`. With Fleet Control on, the station sends `FleetMetrics` to the server once a minute: CPU load (mean over the minute), CPU temperature, per cell the RF state (with the error text if the SDR could not be opened) and the SDR temperature, the registered radios, the calls in progress and the stack health. Nothing is sent to a server without Fleet Control or while the switch is off. The server draws 24 h graphs from it and raises alarms (unreachable, SDR error, temperature, CPU load). Needs a brew-server with Fleet Control phase 7; older servers never get it. See `Docs/fleet-control.md`.
- **Switching Fleet Control or remote command / control off asks twice.** Turning off the Fleet Control switch, or the remote command / control switch at the bottom of the Infrastructure page, first explains what stops working (the remote management of this base station) with **I understand** on the left and a red **Cancel** on the right, then asks again whether you are sure, with **Cancel** on the left and a red **Yes, switch off** on the right, so a double tap cannot get through. When the command channel is switched off while Fleet Control is on, Fleet Control is switched off first, so the Brew server logs it for its admins and fleet managers.
- **Infrastructure page: MCC/MNC always shown.** The neighbour table (also the station's own cells) and the list of cells on the Brew server show the MCC/MNC of every entry. In the neighbour editor an empty MCC/MNC shows the cell's own network as a hint ("Empty = this cell's network"). With Multi Network an entry without MCC/MNC is now matched against the cell's own network, not the station's main one (TS 100 392-2 table 18.64).
- **Infrastructure page: server cell warnings under the cell id.** On phones a warning such as "does not list this cell" sat beside the cell id and broke it into pieces; it now sits on its own line under the id.
- **System page: default language.** New dropdown **Default language** (`[dashboard] language`, the same setting as in the Setup wizard). A change restarts the service, so every page and the login come back in that language.
- **Fix: group change during a network call.** When the last radio of a group switched to another group while someone was talking from the network, that call's voice kept going to the same timeslot and was mixed into the next call using it (choppy audio, dropped voice blocks). The call is now put on hold at Brew properly and comes back with late entry when the radio returns to the group.
- **Fleet Control: more settings from the server.** `SetConfig` now accepts `raw`: single values of the config file (the server's config editor sends only what changed). Never passwords or keys. `GetConfig` now also carries the Home Mode Display and the ISSI whitelist.
- **Infrastructure page: save message.** Saving now says "Infrastructure settings saved" instead of "roaming settings saved".
- **Fleet Control phases 4/5: read and change the config from the Brew server.** New capability `config-v1`. The server reads the config (`GetConfig`: the Infrastructure page view without passwords or keys, plus the file with passwords and keys replaced by `***`) and changes it (`SetConfig`): the station checks the whole config the same way its own dashboard does, saves the old one (`<config>.fleet-backup`), writes the new one and restarts the service. It then has 180 s to come back to the server (and to Brew); if the server does not confirm (`ConfirmConfig`), it restores the old config by itself and restarts again, so a change that cuts it off undoes itself. `RollbackConfig` restores it earlier. The `StationHello` now carries the config hash and whether a change waits for confirmation, so the server sees when the config was edited on the station. Keys (`[security]`) are never read or written. Needs a brew-server with Fleet Control phases 4/5. See `Docs/fleet-control.md`.
- **Fix: Calls page on phones.** On narrow screens the ID and Speaker columns were hidden, so only the call's initiator was shown and its ISSI stayed put. The Speaker column now shows on phones too and follows the current talker live.
- **Fleet Control: maintenance banner also without a login.** The red maintenance / live-update banner now also shows on the login page and on the public overview. It reads the new `GET /api/fleet-banner`, which is open without a session and returns only the banner status (no addresses, no logins).
- **Fleet Control: maintenance banner and restart from the server.** While the Brew server has set maintenance on the station, every page of the dashboard shows a solid red banner under the top bar ("Maintenance: work on this base station in progress", who, minutes left, note). It runs out by itself (at most 240 min) and comes back after a restart while the server's time is not over. A live update shows its own red banner "Live system update: RF on!" with the build percentage. The server can also restart the service or reboot the whole system (`RestartStation`, refused during an update and, unless asked, during a call); no sudo rule is needed because the service runs as root. New capabilities `maintenance-v1` and `restart-v1`. See `Docs/fleet-control.md`.
- **Fleet Control: live update with the radio on.** The Brew server can send a repository and branch with `StartUpdate` (its "Updates repo"). The station then runs its installer with them, the same as `install-bost.sh` in a terminal, and stays on the air while it builds; only the service restart at the end takes it off the air (about 2 min). Afterwards the station's normal update follows that repository and branch. The installer runs without the service's real-time priority (as a normal, lower-priority task), so the build does not take time from the radio. Only plain `https://` repositories and branch names are accepted. New capability `update-live-v1`. See `Docs/fleet-control.md`.
- **Fleet Control phase 2: remote update from the Brew server.** With Fleet Control on, the server can ask the station to check for updates (`CheckUpdate` → `UpdateInfo`: current version, newest version with its commit (e.g. `v0.5.9-d081d936`), OTA source) and start the same OTA as the dashboard's Update button (`StartUpdate` → `CommandResult`: `ok`, `busy`, `call_active`, `unavailable`). The station always updates from its own OTA source (`[dashboard] ota_channel`, by default the installed repository and branch); the server never chooses a repository or branch. During every update (started by the server or the dashboard) the station reports `UpdateProgress`: stage (download, build, install, restart, up to date, failed), estimated percentage and the last log line. Without `during_call`, the station refuses to start while a call is in progress. New capability `update-v1` (only while the dashboard runs). Note: the station is off the air during the build (10–20 min on a Raspberry Pi), as with every OTA. Needs a brew-server with Fleet Control phase 2. See `Docs/fleet-control.md`.
- **Fleet Control: station management by the Brew server (SwMI).** Infrastructure page, under the Brew line (always visible, above the Server features list): new switch **Fleet Control** ("Station management by SwMI (BrewServer)"), off by default and shown only when the server offers it (`fleet-control` in `X-Brew-Extensions`). It works at once, without a restart (`[command] fleet_control = true`). If the control channel (`[command]`) is not configured, a dialog asks for server (never pre-filled), port (443), TLS (on), user (the Brew login) and password (empty = the Brew password); saving restarts the service. In the sidebar under Health the field **Fleet Control** shows green on / red off. With a server that offers it, the station sends `StationHello` (version, Brew login, network, switch, capabilities) when it connects and on every change of the switch, and answers Fleet Control commands with `CommandResult`. Existing commands (kick, DGNA, SDS, restart) do not depend on the switch. Needs a brew-server with Fleet Control. See `Docs/fleet-control.md`.

## v0.5.10 — APRS weather settings in the dashboard

- **APRS weather settings in the dashboard (PR #59, dn9cho).** On the Config page the "WX service" card is now "WX service (METAR / APRS)" with three sections — General, METAR and APRS — and one Save button. The APRS weather service (`APRSWX`, `[aprs_wx]`) can be set up there: aprs.fi API key (never shown; leaving the field empty keeps the saved key), default station, age after which a report is marked old, and the periodic send (station, destination, group or ISSI, interval). Changes take effect at once, without a restart, and are written to `config.toml`. The hints of these fields and of the METAR interval moved behind "?" help buttons. METAR works as before.
- **No delivery-failure report to local services (PR #60, dn9cho).** When an SDS cannot be delivered within the defer deadline (destination in a call or asleep in energy economy), the station now reports the failure to the sender only if that sender is a radio registered on the cell. Before, an undeliverable periodic METAR or APRSWX report also produced a failure report to the WX service ISSI, which is not a radio, and the station retransmitted it to nobody until `exhausted retransmissions`.
- **Neutral APRSWX examples (PR #60, dn9cho).** Examples, help texts and tests use `N0CALL-13` instead of a real weather station's callsign, also in the hint a radio gets for a bare `APRSWX` when no default station is set.

## v0.5.9 — RX gain calibration and long scan lists

- **Fix: scan lists with more than 12 groups (PR #55, dn9cho).** Radios scanning 13 or more groups made the station repeat `SwMI group report requested` endlessly, and groups beyond the 12th were never attached or affiliated at Brew. Radios that answer the report with their full list again (seen with Motorola MTP850 and MTM5400) now get the remaining groups attached by the station (`SwMI D-ATTACH remainder`, ETSI §16.8.1). Lists of up to 12 groups are not affected.
- **Calibrate the SDR RX gains from the dashboard (SX1255/SX1257, LimeSDR).** The RF page has a new "RX Gain Calibration" card. "Calibrate gains" sweeps the LNA and PGA on the live SDR, measures the noise floor and the LO/DC leak at each step (or, in "Live uplink" mode, the best signal-to-noise of a radio keyed on the cell), and recommends the LNA/PGA that give the most sensitivity without overloading the ADC or letting the leak take over — then restores your current gains. One click fills them in and applies them to the running SDR so you can hear the effect (save them in Setup to keep them across restarts). Aimed at boards without a PA, where the gain distribution is otherwise guesswork. The sweep briefly disturbs reception, and a confirmation warns before it starts. An "Advanced" section reads and writes raw SX1255 registers for anyone working from the datasheet. On multi-cell stations the calibration targets the primary SDR.
- **9 MHz and other non-standard duplex splits are easier to set up.** The RF / Frequencies card now shows a hint about non-standard splits, and "Auto RX + carrier" states the duplex it used (e.g. "duplex 9 MHz"), so it is obvious when the assumed split is wrong. Set the split under Advanced RF → Custom duplex (MHz) — enter `9` for a 9 MHz split — and Auto RX + carrier fills the uplink RX as TX minus that spacing. The custom duplex field already existed; this makes it discoverable and shows the value it assumed.

## v0.5.8 — Update source, station language, carrier calculator, telemetry

- **Update from any repository and branch, without SSH.** The update dialog has a source selector: **installed repository** (default: the repository and branch the station was installed from, so a station installed from a fork keeps updating from it), **Stable** / **Beta** (original repository `main` / `beta`) and **custom git URL** with branch. This makes it easy for developers to go back to `main` or to try another branch or fork from the dashboard: pick the source, check, update. Before, every update reset the station to the original repository. Commits made on the station itself still block the update; commits that are on GitHub (e.g. the fork branch you leave) do not. Config: `[dashboard] ota_channel = "installed" | "stable" | "beta" | "custom"` with `ota_repo` / `ota_branch`; the installer writes `installed`. Version check and notes come from the chosen repository (GitHub only; another host still updates with git). Only https and ssh URLs; credentials are never shown or logged. Going back to `main` before 0.5.8: choose Stable, which older versions also understand.
- **System page: "Installed from".** Under the version: repository and branch the station runs from, linked to GitHub.
- **Station language.** The Setup wizard starts with the language (`[dashboard] language`), which becomes the default for the dashboard and the login page (before: Spanish); a browser that picked its own language keeps it. Stations set up earlier ask once after the next login. Update notes come from `CHANGELOG_en.md` for every language except Spanish.
- **Frequency step in the Setup wizard.** After choosing the SDR, the wizard asks for the TX frequency, duplex spacing (table id or custom MHz), reverse operation, colour code and location area, shows RX, band, offset and main carrier live, and saves them without enabling RF.
- **Carrier calculator.** In Config → RF, leaving "Downlink TX (MHz)" sets band, offset, main carrier and RX, for every band, with reverse operation and the duplex of the table id (before: always 5 MHz, band 4 only). Radios with their own duplex table: duplex spacing id as in the radio (e.g. `duplex_spacing = 7`) plus "Custom duplex (MHz)" (7.6 is filled to 7.600000, saved as `custom_duplex_spacing = 7600000`).
- **Telemetry and remote control from the dashboard (PR #51).** Infrastructure page: collapsible "Telemetry" (`[telemetry]`) and "Remote command / control" (`[command]`) sections with an on/off switch (`enabled = false` keeps the values without connecting). The password is never shown; empty keeps the saved one. New telemetry starts at Vienna (48.2083, 16.3725).
- **Pluto / Pluto+ driver.** "Install Pluto" in the wizard and on the Setup page builds SoapyPlutoSDR with timestamped streaming (pgreenland, `sdr_gadget_timestamping`) on demand; the installer does not build it. Device `driver=plutosdr`.
- **Dashboard shows network speakers in hang time.** A radio taking the floor over Brew during the hang time of a running group call now updates the current speaker and Last Heard (before: only after a new call). Nothing changes on the air. Tested in a simulation with 10 stations and 30 radios.
- **Installer.** Registers `/opt/bost-flowstation` as git `safe.directory` (no more "dubious ownership" on updates) and prints the repository it really installed.
- **Infrastructure page: margins.** Help texts, counters and controls in the cards no longer touch the card edge; the tables stay edge-to-edge.

## v0.5.7 — SC3 (TEA2), managed talkgroups and fixes

- **Station bundles reject absolute and traversal paths on extraction.** When importing a station bundle, an entry with an absolute path or `..` can no longer write outside the target directory (zip-slip). Fix contributed by David Harcus, MM7FDM (PR #46).
- **Air interface encryption security class 3 (SC3) with TEA2 — experimental.** Each radio gets its own DCK from authentication with its K (mutual authentication supported); group downlinks use a common CCK that the station delivers sealed (TA31/TA32) in the location update accept and on request (`U-OTAR CCK DEMAND`), and the Security page can resend it (`D-OTAR CCK PROVIDE`). The new DCK takes effect at the acknowledgement of the authentication result (EN 300 392-7 clause 4.5.5.1). No GCK, no CCK rotation, no DCK retrieval. Configure under Security → Air-interface encryption (`[security.aie] class = 3`, `cck`, `cck_id`, authentication `required`). Registration, mutual authentication and encrypted speech confirmed on air with two Motorola radios. Contributed patch (revision sc3-r4, shown on the Security page); merged onto this release (v0.5.7).
- **SC3 runs on a single cell.** The DCK stays in the cell that authenticated the radio, so a config with security class 3 and `[[cells]]` is refused (at start and when saving in the dashboard), and an SC3 station offers no roaming between stations to the Brew server (no `handover-v1`, `ms-moved`, `call-restore`); a radio that comes from another station registers and authenticates afresh. SC1 and SC2 are unchanged.
- **TEA2/TEA3 speech: key stream on the codec bits in their original order.** The speech encryption applied the key stream after reordering the bits by sensitivity class, which could make speech unintelligible despite correct keys (SC2 and SC3). Encryption now comes before channel coding, as EN 300 392-7 clause 6.1 places it.
- **Group list with "detach all" changes only what changed.** When a radio replaces its whole group list (table 16.49), only the groups missing from the new list are detached; the ones it keeps are not touched and no longer sent to the Brew server a second time. Same result for the radio as before (a running call on a kept group goes on), with less traffic.
- **A group report does not register a radio.** A group report from a radio the station does not know (e.g. after a timeout) used to register it silently, without authentication. It is now answered with a reject and a `D-LOCATION UPDATE COMMAND`, so the radio registers properly (with authentication where configured).
- **A cell of another network announces its own number.** An additional cell serving another network (with its own Brew connection) announced itself to the server as cell 0, so the brew-server dashboard showed `<login>/0 primary` twice. It now announces its number (`<login>/1`), and radios registered on it are placed on that cell (`ms-cell`).
- **Radios on a cell of another network are placed on that cell.** A radio that registered on such a cell (e.g. by migration) was reported to the server without its cell, because the cell's Brew connection named the primary cell, which it does not serve. The roaming log then showed only `<login>` instead of `<login>/1`. The cell now reports itself.
- **A network with its own server from the dashboard.** On the Infrastructure page's "Networks" card, "Reached" now also offers "own server": host, port, TLS, login and password of that network's Brew server (`[networks.<name>.brew]`, from PR #38). Before, it could only be added in the config.
- **Managed talkgroups from the Brew server.** When the brew-server has "Managed talkgroups" on (`"managed":true` and `"listed"` in `SERVICE_GROUP_ACCESS`), the station lets radios attach and use only the listed groups: an attachment to any other group is refused on the air as above ("Temporary 1 detachment", clause 16.8.2, table 16.52) and a call to it is not set up (`D-RELEASE`). Emergency calls pass; groups of a visitor's home network ((V)GSSIs) are not checked. When the server switches it off, every group is open again at once; with other servers nothing changes.
- **Fix: long group calls no longer cut off after six minutes (PR #44, dn9cho) — tested on air 2026-11-08.** A group call that lasted more than six minutes (e.g. a busy Brew talkgroup kept alive by hangtime, with `call_timeout_secs = 0` or 541 and above (eight minutes or more) as the example config suggests for long QSOs) was closed by the circuit manager's safety expiry without telling Brew: the radios went silent mid-over and the log showed `need to send CLOSE for call id …`, then `rx_tmd_prim: dropping DL voice on inactive circuit` until the next over set up a new call. The expiry now skips circuits whose call is still active. Orphaned circuits are still closed after six minutes; live calls end through hangtime, `call_timeout_secs` and the inactivity timers as before. With the default settings (`call_timeout_secs = 120`) nothing changes. On air: TG91, about 3 h, 89 calls, 7 of them longer than six minutes (longest 19 min), no drop.

## v0.5.6 — Roaming between stations (Brew) and between cells


- **Includes four upstream `beta` pull requests**: by David Harcus, MM7FDM, #37 (WAP packet data channel fix), #38 (several networks in one station, the base of Multi Network) and #39 (carrier accuracy tool); by dn9cho, #40 (APRS weather stations by SDS). Their entries are under "Not yet released" below.
- **Multi Network and the Brew profile on the Config page.** With Multi Network off, applying a Brew profile no longer fails with "this station uses [networks]": a `[networks]` holding only the primary network goes back to `[net_info]` + `[brew]`. Switching Multi Network off takes `[networks]` out of the config (the primary network goes back to `[net_info]` + `[brew]`, the other networks and cell bindings are deleted, after a confirmation; a backup is kept), and networks can only be added with Multi Network on. With several networks the "Core Net (Brew)" field is greyed out as "Multi Network active": the core links are edited on the Infrastructure page, and applying or saving cell changes (hangtime etc.) works without touching them.
- **Roaming between stations.** Stations on the same Brew server keep a radio's calls when it moves from one to another, by announced or unannounced cell reselection (ETSI TS 100 392-2 clause 18.3.4). Group calls: a listener keeps hearing the over on the new station, a talker holding PTT keeps the floor. Simplex and duplex individual calls with a Brew party are restored on the new station (`U-CALL RESTORE`); a call the radio gives up ends at once for the other party. The old station lets the radio go without leaving registrations or channels behind. Announced reselection with a target cell prepares the target station through the server (types 1/2), type 3 works without it. Needs [brew-server](https://github.com/ysamouhos/brew-server) 1.20.0 or newer (when released) with the extensions `bts-info`, `handover-v1`, `ms-cell`, `ms-moved`, `ms-reselection`, `call-restore`; other servers (TetraPack, Brandmeister) work as before. Tested on air with two stations and a Motorola MTP6650. See "Roaming between stations over Brew" in the README.
- **Multi-cell: calls follow the radio between the cells of a station — provisional, not yet validated on air.** Simplex and duplex individual calls with a Brew party (e.g. the TetraLink app) continue when the radio changes cell mid-call: the new cell answers the radio's `U-CALL RESTORE` with `D-CALL RESTORE` (clause 14.5.1.2.4). A call the radio gives up, or that is not restored within 8 s, ends at once for the other party. Builds on the individual call handover by David Harcus, MM7FDM (PR #30).
- **Multi-cell: cells can share a location area — provisional, not yet validated on air.** Within its location area a radio changes cell without registering (clause 18.3.4.7.1a). Group calls run on every cell of the area, presence checks are sent on all of them so the radio registers where it is, and an individual call from the network is offered on all cells of the area; the cell where the radio answers takes it.
- **Multi-cell stations roam with other stations — provisional, not yet validated on air.** A station with several cells takes part in roaming between stations like a single-cell one: forwarded registrations, announced reselection and restored calls are handled on the right cell. Between stations it offers type 2 only.
- **New dashboard page "Infrastructure".** (Named "Roaming / Cells" in earlier builds; menu icon: a radio tower linked to its cells and networks.) One page for the cells of this station and everything that decides when and how radios move: the Cells card (add and remove cells, SDR scan, optional location area for a new cell; moved here from Home), global cell id (`<Brew login>/<cell>`) and location area of each cell, the neighbour list of each cell (extra cells may now have their own, `[[cells.cell_info.neighbor_cells_ca]]`), minimum access level, migration, presence check, and the reselection values under "Cell reselection (advanced)". Every field has a "?" help with the ETSI clause. Saving checks the config, writes `config.toml` (the previous file is kept as `config.toml.cells.bak`) and restarts the station.
- **Cells of the Brew server on the Infrastructure page.** With a brew-server that offers `cell-directory` the page lists the cells of the other stations (online or offline, carrier and downlink frequency, LA, access level, MS power, their neighbours), warns when a neighbour entry does not match what that cell broadcasts or when it does not list this cell back, and "Add as neighbour" fills in an entry from the list.
- **Configurable minimum access level.** `[cell_info] rxlev_access_min_dbm` (−125 to −50 dBm in 5 dB steps, default −110), sent as RXLEV_ACCESS_MIN in SYSINFO (table 21.65); extra cells may override it. Also in Config → Cell/RF → Advanced RF, next to a "Migration supported" checkbox for `[cell_info] migration` (sets the SYSINFO bit; accepting radios of other networks also needs `[multi_network]`, see below). Guide: `Docs/cell-reselection.md`.
- **Calls between two radios survive a station change — provisional, not yet validated on air.** A simplex or duplex call between two radios of one station goes on when one radio moves to another station and restores it there: the station hands the call to the network (the leg that stays keeps its channel, the radio that stays notices nothing; a talker that left loses the floor at the break, clause 14.5.1.2.4). A duplex call whose leg goes silent is held 8 s for that. The other way round, a radio that comes to its peer's station is joined into a local call there again. Needs brew-server with the `call-handoff` extension; between stations, single-cell stations only for now.
- **Multi-cell: calls between two radios survive a change of cell — provisional, not yet validated on air.** A simplex or duplex call between two radios of the station goes on when one of them changes cell and restores it (`U-CALL RESTORE`, clause 14.5.1.2.4), announced or not: with both radios on one cell, that cell hands the call to the new cell through the site switch; with the radios on two cells, the cell a radio comes to joins both legs into a local call again. The radio that stays notices nothing, a talker that left loses the floor at the break, and a leg that goes silent is held 8 s for the restore. Within the station, no server extension needed. Completes the open points of the individual call handover of PR #30 (David Harcus, MM7FDM) for two radios of the station; an announced change to the peer's own cell no longer pre-provisions a second leg there.
- **Who may use a group, from the Brew server.** With a brew-server that offers `group-access` the station gets each group's lists live (allow only these ISSIs or block these, and "RX only" for every radio or for some) and enforces them itself: a radio the group does not admit cannot attach (`D-LOCATION UPDATE ACCEPT` / `D-ATTACH/DETACH GROUP IDENTITY ACK` list it as refused, "Temporary 1 detachment", clause 16.8.2, table 16.52), an RX-only radio joins the call without the right to ask for the floor (clause 14.8.43) and its PTT gets "transmission not granted" (clause 14.5.2.2.1 b)); a radio that may not talk cannot start a call on the group either (`D-RELEASE`, cause "Requested service not available"). Emergency calls always pass. Changes on the server's dashboard arrive without a restart; with other servers nothing changes.
- **Server features on the Infrastructure page.** The Brew extensions the server offers show in a collapsible "Server features" list, grouped (Roaming, Calls, Cells, Groups), as pills with a green (offered) or red (not offered) dot, now including `call-handoff`, `group-access`, `issi-check` and `mni` (Multi Network: the server checks whether an ISSI is in use in the other network before registering it there, and takes radios of other networks on stations with `mni`).
- **Migration: radios of other networks on this station (Multi Network, step 6) — tested on air 2026-11-07** (a radio of the Brew server's network, and a radio of a third network linked to the server, 901/1234; a network the server does not have up is refused). With `[multi_network] enabled = true` and the home network (MCC/MNC) listed in `networks`, a radio of another network registers here by migration (ETSI TS 100 392-2 clause 16.4.1.1 case b)): the station answers the first `U-LOCATION UPDATE DEMAND` on the USSI with `D-LOCATION UPDATE PROCEEDING` and a (V)ASSI, and the radio registers on it (clause 16.4.7). Its home groups get a (V)GSSI (clause 16.8.7); groups of this network keep their GSSI. A radio of this network coming back from another one (case c)) registers as usual. With a brew-server that offers `mni` the visitor reaches its home network through the server (see below); with other servers it stays inside the station. `[multi_network]` on turns migration on by itself (BS service details in SYSINFO, clause 18.5.2.1), so `migration = true` in `[cell_info]` is no longer needed for it; the dashboard shows the checkbox ticked and greyed out. Whether a radio migrates or attaches with its own identity in the other network is a radio setting per network (ITSI attach or migration); `Docs/networks.md` explains both, with the Motorola CPS fields. The Brew server's group access rules check a migrated radio of the server's own network under its home ISSI, not its (V)ASSI (the field check refused its group). An individual call or SDS from the server for such a radio reaches it on its (V)ASSI. A group call of the server's network reaches such a cell only on the (V)GSSI of a migrated radio; anything else is dropped, so a group of the server's network is never played out as a group of the cell's network (the field check heard an app's call on a TetraPack cell). Migration from the server's own network onto a `via` cell works on air (Motorola MTP6650, 2026-11-07). So the cell decides the network a radio talks in ("switching networks by cell"): with home 901/9999, on a 9999 cell it is the Brew server's radio, on a 901/1638 cell it migrates and its groups are TetraPack / Brandmeister groups (table in `Docs/networks.md`). Note: a migrated radio that dials only an SSI calls a party of the cell's network (TS 100 392-2 clause 14.2.3: the SwMI takes the missing MNI as that of the current network); to reach its home network it has to send the full TSI. A switch next to the "Networks" heading on the Infrastructure page turns `[multi_network]` on and off (saves and restarts). The card lists the networks the Brew server reports (`SERVICE_NETWORKS`: its own network and the ones it links to, up or down) with "Add network", which takes their MCC/MNC so every station uses the same values, and marks each network: routable, link down, or "Routing with this MCC/MNC not possible" when the server does not reach it (also when the primary network's MCC/MNC is not the server's own). Without the section nothing changes: "Migration not supported", now answered on the USSI as the clause asks.
- **Multi Network with the Brew server (step 7) — tested on air 2026-11-07** (a TetraPack radio on a `via` cell as a visitor: group calls, duplex calls and SDS across the networks). With a brew-server that offers `mni` the station names it in `SERVICE_BTS_INFO` and shows each visitor with its home identity: `SERVICE_MS_NETWORK` before its registration, its home ISSI instead of the (V)ASSI and the home GSSI instead of the (V)GSSI (`SERVICE_GROUP_NETWORK` for groups of this network, `SERVICE_CALL_NETWORK` before a group call of its home network, and with the calling network for individual calls and SDS). The other way round, a group call of the home network comes in on the (V)GSSI and a call or SDS to the visitor on its (V)ASSI. Migration is accepted only from networks the server reaches and has up (`SERVICE_NETWORKS`), and also listed in `networks` if that is set. (V)ASSIs and (V)GSSIs never go to the network.
- **Multi Network: a radio of another network that does not migrate is rejected — provisional, not yet validated on air.** With `[multi_network]` on, a location update that names another network (address extension) but is not a migrating one, e.g. a radio answering a `D-LOCATION UPDATE COMMAND` after its home network was changed, is no longer registered under its bare ISSI (that is a radio of this network) but rejected with "ITSI/ATSI unknown" (ETSI TS 100 392-2 clauses 16.4.1.1 b), 16.4.7.3), so the radio registers again as a migrating one. Without the section nothing changes.
- **Faster late entry after a station change.** The station repeats the group call's D-SETUP as soon as an arriving radio attaches its groups: about 1 s gap instead of 5 s.
- **AIE fix: signalling on the traffic channel (FACCH/STCH) is encrypted.** With air interface encryption (TEA) the messages the station steals from a voice channel (e.g. D-TX GRANTED / D-TX CEASED) went out in clear to radios registered encrypted. The MAC-RESOURCE is now kept as it is until the actual transmit slot and encrypted there with that slot's key stream: ESI instead of the ISSI, KSS(0 to 123) in the first half slot and KSS(216 to 339) for a MAC-END in the second (ETSI EN 300 392-7 clauses 6.4.1 table 6.4 and 6.7.1.2). If it cannot be encrypted it is not sent in clear. Thanks to [lx-dxb](https://github.com/lx-dxb) ([BOST-FlowStation-FACCH-STCH-Air-Interface-Encryption-Fix](https://github.com/lx-dxb/BOST-FlowStation-FACCH-STCH-Air-Interface-Encryption-Fix)).
- **OTAR fix: "Send SCK" from the dashboard reaches the radio.** The dashboard sent every command to CMCE, which dropped the SCK OTAR ("ignoring unsupported control command OtarSck"), so the key never went out on air. The dashboard now has its own channel to MM: SCK OTAR and DGNA go straight to MM, and the dashboard and remote control share one command → entity mapping. Thanks to [lx-dxb](https://github.com/lx-dxb) ([bost-flowstation-otar-fixed](https://github.com/lx-dxb/bost-flowstation-otar-fixed)).
- **No more "-modified" after installing.** The installer no longer changes a file in the checkout, so builds no longer show `-modified`, and local changes no longer block an update.

## v0.5.5 — µCell wizard (SoapyMuCell)

- **µCell wizard.** The wizard and the Setup page can install the `mucell` driver (µCell BB board, not the same as SXceiver): clones/builds SoapyMuCell and the `mu-cell-bb_raspberrypi` overlay, writes `device = "driver=mucell"`, and if the helper prints `NEED_REBOOT` offers to reboot the Pi (`POST /api/system/reboot`) to load the device tree. Gain/antenna families aligned with SXceiver; validation `SoapyDriverFamily::MuCell`.

## Not yet released — Authentication, TEA2/TEA3, OTAR, SDS E2EE, WAP and USRP B210

- **APRS weather stations by SDS (`APRSWX`, PR #40, dn9cho).** The WX service takes a third command: an SDS `APRSWX <CALL>` (e.g. `APRSWX N0CALL-13`) to the service ISSI returns that APRS/CWOP weather station's latest report from aprs.fi (temperature, humidity, pressure, wind and gust, rain, radiation); `APRSWX` without a call uses `default_call`. Optional periodic send, independent of the METAR. New `[aprs_wx]` section (free aprs.fi API key); without a key the feature is off. `APRSWX` rather than `APRS` keeps the latter free, e.g. for position queries.
- **Carrier accuracy and Hytera radios (PR #39, David Harcus, MM7FDM).** Clone SDR boards can transmit one or two kilohertz off frequency; Sepura radios register anyway, but **Hytera** radios (PT580H and similar) never find the cell (antenna crossed out, not one access burst in the station log) and no codeplug setting fixes it. New tool `tools/carrier-offset.py`: sweeps the carrier with an RTL-SDR on any nearby computer, finds the 25 kHz TETRA channel, reports the offset and suggests the `ppm_err` that centres it (ETSI limit 0.2 ppm, under 100 Hz at 438 MHz). Documented in `Docs/carrier-accuracy.md` and the README; the dashboard's PPM field help explains it. Seen on a B210 clone: carrier 1.56 kHz low, two Sepura registered, a PT580H Plus silent until the carrier was corrected to under 50 Hz.
- **Several networks in one station (`[networks]`, PR #38, David Harcus, MM7FDM) — tested on air 2026-11-07** (a 901/1638 `via` cell next to a 901/9999 cell on one station). A station can serve several TETRA networks at once, each with its own identity (MCC/MNC) and its own Brew core or none. Each cell is bound to one network (`network = "…"` at the root for the primary cell and in each `[[cells]]`) and broadcasts that network's identity, so a user who selects a network on the radio lands on that network's cells and is routed to its core: for example one carrier on TetraPack (901/9999) and another on another core (901/1234). A network without a core is local: its cells are switched inside the station (group and individual calls, SDS and roaming between them) with no server. Each network with more than one cell has its own site switch, hosted on the primary cell when it serves the network and otherwise on the network's lowest-numbered cell. Sibling cells of another network are announced as neighbours with their MCC/MNC. The Cells card shows each cell's network and the state of its link; `CellsSnapshot` adds `network` and `link_up`. Without a `[networks]` section nothing changes. Documentation in `Docs/networks.md`. Pending: routing by the radio's home network on a single carrier (MNI in U-LOCATION UPDATE DEMAND) and validation with two carriers and a radio with both networks programmed.
- **Multi Network: a network reached through the Brew server (`via`), editable on the dashboard.** Tested on air (radio selecting 901/1638 on a `via` cell, registered at TetraPack through the brew-server). Builds on "Several networks in one station" (PR #38, David Harcus, MM7FDM). A `[networks.<name>]` entry with `via = "<network>"` instead of its own `[brew]` is reached through that network's Brew server (Multi Network "Infrastructure"): its cells broadcast its own MCC/MNC (ETSI TS 100 392-2 table 18.17), connect with the other network's login, and name their radios and groups with this network towards a brew-server that offers `mni`, which registers them there, e.g. on its TetraPack link. So a radio whose home is 901/9999 that selects 901/1638 registers on that cell and works in 901/1638; the station holds no credentials of that network. New "Networks" card on the Infrastructure page (name, MCC/MNC, reached: own server, via, local) and a "Network" column per cell; the first network added turns `[net_info]` + `[brew]` into the network `home`, and removing a network moves its cells back to the primary cell's network in the same save. A radio of the server's own network may also migrate onto such a cell (with `[multi_network]` on; tested on air 2026-11-07). With several networks only the cells of a network count as its station's carriers for roaming, and the site switch of a network hosted on an extra cell uses that cell for its fallbacks.
- **Individual call (private/duplex) handover without interruption — provisional, not yet validated on air.** A private or duplex call no longer has to drop when the radio changes cell mid-call: the site switch pre-provisions the restored leg on the target cell (with a traffic channel allocated and open) and CMCE matches it by ISSI pair, answering `U-CALL RESTORE` with `D-CALL RESTORE` and a channel allocation that takes the radio to the new carrier. **Pending:** voice re-routing in the switch and cleanup of an aborted handover; not yet validated on multi-cell hardware. *(Completed in v0.5.6 for calls with a Brew party and between two radios of the station, announced or not; see "Multi-cell" there.)*
- **SDS delivery ticks in the console.** SDS-TL delivery reports a radio sends to the dispatcher's ISSI (or 9999) are no longer dropped as "not registered locally": they are matched to the sent message by its message reference, and the SDS log and the console's new "Sent" view show ✓ sent, ✓✓ delivered or ✗ rejected. Log entries keep `message_ref` and `delivered`; new telemetry event `SdsReport`.
- **Radio names.** "Name" button in the radios table and in the dispatch console list to give an ISSI a name (stored in `radio_names.json` next to the config, API `GET/POST /api/radio-names`). The name is shown wherever that ISSI appears, ahead of the RadioID callsign, and the receiving group chip shows who pressed PTT ("▶ Dave (2358245)"); the dispatch state includes `rx_issi`.
- **Scan list with names and import from file (dispatch console).** Each TG can carry a name and is shown as "World Wide (91)" in the chips and the call strip. "Import file" button (CSV, TXT or JSON: `World Wide (91)`, `World Wide,91`, `91,World Wide` or `{"name":"World Wide","gssi":91}`) and "Export" to CSV; optional name field when adding a TG by hand.
- **Fix: uplink slot numbering after "Stack is N slot(s) behind the SDR clock".** When the stack clock was advanced to catch up with the SDR, the uplink demodulators did not move with it, so from then on every burst from the radios was labelled one slot late: radio voice landed in a slot without a circuit (inactivity timer 3 s into every call, nobody in the group heard anybody), private calls never got set up and SDS between radios were never reassembled until a restart. Now the stack and the demodulators advance together: slots the demodulator skips because of lost samples are replicated in the stack without waiting for RX, and any other advance of the stack also skips one air slot in the uplink demodulators.
- **Radio authentication (TAA1, EN 300 392-7 clause 4).** The station can challenge each radio with its 128-bit key K at registration (`[security] authentication = off | optional | required`, with mutual authentication). Keys are stored per ISSI in `[[security.subscribers]]`. New crate `tetra-security` with HURDLE-II, TA11/TA12/TA21/TA22/TA41/TA51/TA52/TA61 and TB4/TB5, checked against public test vectors. Radios that pass show the **AUTH** badge in the radios table.
- **TEA2 and TEA3** in addition to TEA1 for class 2 encryption (`ksg = 2 | 3`). TEA1 stays for research and interoperability and is flagged as weak (it keeps only 32 bits of key).
- **SCK OTAR (clause 4.5.2).** Delivers the static key to a radio over the air, sealed with that radio's K (TA41 + TA51); the radio's answer (U-OTAR SCK RESULT) is shown in the panel. With `class = 1` and a key configured, the key is staged for OTAR only and the cell stays clear, so the fleet can receive the key before encryption is switched on.
- **Security page** in the panel: running vs saved state with one-click restart, authentication mode, subscriber key table with key generator, encryption (algorithm, SCK, number, version, clear groups), "Send SCK" per radio and to all connected radios; **Security** column in the radios table and SECURITY row in the sidebar.
- **USRP B210 (UHD):** "Install USRP (UHD)" option in the wizard and the installer, correct full-duplex defaults (TX on TX/RX, RX on RX2, PGA 40 dB), open FPGA image for the Kintex-7 clones (`fx3 is in state 5`), .deb package dependencies and documentation.
- **End-to-end encryption (E2EE) of SDS.** Off by default (`[security.e2ee]`): seals the content of status and text messages between radios with AES-128/256 in CTR mode and an AES-CMAC MAC (encrypt-then-authenticate), independent of TEA air encryption. Meant for private systems; on the amateur network it ships as a feature even if unused.
- **WAP page with live status.** The access point page shows real activity — SDS seen, overall signal level, registered radios and age of the last radio activity — with configuration documentation for operators. Adds a **per-radio table** that separates group activity from individual/private.
- **Fix: WAP packet data channel (PDCH, PR #37, David Harcus, MM7FDM) — provisional, not yet validated on air.** When granting the data channel, the station moved the radio to a slot that was still announced as unallocated and sent the WAP reply on the main control channel, which the radio no longer listened to, so the page never arrived. The slot is now announced as an assigned control channel while a radio is on it, and everything addressed to that radio (WAP reply, link acknowledgements, incoming individual calls and SDS) is sent on the data channel. The PDCH moves to slot 4 so as not to clash with voice, which is assigned from slot 2 and always has priority. SN-RECONNECT is answered, so a data session continues after a change of cell.
- **Fix: disabling the WAP no longer stops the station from starting.** `[cell_info.wap_ip].enabled` becomes the only master switch of the WAP; with the WAP disabled the BTS starts normally (before, it failed at startup).
- **Offline position map (LIP).** The map library (Leaflet) is served by the station itself, so the location map works without Internet access.
- **A config error no longer stops a running station.** When the extra cells are loaded, a cell with an invalid config is skipped with a warning instead of aborting the start of the whole station.

## v0.5.4 — Ambience listening (SS-AL) and location request

- **Ambience listening (SS-AL, ETSI EN 300 392-12-21).** New dispatch feature: the station accepts the `AmbienceListen` command from the control channel (brew-server) and recognises the ambience listening service byte the console sends. It sets up a direct simplex individual call to the target radio with the notification indicator "AL operation" (value 3, EN 300 392-9), so a supporting radio connects and opens its microphone on its own, without user action. The radio **indicates the call** like any other (it is not covert). The radio's audio reaches the console and, being a receive-only call, is no longer cut at 30 s. `enable: false` releases it. Validated on air with an MTH800.
- **Location request (LIP).** Dispatch can ask a radio for its position (once or periodically) and the LIP report reaches the console that asked for it. Before, with LIP forwarding active, the report went only to the forwarding ISSI and the console that asked never got it.

## v0.5.2 — Multi-cell: RF per cell and version in telemetry

- **RF page per cell.** Each extra cell now sends its spectrum, constellation, waterfall, signal quality (EVM, PAPR, carrier leakage, bandwidth) and SDR health (temperature, gains). Compact tabs at the top of the RF page choose the cell; each cell keeps its own waterfall history.
- **Station version in telemetry.** New event `StationVersion` (version, build and base version) on connecting to the telemetry server; brew-server shows it next to the BTS IP.
- **Less telemetry traffic.** Spectrum and constellation (~5 KB, five times a second per cell) are no longer sent to the telemetry server; only the local RF page uses them. EVM, PAPR and SDR health are still sent, per cell (`CellRf`).

## v0.5.1 — Multi-cell: network SDS and cell telemetry

- **Network SDS to radios on extra cells.** An SDS arriving over Brew (including brew-server's SMS Center) for a radio registered on an extra cell was dropped without an answer; now it is delivered on its cell and Brew gets the `SDS_REPORT`.
- **SDS between cells logged once.** The cell that receives it from another cell no longer logs it again as a network SDS in the SDS log or in telemetry.
- **Cell telemetry.** New event `CellsSnapshot` every 10 s (also on single-cell stations): carriers and frequencies, colour code, location area, neighbours, SDR, RF state and the radios registered on each cell. brew-server shows it in its telemetry panel and resyncs its registration list from it after a reconnect.

## v0.5.0 — Multi-cell: one station, several SDRs

First multi-cell version. One station, several SDRs: each SDR is one more TETRA cell (e.g. a Pi with two Pluto+). Complete in code and tests, **not yet validated on air**; single-cell configs work as in v0.4.4.

**Configuration and startup**
- New `[[cells]]` entries (id 1-7): inherit `[cell_info]`, carry their own `[cells.soapysdr]`. Unique carriers, same `freq_band` and `custom_duplex_spacing`, and `device` mandatory on every cell (the primary too). Single-cell configs do not change.
- Each cell runs its own radio stack on its own thread and SDR.
- Dashboard: **Cells** card on Home (RF state, carriers, SDR, radios) with SDR scan, adding and removing cells (restart).

**Linked cells (with Brew or LST active)**
- Group calls, from the network or from any radio, on every cell with members; one talker per group across the site; an emergency call takes over from a talker on another cell.
- Individual calls and SDS between cells; group SDS reaches members on every cell. Only what is for nobody on site goes out to Brew; groups in `local_ssi_ranges` link cells without going out to Brew.
- Asterisk (SIP) and WX/METAR from every cell; WX changes in the dashboard apply to all of them.
- Voice between cells goes through a jitter buffer and is played out at the TDMA pace of the receiving cell.

**Mobility**
- Each cell advertises the others as neighbours (announced and unannounced reselection), with carrier extension and maximum power where they differ.
- On registering on another cell, the radio is silently dropped on the old one and restores its group call on the new one.
- Announced handover: U-PREPARE → D-NEW-CELL (or D-PREPARE-FAIL); the target cell joins the radio's group calls in advance; the registration forwarded in U-PREPARE (type 1) is processed on the target cell and its answer goes inside D-NEW-CELL; U-RESTORE → D-RESTORE-ACK / D-RESTORE-FAIL.

**Dashboard and telemetry**
- The registered radios table shows every cell (badge C0/C1…) and the calls page includes the calls of every cell.
- Telemetry: new event `MsCell` (cell of each registration); calls on extra cells use station-own identifiers (from 0x4000).

**Changes for every station (single-cell too)**
- The station ignored all uplink MLE PDUs; now it answers U-PREPARE (D-PREPARE-FAIL if there are no neighbours) and U-RESTORE.
- D-NWRK-BROADCAST with neighbours carries configurable reselection thresholds/hysteresis (`[cell_info.cell_reselect]`, default 20/10/10/6 dB); before, always 0.
- `tetra-entities` tests repaired (`CallOrigin` import, Brew config in the preemption test) and `Cargo.lock` synced.

**Still to check on air:** bit order of the reselection parameters and of the carrier extension; individual calls that do not survive a cell change; CPU/bandwidth with several SDRs on a Pi.

## v0.4.4 — Dashboard ports: presets and stable binds

Port choice without fighting nginx/apache or spamming ERROR in the log.

- Installer (SSH/TTY): asks **Standard (80→443)** or **High port (HTTPS only, 8443)**; `BOST_DASH_PORTS=standard|high` without a TTY. Existing configs are not touched.
- System → Panel access: preset selector + Apply & Restart (new URL after restart).
- `port = 0` disables the HTTP redirect. OTA migration only if `port = 8080` without `https_port`.
- Legacy 8080/8443 listeners only in the :443 layout, fail-soft (no endless retries). Canonical bind: conflict → hint + retry 60 s.
- Validated in the field. Promoted to the **stable** channel (`main` / `bost`); `beta` at the same tip.

## v0.4.3 — LST SDS: hide delivery ACK in the log

- SDS-TL SHORT REPORTs (delivery confirmation from the MS) are no longer recorded in the SDS log/inbox.
- Avoids the ghost `[text]` row right after an SDS sent from dispatch.
- Validated in the field (MS↔dispatch private/group, origin `operator_issi`). Promoted to the **stable** channel (`main` / `bost`); `beta` at the same tip.

## v0.4.2 — LST SDS: dispatcher identity and ACK

LST dispatch SDS stops faking delivery to 9999 and uses the operator's ISSI.

- With LST active, SDS from the roster/panel go out with `source_issi = operator_issi` (not 9999).
- Incoming SDS to `operator_issi` are absorbed with an SDS-TL SHORT REPORT (the walkie stops flagging a send error).
- Blind absorption of SDS-DATA to 9999 removed: standard route (local / Brew / undeliverable). WX and U-STATUS to 9999 unchanged.
- LST inbox: only private messages for the dispatcher (no dual 9999 filter).

## v0.4.1 — Brew WiFi: leave mid-QSO like Ethernet

Same Ethernet/WiFi logic; with WiFi latency the MS could stay Local owner while Brew was talking, and red/TG change tore down the circuit (orphan media + U-SETUP on top).

- On Brew preempt, ownership Local→Network.
- U-DISCONNECT from the owner only soft-leaves if Brew has the floor (personal D-RELEASE; group stays up).
- No listeners + Brew active → Hold / LATE ENTRY (also if origin is still Local).
- Local release with brew_uuid → NetworkCallEnd before closing the circuit (anti-zombie DL).
- Owner with local floor: ETSI teardown unchanged.
- Validated in the field (WiFi Hold → LATE ENTRY). Promoted to the **stable** channel (`main` / `bost`); `beta` at the same tip.

## v0.4.0 — Host network, Dual Carrier GUI and stable channel

Minor series bump (no rebrand to PTBS yet): new network capabilities in the GUI and consolidation of what was validated in beta.

### Network page (formerly WiFi)

- **Network** menu with a hybrid Ethernet+WiFi icon (overlaid, LST style).
- **Links** section: ethernet/wifi interfaces with IP(s) and a **default route** badge.
- Management of **Ethernet** profiles (connect / disconnect) through NetworkManager.
- WiFi (current connection, saved networks, available) in **a single card** with separators.
- NM states and the "Wired connection" profile translated to the GUI language.
- API `/api/network/*` (overview + ethernet); `/api/wifi/*` unchanged.

### U-STATUS (walkie → ISSI 9999)

- `ip` / `info` list **all** host IPs (`eth0=…*`, `wlan0=…`; `*` = default route).
- **Multi-line** answer (CR/LF allowed in text SDS).
- Fast enumeration with `getifaddrs` (no `nmcli` on the radio thread — avoids a stack crash).

### Dual Carrier (TMO Cell)

- Dual Carrier configuration in the GUI (Config → Advanced RF), limited to the Fs passband.
- Home / BTS Details: Active/Off state, secondary mini-tiles, MCCH/BCCH order.

### Repo / OTA

- Removed the sync workflow with upstream FlowStation (force-push to `main`).
- Promoted to the **stable** channel (`main` / `bost`); `beta` at the same tip.

## v0.3.47 — Multi-line U-STATUS IP

- Text SDS allows CR/LF (they used to be filtered).
- Status IP: `Host IP` and each interface on its own line (`eth0=…*`, `wlan0=…`).
- Network page + U-STATUS IP fixes (v0.3.44–0.3.47) promoted to the **stable** channel (`main` / `bost`).

## v0.3.46 — Fix: U-STATUS IP does not block the stack

- The IP Status/info no longer calls `nmcli` on the radio thread (it caused "Too late to produce TX block" and a stack crash).
- Lists IPs with `getifaddrs` + `primary_ip()` (fast, like the temperature Status).

## v0.3.45 — Network: icon, NM i18n and unified WiFi

- Network menu icon: Ethernet jack and WiFi arcs overlaid (LST style), wider arcs.
- Page section "Network" (formerly "Integrations"); WiFi in a single card with separators.
- NM states (`connected`, …) and the "Wired connection" profile translated to the GUI language.

## v0.3.44 — Network page: Ethernet + WiFi

- The **WiFi** tab is renamed **Network** (hybrid Ethernet+WiFi icon).
- New **Links** section: every ethernet/wifi interface with IP and a **default route** badge.
- Management of **Ethernet** profiles (connect / disconnect) through NetworkManager.
- The WiFi block (connection, saved, scan) stays below.
- U-STATUS `ip` / `info` list the IPs per interface (`eth0=…* wlan0=…`; `*` = default route).

## v0.3.43 — Dual Carrier: mini-tile borders + stable promotion

- Carrier / TX / RX / Duplex frames inside Dual Carrier a bit darker (better contrast).
- Dual Carrier GUI (v0.3.38–0.3.43) promoted to the **stable** channel (`main`).

## v0.3.42 — Dual Carrier: same background as the rest

- The Dual Carrier card uses the same flat background (light theme) as Registration Access / BTS tiles.

## v0.3.41 — Dual Carrier: a single card

- Carrier / TX / RX / shift of the secondary go **inside** the Dual Carrier card (no separate box).
- State: **Active** (bold green) / **Off** (bold orange); the text "secondary carrier #…" is removed.

## v0.3.40 — Dual Carrier UI: TS order + mini-tiles

- In BTS Details, the **MCCH (main)** row goes on top and the **BCCH secondary** below.
- The secondary's mini-tiles (carrier, TX, RX, shift) appear **under Dual Carrier** when it is active (Home already fills them).

## v0.3.39 — OTA fix: encoding in server.rs

- Fixes corrupt UTF-8 literals in the dashboard's mojibake detector that stopped `tetra-entities` from compiling during OTA (v0.3.38).

## v0.3.38 — Dual Carrier in TMO Cell (GUI)

- Dual Carrier is configured in **Config → Advanced RF** (checkbox under Main carrier; the secondary only appears when ON).
- The secondary is **limited to the passband** of the SDR's real Fs (or 600 kHz by default); enabling it saves Fs + midway centres to TOML and the Cell profile.
- In **TETRA BTS Details**: "Configure…" button (no switch) and **mini-tiles** of the secondary (no., TX, RX, shift) when it is active.

## v0.3.37 — Mid-report overflow → immediate D-ATTACH

- If the U-ATTACH carries *group report not complete* and >12 GSSIs (MXP600), after the ACK for 12 the rest are affiliated at once with a **SwMI D-ATTACH** (no new group report is requested).
- If the following amendment arrives truncated (`BufferEnded` on parsing), the rest saved from the previous PDU is used for the same D-ATTACH.

## v0.3.36 — SwMI attach fallback if the MS does not do multi-pass

- After a group report (§16.8.3), if the MXP600 again sends >12 GSSIs in a single U-ATTACH (no multi-pass amendment), the BTS affiliates the rest and sends a SwMI **D-ATTACH amend** (§16.8.1) with those GSSIs. IOP may ignore it; if it stays at 12, limit the scan list to ≤12.

## v0.3.35 — ETSI multi-pass affiliation (§16.8.3)

- If a U-ATTACH carries more than **12** GSSIs (e.g. MXP600 scan list), after the ACK for the 12 the BTS asks for a SwMI **group report** (EN 300 392-2 §16.8.3) so the MS re-affiliates in several messages (detach-all + amendments).
- Log fixed: it no longer says the MS will retry on its own. Validate on air: scan >12 → more than 12 in "Affiliated groups". If the MS does not do multi-pass after the report, limit the scan list to ≤12.

## v0.3.34 — Restart recovery in Config

- Switch **Restart recovery (proactive)** in Advanced network/timers (live config + TMO Cell profile), with "?" help. Default **off**. After Apply and restart with the check on, the BTS re-registers cached ISSIs without touching the walkie. Reactive recovery (on PTT/TG) stays ON in the engine.

## v0.3.33 — Pending-tail quiet 400 ms

- Fine tuning: Brew post-drain quiet **400 ms** (was 550) after `GROUP_IDLE`.

## v0.3.32 — Brew: do not cut the last syllable when the remote PTT is released

- After `GROUP_IDLE` the `NetworkCallEnd` is **always deferred** (even if the Brew jitter buffer is empty) so UMAC finishes transmitting the last TCH.
- Post-drain quiet ~**400 ms** (tuned in 0.3.33; was 550 / before that 150); keeps the hang time from "swallowing" the tail and releasing it when the next PTT opens.

## v0.3.31 — Brew late entry: DL audio + Hold when leaving the TG

- **Brew audio:** new network calls open the circuit in **SwMI** (before LocalLoopback, meant for LST; remote audio did not go on air).
- **TG change mid-QSO:** if the last walkie leaves the GSSI, the Brew session is **held** (Hold) instead of End; on affiliating again it is rebuilt + D-SETUP.

## v0.3.30 — OTA compile fix (late entry)

- Visibility of `push_control` across CMCE modules + exhaustive match in UMAC for the new late entry SAPs (the release build failed in 0.3.29).

## v0.3.29 — Usable late entry (QSO in progress)

- **Brew:** if a GROUP_TX arrives without affiliated walkies, the call is **held** (pending) instead of dropped; on the first Affiliate the circuit + D-SETUP + audio are set up.
- **Affiliate / TG change:** immediate D-SETUP if there is already a QSO on that GSSI (no waiting ~5 s).
- **LST dispatch:** on affiliating a TG with an active QSO, the console hooks RX (`rx_gssi` green + audio) without new texts.
- **`late_entry_supported`** defaults to **true** in `[cell_info]`; checkbox in Config (Advanced cell) next to System-wide services.

## v0.3.28 — Soft site trunking (DIMETRA / TIP style)

- After a Brew blip all walkies are **no longer** kicked out with `D-LOCATION-UPDATE-COMMAND`.
- On reconnect: subscriber resync to the core (REGISTER/AFFILIATE); COMMAND only **on demand** to one ISSI if a setup via Brew fails within the soft-recovery window.
- Backhaul hysteresis (default **3 s**): short 4G/5G blips do not change the "local area only" menu. Brew calls are released at once; local groups on the cell carry on.
- New `[brew] backhaul_hysteresis_secs` (0..=60).

## v0.3.27 — TetraPack: no re-registration on the first GROUP_TX

- If the core does not announce a version in the handshake (TetraPack), the first call with a mnemonic no longer triggers `BrewReconnected` / `D-LOCATION-UPDATE-COMMAND`.
- That sweep only happens after a real backhaul disconnect→reconnect (still covers PTT denied after a blip).

## v0.3.26 — OTA: RF OFF at the start

- When an OTA update starts the SDR is switched off at once (before compiling), so radios lose the cell cleanly. The final restart opens RF again from the config.

## v0.3.25 — LIP location modal (mobile)

- Each radio keeps only the **Center** button (the duplicated "Center all" text in the card is removed).
- The top **Center all** button is centred, bigger and bold.
- Modal title vertically aligned with the close button (mobile and PC).

## v0.3.24 — OTA fix: borrow in lip_forward_issi

- Fixes E0716 in `brew_routable` (temporary dropped while borrowed) that blocked the OTA build of 0.3.23.

## v0.3.23 — LIP forwarding → Brew + stable dashboard

- **Brew:** in Advanced (profile and live settings), **LIP forwarding** + **target ISSI** right under RSSI export. Every UL LIP (PID 10) is forwarded to that ISSI over Brew, whatever the radios say.
- **Dashboard:** the WebSocket no longer takes a slot of the 32 HTTP connection cap; avoids API/WS timing out after a while and needing a restart.

## v0.3.22 — LIP location: Center all only where it belongs

- **Center all** removed from the modal header.
- On desktop it stays in the header of the actions column; on mobile, between the map and the cards.
- The per-radio **Center** does not change.

## v0.3.21 — Adaptive LST audio + Geo without leaks

- **DL PCM:** only with dispatch taken. In a call/RX active it goes back to **80 ms** (latency); idle drops to **500 ms**.
- **LIP location:** closing the modal destroys the Leaflet map (stops requesting OSM tiles) and `/api/lst/positions` is not queried again until it is reopened.
- Geo modal: redundant bar removed (Center all + ISSI state); **Center** / **Center all** centred in the actions column (on mobile, Center all moves to the header).

## v0.3.20 — Lighter dashboard (Pi)

- Cap of **32** concurrent HTTP(S) connections: keeps aggressive polling / retries from bringing the process down (ERR_CONNECTION_RESET).
- Fewer re-renders for RSSI (debounce 250 ms); timeslot timers 150→250 ms.
- Callsigns / LST status / Geo / service: do not hammer the API if the tab is in the background or the link is down.

## v0.3.19 — LIP location modal

- Title **LIP location** (formerly Geo LIP).
- **Center all** moves to the header of the actions column; on mobile it is shown above the table (the thead stacks).
- Refresh removed (the modal already refreshes every 5 s).
- Close (×) no longer overlaps the title separator on mobile.

## v0.3.18 — Type filter in the SDS log

- Selector All / LIP / Text / Status / Concat / Home / Other next to Export.
- Refresh removed: the log loads when the tab opens and arrives live over WebSocket.

## v0.3.17 — Location on Home (without LST)

- **Location** button in the Registered radios card (Home): same Geo LIP modal as in LST.
- The LIP position store lives in the dashboard (does not depend on the LST Dispatch profile).

## v0.3.16 — Location button in the LST roster

- The **Location** button moves to the Online radios card (replaces the manual Refresh, redundant with the automatic poll).

## v0.3.15 — Geo LIP marker

- Own map pin (CSS, dashboard accent colour); no longer depends on Leaflet's broken PNGs/CDN.
- Correct RadioID callsign in the Geo table.

## v0.3.14 — Geo LIP in LST dispatch

- Decoded LIP positions (SDS PID 10, UL) feed the LST store (`note_position`).
- **Geo** button in the LST console: modal with table + OpenStreetMap map (Leaflet lazy, only when opened).
- Coordinates 0,0 are ignored (initialisation handshake). Needs the LST Dispatch profile active.

## v0.3.13 — LIP decode + remaining Miura

- **LIP:** short reports (SDS PID 10) are decoded to `LIP position: lat, lon` (ETSI TS 100 392-18-1). GeoAlarm/Telegram and the SDS log no longer see the empty payload.
- **Miura (rest):** `mon_pattern` / MPN 1 in channel allocation (long PTT on Sepura); D-RELEASE also over FACCH on the traffic timeslot.

## v0.3.12 — OTA bridge to PTBS

**Do OTA once** (Stable or Beta channel). This version prepares the migration to the **PTBS** product (*Personal Tetra Base Station*).

- The **Stable** channel now follows git branch **`main`** (before `bost`). Branch `bost` still receives this bridge so current installs can update.
- OTA recognises checkout `/opt/ptbs` (preferred) and `/opt/bost-flowstation` (legacy).
- Installing the binary also refreshes `/usr/local/bin/ptbs` next to `bluestation-bs`.
- Rebrand announcement in the README and OTA messages. The UI brand stays Bost FlowStation until the **0.4.0** cut.
- Migration window: keep the device updated; in a few days the repo/branches/binary will complete the rename to PTBS.

## v0.3.1

- **Affiliated groups:** the chevron (›) panel no longer disappears at once. It stays open until closed (×, click outside, Escape or the chevron again). Before, the roster refresh, scrolling and a 3.5 s timer closed it; the button's native `title` was also confusing on mobile.

## v0.3.0

Stable release (OTA channel **Stable** / branch `bost`). Consolidates the work of the 0.2.4–0.2.41 line: LST dispatch in production, PTT preempt, canonical HTTPS dashboard and field fixes.

### Updating from 0.2.x (stable)

- OTA to **Stable** / `bost` or reinstall with `install-bost.sh` (does not overwrite an existing `config.toml`).
- On startup, if the dashboard was still on the old ports (`port = 8080`), it is migrated to `port = 80` + `https_port = 443`. Open **`https://<IP>/`**.
- Silent redirects on `:8080` / `:8443` are kept only for old bookmarks; **install and UI no longer advertise those ports**.
- LST voice codec: if missing, OTA offers a rebuild with libtetra-codec (no SSH).

### LST dispatch (local console)

- Console under Integrations: session claim, dispatcher ISSI, multi-TG scan list, PTT (mouse/touch/space), SDS, roster, activity and SDS inbox.
- Simplex/duplex private calls (outgoing and incoming); call modal/strip.
- ACELP audio through the OTA codec; canonical dashboard on HTTPS `:443` (HTTP `:80` redirects).
- **Preempt / interruption:** LST PTT can take the floor from a local MS (deny → offer → Ready on UL quiet); no circuit teardown; no Motorola display flicker after Ready.
- After a group PTT, the SX/DX private dial no longer stays stuck as "Established" with the GSSI.
- Incoming call modal only in the browser that has dispatch taken (does not bother other dashboard agents).

### Dashboard / Config / network

- HTTPS dashboard `:443` + HTTP redirect `:80` (installer and docs aligned).
- "?" help in Config (TETRA/Brew timers); ISSI whitelist in the Cell profile; TOML fix with 2+ ISSIs (avoids starting in fallback).
- Wi-Fi resilience (NM drop-in, autoconnect, watchdog) since 0.2.2–0.2.3.
- LST/mobile UX polish, navigation icons, Cell × Brew profiles.

### Cleanup in 0.3.0

- Removed the "Open secure console (HTTPS)" button from dispatch (the UI is already served over HTTPS).
- Installer / README / example_config messages no longer publish `:8080` / `:8443`.

## v0.2.7

- **LST Dispatch:** admit group `NetworkCallStart` without Brew (inbound gate). Join only selects the GSSI; PTT opens/closes the call. SDS uses the dispatch ISSI (`source_issi` / `dest_is_group`). Private calls: media ready, duplex UL, visible errors.

## v0.2.6

- Fix LST PTT borrow-checker errors so `tetra-entities` compiles on OTA.

## v0.2.5

- Fix OTA build: import `CfgLstDispatch` / `apply_lst_dispatch_patch` in tetra-config.

## v0.2.4

- **LST Dispatch:** local console under Integrations (browser mic/speaker). Immutable Brew profile "LST Dispatch", 1 session, XOR with real Brew. Group + simplex/duplex private calls + SDS + roster; voice codec if the build includes `asterisk`.

## v0.2.3

- OTA / startup apply the NetworkManager drop-in `bost-wifi.conf` (powersave off) on their own: **no SSH needed**.

## v0.2.2

- **WiFi resilience:** Disconnect uses `connection down` (no longer inhibits autoconnect). On connect, autoconnect + powersave off are forced on the profile. A light watchdog brings a saved profile back up if the link drops with the WiFi radio on.
- Installer: NetworkManager drop-in `bost-wifi.conf` (`wifi.powersave=2`). Check docs in install-and-setup.

## v0.2.1

- U-STATUS config: on PC the commands go back to a single row (code | action | Remove); the compact mobile layout does not change.

## v0.2.0

Stable release with product changes (not just patches). OTA channel **Stable** (`bost`).

- **Mobile dashboard:** shell, System/OTA/Setup, tables, RF/Health, Config, DGNA/Geoalarm/Wi-Fi and integrations usable on a phone (PC layout unchanged except where agreed).
- **More robust OTA:** modal at once, coalesced and cached checks, purge of an empty `.git`, clear messages, post-restart wait that requires "down → up" and leads to login when auth is on (avoids the SPA being "offline").
- **Config / profiles:** Advanced network timers with reset to default (empty = engine default); Live and Cell profiles share the same persistence semantics.
- **Home:** quick Cell × Brew profiles; UI polish (Save at the bottom, empty messages, compact U-STATUS, etc.).

## v0.1.57

- Installer aligned with OTA: fetch with refspec + retries, `reset --hard`, and `ota_channel` per `BOST_BRANCH`.
- README / install docs updated (the curl command is still always from branch `bost`).

## v0.1.56

- OTA: `git fetch` retries on TLS/network drops (e.g. GnuTLS on a Pi).

## v0.1.55

- OTA progress step: short top status, a different tip under the bar and elapsed time in bold.

## v0.1.54

- Human-readable release notes on the update screen (CHANGELOG / Releases).
- The "update available" banner opens the change summary directly.
- OTA modal with a clearer step indicator (channel → notes → progress).

## v0.1.53

- Build fix in the OTA permissions helper (`append` / `&str`).

## v0.1.52

- After syncing the code as root, ownership of the whole source tree is fixed
  (not only `target/`) so `cargo` as user `bts` does not fail on `Cargo.lock`.

## v0.1.51

- On changing channel (e.g. to Beta), the fetch creates `origin/<branch>` correctly
  so the update does not fail with "unknown revision".

## v0.1.50

- Three-step OTA dialog: choose the channel, see the notes and confirm, then progress.
- The channel selector is saved and still feeds the automatic badge / banner.

## v0.1.49

- Fix for a build error in the OTA channel configuration.

## v0.1.48

- OTA channels **Stable** (`bost`) and **Beta** (`beta`).
- Safe sync with `git reset --hard` (recovers force-pushes) keeping `target/`
  for incremental builds.
- If the binary already matches HEAD, it is not rebuilt or falsely restarted.

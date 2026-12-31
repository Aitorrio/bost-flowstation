# WAP packet data (SNDCP) — setup guide

FlowStation can serve **WAP** to a packet-data-capable TETRA radio (e.g. a
Motorola MXP600 with the Openwave browser). Once configured, a radio can:

- activate a **PDP context** (packet-data session), authenticated with CHAP,
- be granted a dedicated **PDCH** (packet data channel), and
- **browse a live base-station status page** over WAP — registered radios,
  uptime, SDS activity and station health.

Under the hood this is the TETRA SNDCP service (ETSI EN 300 392-2 clause 28)
plus an IPv4/UDP stack and a WTP/WSP/WAE gateway on the base station.

---

## The feature is OFF until you switch it on

Switch it on with the switch **WAP gateway** on the dashboard page
**WAP/Packet data**. It works at once, the station does not restart. With Fleet
Control the same switch is on the Brew server (Fleet Control, Edit, card
**WAP / packet data**).

Both write `enabled = true` into the `[cell_info.wap_ip]` section of your
`config.toml`; you can also do that by hand. If the section is absent (or
`enabled = false`), the base station does not advertise or answer packet data
at all — that is by design, not a bug.

## Requirements

There is **one switch**: `[cell_info.wap_ip].enabled = true`. When set, the cell
runs the gateway and advertises `sndcp_service` + `advanced_link` in SYSINFO for
you — you do **not** need to set those flags by hand. Disabling (or removing)
the section is always safe and never affects startup.

| Setting | Where | Value |
|---|---|---|
| `enabled` | `[cell_info.wap_ip]` | `true` to turn WAP on |

The plain `sndcp_service` / `advanced_link` flags under `[cell_info]` are
advisory; the WAP switch drives what is actually advertised and run.

## config.toml

Add this to your `[cell_info]` block (uncomment and adjust):

```toml
[cell_info]
# ... your existing cell settings ...

[cell_info.wap_ip]
enabled                   = true        # the only switch needed to turn WAP on
address                   = "10.0.0.1"  # BS gateway IPv4 the radio targets — MUST be quoted
port                      = 9200        # UDP port the radio sends the WAP request to
response_ttl              = 32          # IPv4 TTL on the downlink reply
max_request_payload_bytes = 1024        # cap on an inbound request, in bytes (1–1024)
brew_page                 = false       # true: show the WAP pages of the Brew server
custom_page               = false       # true: show the web page below instead of the status page
custom_url                = "https://example.org/"
```

### Field reference

| Key | Type | Default | Notes |
|---|---|---|---|
| `enabled` | bool | `false` | Master switch for the gateway. |
| `address` | string | `"10.0.0.1"` | Gateway IPv4 the radio's browser points at. **Quote it** — a bare `10.0.0.1` is not valid TOML. |
| `port` | integer | `9200` | UDP port. `0` is rejected (falls back to the default). |
| `response_ttl` | integer | `32` | TTL on the reply datagram. `0` is rejected. |
| `timeslots` | integer | `1` | Most timeslots of the packet data channel, `1` to `3` (see *Several timeslots*). |
| `max_request_payload_bytes` | integer | `1024` | Inbound request cap; clamped to `1`–`1024`. |
| `brew_page` | bool | `false` | Show the WAP pages of the Brew server, fetched with the login of `[brew]`. Goes before `custom_page`. |
| `custom_page` | bool | `false` | Show the web page `custom_url` instead of the status page. |
| `custom_url` | string | `""` | Address of that web page, `http://` or `https://`. |
| `open_web` | bool | `false` | Radios may open any web page of the internet by an address typed in on the radio, and links of web pages lead on to other web sites (see *Web addresses typed on the radio*). |

`[cell_info.wap_ip]` is a sub-table of `[cell_info]`: it stands after the plain
`[cell_info]` keys, and every line down to the next `[section]` belongs to it.
The section may be in the config only once. The dashboard uses the section your
config documents (the commented block of the example config), with its
documented lines, or adds it at the end of the file.

## Radio-side setup

Point the radio's WAP/Openwave browser homepage at the gateway, e.g.:

```
http://10.0.0.1:9200/
```

Use the same `address` and `port` you set above. The status page is served at
`/` (and `/status.wml`); the browser follows the links from there.

## Addresses of the radios

A radio gets its IP address with its PDP context:

- **Dynamic** (the radio leaves the address to the station): every radio gets an
  address of its own, its ISSI as the three octets behind the 10 in
  `10.0.0.0/8`, e.g. `10.31.110.225` for ISSI 2060001. It is the same on every
  cell and station and after a restart.
- **Static** (an address in the programming of the radio): the radio gets the
  address it asks for. If another PDP context on the cell already has it, the
  station rejects the request with "Static address in use" (TS 100 392-2
  clause 28.3.3.0, table 28.46). What the radio shows then depends on the radio.

A radio has one dynamic address: a second PDP context with a dynamic address is
rejected with "Dynamic address pool empty", and so is a radio whose address
another radio has taken as a static one, or whose address is that of the
gateway (with `10.0.0.1` that is ISSI 1 only). Static addresses are compared
within a cell, not between the cells of a station.

## Several timeslots

With `timeslots = 2` or `3` a radio with multi-slot packet data gets a channel of
several timeslots, and its pages arrive faster. Choose the number on the page
**WAP/Packet data**; it works at once. In the simulation a web page of
7500 letters took 1570 timeslots on one, 846 on two and 626 on three.

- The radio has to name multi-slot channels in its class of MS (TS 100 392-2
  clause 16.10.5). A Motorola MTP6650 does so with the licence and the setting in
  the codeplug. Other radios stay on one timeslot.
- It gets as many as it asks for, at most the number set here. The number is
  agreed on when the radio sets up its advanced link, so switch the radio off and
  on once after a change.
- The channel is TS4, then TS3, then TS2, as far as they are free. Calls take TS2
  first. A call never waits for WAP: it takes its timeslot at once, and the
  station tells the radio which ones are left (clause 23.5.4.2.1). A radio that is
  sending at that moment hears it when it has finished, in the simulation after
  five TDMA frames (0.3 s) at the latest. The channel gets wider again with the
  next request of the radio.
- A radio without duplex cannot receive while it sends. The station holds back
  what it could not hear.

## Group calls while a radio uses WAP

On the packet data channel a radio does not hear the control channel, and it stays
there for about 10 seconds after the last page. The station therefore offers a call
of a group that the radio has attached on the packet data channel too (TS 100 392-2
clause 28.3.4.2 e), with one timeslot as well as with several. A radio that joins the
call asks for the packet data channel again afterwards and loads the rest. In the
simulation it was in the call after 26 timeslots (0.4 s) at the latest. In the
hangtime of a call, when nobody talks, the station leaves the radio on its page.

## A web page of your choice

On the dashboard page **WAP/Packet data** choose **Custom URL**, enter the
address and save. It applies from
the next request on, without a restart. The homepage in the radio stays as it is:
the radio only ever talks to the gateway address, and the station loads the web
page over its own internet connection.

- The station passes on **text, links and forms** (see *Forms: input fields on a
  page* below). Pictures, scripts and logins are left out, so simple pages work
  best. WML pages work too.
- A long page comes in parts, with `<<` and `>>` at the end. `Home` leads back to
  the start page. How large a part is: see *Long pages and larger pictures* below.
- Links work within **the same web site** (the same host, or one below it, on the
  same port). Everything else is shown as text, so radios reach neither the rest
  of the internet nor your network. A web server in your own network works if you
  enter its address. For the rest of the internet see *Web addresses typed on the
  radio* below.
- The station tells the browser of the radio not to keep web pages, so the same
  search asks again.
- The station waits up to 6 seconds for a page and keeps it for 2 minutes. If it
  cannot be loaded, the radio shows the reason and a link to try again; the
  dashboard page shows the same under "Last loaded".
- The status page stays available under `/status.wml`.

## Old radios: WML instead of XHTML

A browser tells the station which kinds of pages it shows. A radio with a browser
of WAP 2, such as the Motorola MTP6650, takes XHTML and gets its pages as before.
A radio whose browser takes WML only (WAP 1) gets every page as WML: the status
page, the pages of the Brew server and web pages. Nothing has to be set for it.

- The station sends WML in its binary form (`application/vnd.wap.wmlc`), as a
  WAP gateway does, or as text if the browser asks for WML as text only.
- Such a radio gets text and links. Pictures and the pages in colour of the Brew
  server are left out.
- The Brew server can name WML or XHTML for all radios of the station, whatever
  their browsers ask for. The station follows it from the next page of the server
  on.
- The journal names what a browser has asked for: `WSP session of ...: answers
  of up to ... octets, pages as WML in its binary form`.
- Not yet confirmed on a radio with a WAP 1 browser.

## Forms: input fields on a page

A page can have a form, for example a search field with a button. The radio shows
its fields, and what is typed in goes through the station to the page the form
names.

- What reaches the radio: text and password fields, selection lists, check boxes,
  radio buttons, the button, and the values a form sends hidden. A larger text
  field becomes a text field of one line. Files cannot be sent.
- The form may be written in XHTML or HTML (`form`, `input`, `select`,
  `textarea`, `button`), or in WML (`input`, `select`, and a `go` task with
  `postfield` elements or with variables in its address). The station turns one
  into the other, so a radio with a browser of WAP 2 can use a WML page and a
  radio with a browser of WAP 1 an XHTML page.
- A form may send with GET or with POST.
- Where a form may lead follows the rule for links: on the operator's page to the
  same web site, on a page of the Brew server to that server and to any public
  web site.
- A form stays whole in one part of a page. One that is too large for a part is
  left out, its text remains.
- In WML one field can feed several tasks; the station gives it to the first
  task that sends it. Decks with several cards are shown as one page.
- A link of WML may lead to a card of its own deck that leads on by itself: a
  card with an `onenterforward` event, or with a timer and an `ontimer` event.
  The station follows that as a browser does, so the link leads where the card
  leads. Where the link sets a variable for that address (`setvar`), the
  address is the one the variable holds. Some search sites for old phones write
  their results that way; such a hit is a link on the radio. A card that only
  leads on to where a variable says is not shown.
- Other timers and events of WML are left out.
- Not yet confirmed on a radio.

## Long pages and larger pictures

An answer to the radio has to fit into one packet, unless the browser of the radio
takes an answer in several packets (segmentation of WTP, WAP-224-WTP clause
7.14). Where it does, the station uses that:

- The text of a web page comes in parts of up to 4000 octets instead of one
  packet each, so a long page needs fewer steps.
- A picture that a link leads to, or that a page of the Brew server shows, is
  passed on up to about 8 kB instead of one packet.
- The station sends one packet, waits for the acknowledgement of the browser and
  sends the next. A packet without an acknowledgement is sent again, twice at most.
- A browser that says at its start that it takes no such answers gets everything
  in one packet, as before. One that says it does but then stays silent or aborts
  loses that one page: load it again. The station remembers the radio until its
  own restart and answers it in one packet from then on.
- A page that the Brew server builds for the radio may fill two packets, so its menu
  has room for an entry on each number key.
- The station tells the Brew server how large a picture may be for the asking
  radio: one packet of its session, or about 8 kB where the browser takes an
  answer in several packets. A server that knows this (brew-server 2.0.15 with
  *Larger pictures*, its page WAP, Settings) cuts its maps and own pictures into
  fewer parts, down to one picture without lines between parts. If the browser
  then refuses the answer in several packets, the station also drops what it
  keeps of the server for that radio: the picture fails once, and the next page
  shows it in parts again. If a radio shows no pictures at all since this,
  switch *Larger pictures* off on the server.
- It needs the advanced link, as the pages in colour do.
- Tested with simulated radios, and the packets are checked with Wireshark. Not
  yet confirmed on a radio.

## Web addresses typed on the radio

Off by default. On the dashboard page **WAP/Packet data** switch on **Web
addresses typed on the radio** (`open_web = true` in `[cell_info.wap_ip]`). It
works at once, without a restart.

- On the radio, use the entry of the browser for going to an address and type it
  in, with `http://` in front if the browser does not add it. What the entry is
  called depends on the radio.
- The browser sends every request to the gateway address, with the whole address
  in it. A request for another host than the gateway is taken as a typed address:
  the station loads that page over its own internet connection and passes on
  **text, links and forms**. Links and forms of such a page lead on to any web
  site, and so do redirects.
- With the switch on, the links and forms of every other web page lead on to
  other web sites too: those of the page you chose, of a site the Brew server
  links to, and the results of a search. Such a link is followed like a typed
  address. A site the Brew server links to may then also redirect to another
  site. With the switch off such links are shown as text and such redirects are
  refused, as before.
- Pictures of such pages are left out, and pages that need scripts do not work.
  Sites made for WAP or for old phones work best.
- Only public addresses are loaded. Private, loopback and link-local addresses,
  and names that lead there, are refused with "Address not allowed", also after
  a redirect. So radios do not reach your own network this way.
- The page you chose stays the start page, and `Home` on every such page leads
  back to it. The homepage in the radio has to be the gateway address
  (`http://10.0.0.1:9200/`): with the switch on, any other host in it would be
  taken as a typed address.
- Think before you switch it on: every radio that uses packet data on the cell
  can then load web pages, and they are requested from the internet address of
  your station.
- Tested with simulated radios. Not yet confirmed on a radio: whether a browser
  has an entry for typing an address depends on the radio.

## Pages of the Brew server

With the choice **Brew server** (`brew_page = true`) the station shows the WAP
pages of the Brew server it is logged in to (brew-server 2.0.12 or newer): a menu
with stations, radios, positions, own pages and links. It is put together on the
server's dashboard under Integrations, **WAP**, with rights per ISSI.

- The station fetches `/brew/wap/` from the host and port in `[brew]`, with the
  same login and the same protection: over TLS if the Brew link uses it.
- It tells the server the ISSI of the asking radio. The server shows a radio
  only what is open for it, while it is registered on this station.
- The login goes to no other server. Links to other web sites are loaded without
  it and do not lead into your network.
- With Fleet Control the choice can also be made on the server (Fleet Control, Edit,
  card **WAP / packet data**). It applies at once and replaces what was set here.
- Pictures of these pages (PNG, GIF, JPEG, WBMP) are passed on where they fit
  into an answer to the radio: 541 octets with small answers, more with larger
  ones (see *Long pages and larger pictures*). Whether they appear depends on
  the radio.
- The pages show what the server has now: the station tells the browser of the
  radio not to keep them, and loads a page again once the radio has gone on to
  another one. Until then it keeps a page for 30 seconds, for its further parts.
  Pictures are kept by the station and by the browser.
- A server with the look **Colours and number keys** (its page WAP, Settings;
  brew-server 2.0.15 or newer) builds pages with a title band, lines and number
  keys; with the look **Text only** the pages are as before. The station
  tells it how much fits into one answer and passes such a page on as it is. The
  answer has up to 1400 octets where the advanced link and the browser of the
  radio take them (TS 100 392-2 clause 28.4.2, WAP-230-WSP 8.3.3), 545 octets as
  before otherwise, and takes about twice as long to load. What a radio draws of
  the colours depends on its browser: the server's picture test has a style test.
- An older server has no such pages; the radio then shows "No WAP pages on the
  Brew server".

## Verifying it works

1. Restart the service and confirm it boots (no config error on the dashboard).
2. On the dashboard, `sndcp_service` shows as advertised in the cell's SYSINFO.
3. From the radio, open the browser homepage — you should get the FlowStation
   status page. The figures (registered radios, uptime, SDS count, health)
   update from live station state.

## Troubleshooting

**"config.toml does not parse — fix it on the Config page first"** (dashboard)
A TOML syntax error. The most common cause is an **unquoted IP address** —
write `address = "10.0.0.1"`, not `address = 10.0.0.1`. Also check the
`[cell_info.wap_ip]` header is placed after the plain `[cell_info]` keys.

**WAP stays off although the config says `enabled = true`**
The section `[cell_info.wap_ip]` is in the config twice, or a setting of
`[cell_info]` stands below it. The station cannot read such a config and starts
from its fallback config; the dashboard shows "FALLBACK CONFIG ACTIVE". Earlier
versions added the section right behind the settings of `[cell_info]` when the
page was saved, far above the documented one. Keep one section and comment out the other. The switch on the page names
the line of the error.

**WAP isn't working but the station starts fine**
Check that the switch on the page WAP/Packet data is on
(`[cell_info.wap_ip].enabled = true`). Enabling it is all that is needed;
`sndcp_service`/`advanced_link` are advertised automatically. (Disabling WAP
never prevents startup — if the station won't boot, it is a different config
error; read the message on the dashboard Config page.)

**The radio can't reach the page**
Confirm the browser homepage host/port exactly match `address`/`port`, and that
the radio has an active packet-data (PDP) context.

**The pages of the Brew server stay text only after a restart of the station**
A radio keeps the session of its browser when the station restarts. Earlier
versions did not notice and answered with text pages until the radio was
switched off and on. The station now tells the browser that it has no such
session (WAP-230-WSP clause 7.1.5), and the browser connects again. If a radio
still shows text only, or an error, switch it off and on once.

**A long page fails once, and from then on pages come in short parts**
The browser of the radio said it takes answers in several packets and then did
not acknowledge them. The station has noticed and answers this radio in one
packet until the station restarts. Nothing to set; load the page again.

**Only one of two radios gets packet data**
Both are programmed with the same fixed IP address. The station gives an
address to one PDP context only and rejects the second radio. Give each radio
its own address, or let the station choose (dynamic address).

**The page loads only sometimes, or stops when a call starts**
Packet data uses timeslot 4 of the main carrier while a radio is browsing, and
voice always has priority: a call that needs that slot (the third simultaneous
call on the carrier) ends the data session, and a radio cannot start one while
the slot carries a call. The radio retries by itself once the slot is free.

## How it uses the air interface

- A radio asks for packet data on the control channel and is moved to the packet
  data channel on **timeslot 4**. The other traffic slots stay free for voice,
  which is allocated from timeslot 2 upwards.
- While it is there, calls and text messages addressed to that radio are sent
  to it on the packet data channel, so it does not miss them. Group calls are
  announced on the main control channel only; the radio picks them up when it
  returns, at most about 10 seconds after its last page request.
- A radio that moves to another cell of a multi-cell station mid-session carries
  on there without activating a new context.
- The browser names the kinds of pages it shows in the Accept headers of its
  session (WAP-230-WSP clause 8.4.2.7). Without XHTML among them the station
  answers with WML: a deck of one card as WBXML (WAP-192-WBXML clause 5, tokens of
  WAP-191-WML clause 14.3), or as text with its prologue (WAP-191-WML clause
  11.1). The deck names WML 1.1. Its tokens are read in the text of WML 1.3 and taken to
  be unchanged since WML 1.1, which is not checked against the text of WML 1.1.
- The browser of a radio opens a session with the station and agrees there how
  large an answer may be. The session stays when the radio ends packet data and
  starts it again. A station that does not have the session of a radio, after
  its restart or when the radio comes from another cell or station, tells the
  browser so, and it connects again.

See also: [install-and-setup.md](install-and-setup.md).

---

*WAP packet-data (SNDCP) gateway and status page by **David Harcus, MM7FDM**.*

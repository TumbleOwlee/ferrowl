![Banner](./images/ferrowl-banner.svg)

# Ferrowl - TUI Modbus + OCPP Server/Client

[![Claude](https://img.shields.io/badge/Claude-D97757?logo=claude&logoColor=fff)](#) [![status-badge](https://github-ci.code-ape.dev/api/badges/3/status.svg?workflow=check)](https://github-ci.code-ape.dev/repos/3) [![status-badge](https://github-ci.code-ape.dev/api/badges/3/status.svg?workflow=nightly)](https://github-ci.code-ape.dev/repos/3)

Ferrowl is a TUI application, written in Rust, to simulate both **Modbus** (Client, Server and a passive bus Monitor) and **OCPP** (Charging Station / CSMS) devices. Create configurations on the fly, save and load configurations or sessions to set up multiple Modbus or OCPP instances side by side. The aim is to provide a technical but intuitive interface that can run on any device without an available GUI environment.

If you prefer a GUI application, this tool is not the right choice. For Modbus, refer to a GUI application like [QModbus](https://github.com/ed-chemnitz/qmodbus/).

> [!WARNING]
> Prior to **v0.4.0** the application was based on a draft implementation. Over time additional features were added but messed up the architecture and made it difficult to add new views, dialogs and support of multiple instances. Thus, starting with **v0.4.0** the application got a full rewrite. This also affects the configuration files and their management. You can migrate configuration files created by versions prior to **v0.4.0** using the `migrate` subcommand - e.g. `ferrowl migrate -i old-config.json -o new-config.json` (supports JSON and TOML as input and output).

## Goal

Provide a CLI application to simulate Modbus Servers and Clients, passively observe traffic on a Modbus RTU/ASCII bus with a read-only Monitor role, as well as simulate OCPP Charging Stations and Central Systems (CSMS, OCPP 1.6, 2.0.1 and 2.1), visualize the states of all registers and charging-station fields, make manipulation available and provide script based simulation capabilities - e.g. utilize the tool to simulate EVSEs over Modbus or OCPP.

## Architecture

The project is organized as a Cargo workspace and builds the `ferrowl` binary.

The crate dependency graph, each crate's responsibility, and the runtime data-flow
and concurrency model are documented in [`ARCHITECTURE.md`](./ARCHITECTURE.md).
Authoritative, per-capability behavior lives under [`docs/specs/`](./docs/specs/).

## OCPP

Alongside Modbus, Ferrowl simulates **OCPP** charging infrastructure over JSON-on-WebSocket. Both protocol versions and both roles are supported:

- **Versions:** OCPP **1.6**, **2.0.1**, and **2.1**.
- **Roles:** **Charging Station** (client, connects out to a CSMS) and **Central System / CSMS** (server, accepts incoming stations and tracks each connection).

Supported capabilities (grouped by area):

- **Transactions & metering** — start/stop transactions, `MeterValues`, live connector state (status, phases, voltage, per-phase current, power, energy).
- **Reservations** — `ReserveNow` / `CancelReservation`, per connector.
- **Authorization** — RFID accept-lists, both station-wide and per-connector, plus local-list management.
- **Smart charging** — charging profiles and per-purpose charge limits, including stack-level reject.
- **Remote control** — remote (1.6) / requested (2.0.1, 2.1) start & stop, availability changes, reset, message triggers, firmware update and diagnostics.
- **OCPP 2.0.1 extras** — variable get/set and monitoring, display messages, certificate management, and the EVSE/connector object model.
- **OCPP 2.1 extras** — DER control (get/clear/set), tariffs, priority charging, settlement and web-payment notifications, battery swapping. Most 2.1-only actions get a typed send dialog; a few whose payload is an inherently nested/repeated structure (battery data, certificate-chain-status requests, DER-control reports, full tariff objects, periodic-event-stream setup, dynamic-schedule updates) stay on the raw-JSON editor.

In the TUI each OCPP module shows a connector/station table, a scope-filtered action list with per-version send dialogs (typed value editors plus a raw-JSON mode), and a capped message log that can be mirrored to a file via `:log`. Simulation behaviour is scripted in Lua for both roles — see [Lua Support](#lua-support).

## Nightly Build

This repository provides an updated Nightly build - available on the Release page. Prebuilt executables are provided for Unix and Windows.

## Quickstart

This project is written in Rust, thus you will have to install the Rust toolchain to compile it. Just follow the instructions on [rustup.rs](https://rustup.rs/) to set up the environment. Afterwards you are able to compile this project from source using the following command.

```sh
cargo build --release
```

Alternatively, you can also run it directly using the following command. Please refer to `--help` for all available runtime options and to the Release page for prebuilt binaries.

```bash
# Build and run
cargo run --release

# Or with the application already built
ferrowl

# Or in demo mode
ferrowl --demo

# Or with an existing session file
ferrowl --session session.toml

# Or with a device configuration only (starts a TCP client polling 127.0.0.1:5020,
# matching the --demo server; use --module for a custom endpoint or role)
ferrowl --device device.toml
```

If started without any additional parameters, the module setup dialog is shown. After the module is created, you can add registers using the `:add` command. To create an OCPP module instead, choose the OCPP type in the `:new` setup dialog.

The bundled `session.toml` wires up a CSMS plus a Charging Station pair (`csms-demo.toml` / `cs-demo.toml`), so `ferrowl --session session.toml` brings both OCPP modules online at once.

> [!IMPORTANT]
> You can use *VIM*-like table navigation or alternatively the arrow keys. You can exit using the `:qa` command. Typing `:` will automatically switch to command mode. See the shown overlay for all available commands.

## Headless / CI mode

`ferrowl run` starts the same modules the TUI would, without ever drawing a screen — useful for
CI pipelines and scripted smoke tests. It accepts the same `--session`/`--module` specs as the
TUI, plus an ad-hoc `--ocpp` flag, and streams every module's log to stdout as
`[<timestamp>] <module-name> | <line>`. A module's script output (`print`, `C_Log`, `[sim]`
errors) streams as `<module-name>/script`.

```bash
# Run a session file for 30 seconds, mirroring the log to a file too
ferrowl run --session session.toml --duration 30 --log-file run.log

# Run an ad-hoc Modbus server until Ctrl-C
ferrowl run --module name=evse-1,device=configs/evse.toml,transport=tcp,ip=0.0.0.0,port=502,role=server

# Fail fast if a Lua sim script raises during the run
ferrowl run --session session.toml --duration 30 --exit-on-error
```

Exit codes:

| Code | Meaning |
| --- | --- |
| `0` | Ran clean — `--duration` elapsed, or Ctrl-C was received, with no `--exit-on-error` hit. |
| `1` | Startup failure — a module's device config failed to load, or `start` reported an error. |
| `2` | Command-line usage error (a mistyped flag), distinct from the `--exit-on-error` trip below. |
| `3` | `--exit-on-error` was set and a drained log line had level Error, e.g. a Lua script error (`[sim]` prefix) or the first failed connect, dial, bind or serial-open attempt of any module, even when `reconnect` would have recovered it (start peers first, or omit the flag). All modules are stopped first. |

On any exit, every module that started is stopped first (best-effort).

## Bridge mode

`ferrowl bridge` relays Modbus requests between two independently-configured interfaces without
the TUI, session file, or Lua/sim framework — an upstream interface bridge mode serves (answering
requests, like a real device) and a downstream interface it connects to as a client, forwarding
every request it receives on the upstream side and relaying the answer back unmodified. Useful
for placing a TCP-only master in front of a serial-only device, or vice versa.

```bash
# Place a TCP master in front of a serial-only device
ferrowl bridge --upstream transport=tcp,ip=0.0.0.0,port=502 \
               --downstream transport=rtu,path=/dev/ttyUSB0,baud=19200

# Bridge two TCP-only sides, restricting which slave ids are answered
ferrowl bridge --upstream transport=tcp,ip=0.0.0.0,port=502,unit_ids=1,3,5-8 \
               --downstream transport=tcp,ip=10.0.0.5,port=502

# RTU or ASCII framing carried over TCP, on either side, mixed freely with tcp/rtu
ferrowl bridge --upstream transport=rtu_over_tcp,ip=0.0.0.0,port=1502 \
               --downstream transport=ascii_over_tcp,ip=10.0.0.5,port=1503
```

Both `--upstream` and `--downstream` are required and use the same `key=val,...` mini-language as
`--module`. `transport` selects the interface's transport — `tcp` (default), `rtu`,
`rtu_over_tcp`, or `ascii_over_tcp`; `tcp`/`rtu_over_tcp`/`ascii_over_tcp` take `ip`, `port`, and
the TLS block form's fields flattened to dotted descriptor keys — `tls.mode`, `tls.identity.source`,
`tls.identity.cert_file`/`tls.identity.key_file`, `tls.verification.verify`,
`tls.verification.ca_files`/`tls.verification.extra_ca_files`, the latter two taking `;` rather
than `,` between multiple files since `,` already separates descriptor keys (e.g., on an
`--upstream` (server) descriptor,
`tls.mode=mutual,tls.verification.verify=ca-files,tls.verification.ca_files=ca1.pem;ca2.pem`; a
`--downstream` (client) descriptor at `tls.mode=mutual` additionally needs
`tls.identity.source=files,tls.identity.cert_file=...,tls.identity.key_file=...`, since an
unset `tls.identity.source` there defaults to `ephemeral`, which a client identity rejects);
`rtu` takes `path`, `baud`, `parity`, `data_bits`, `stop_bits`; a `tls.*` key on an `rtu` descriptor is a setup failure (exit 1) naming the offending key, even `tls.mode=none`, since TLS is scoped to the TCP-socket transports above. Every transport also accepts
`timeout_ms` and `reconnect`. `--upstream` additionally accepts `unit_ids` (e.g. `unit_ids=1,3,5-8`)
to restrict which slave ids the bridge answers for — a request for any other unit id is ignored
entirely, letting another device share the same upstream link.

`--duration` and `--log-file` behave the same as in `run` mode. `--exit-on-error` exits with code 3
when the bridge itself logs an Error line, for example a failed downstream connect. Lines of the
upstream-side server never trip it.

When the relay ends on an upstream error (for example a lost upstream serial link or a fatal accept error), the bridge logs exactly one Error line `[bridge] upstream ended: <error>` and exits at once, without waiting for `--duration` or Ctrl-C: with code 3 under `--exit-on-error`, otherwise 1. A bind, listen or serial-open failure of the upstream at startup is a setup failure (exit 1).

## Commands

| Command | Description |
| ----- | ----- |
| `:q \| :quit` | Quit tab / Close active module |
| `:qa \| :qall` | Close all tabs / Exit application |
| `:e \| :edit` | Edit current module |
| `:n \| :new` | Create new module |
| `:clone` | Clone active module into a new tab |
| `:l \| :load [PATH]` | Load device configuration |
| `:a \| :add` | Add new register to module |
| `:start` | Start module execution |
| `:stop` | Stop module execution |
| `:restart` | Restart module execution |
| `:set <reg> <val>` | Write register value |
| `:s \| :save \| :w \| :write [PATH]` | Save session |
| `:wd \| :write-device [PATH]` | Save device configuration |
| `:log <FILE>\|clear` | Set log output file for the active tab (`:log clear` clears the ring log) |
| `:script` | Manage Lua scripts (create, edit, toggle, delete) |
| `:module` | Edit read ranges (Modbus client/server) |
| `:session` | Session scripts + sim interval |
| `:reload` | Reload device configuration |
| `:compact` | Toggle compact table mode |
| `:order [col] [asc\|desc]` | Sort table by column |

## Keybindings

| Keybind | Description |
| ----- | ----- |
| `Enter` | Open/Confirm dialog |
| `Escape` | Cancel dialogs |
| `k \| Up` | Select previous table entry |
| `h \| Left` | Scroll left in table view |
| `l \| Right` | Scroll right in table view |
| `j \| Down` | Select next table entry |
| `Tab` | Focus next dialog element |
| `Shift-Tab` | Focus previous dialog element |
| `Space` | Click focused button |
| `G` | Move to bottom of table |
| `g` | Move to top of table |
| `0` | Move to left edge of table |
| `$` | Move to right edge of table |
| `z` | Toggle compact table mode |
| `ctrl + t, l` | Switch to next tab |
| `ctrl + t, h` | Switch to previous tab |
| `ctrl + d` | Clear input field |
| `ctrl + f` | Accept autofill in input field |

## Impressions

All screenshots below are generated automatically by [`images/capture.py`](./images/capture.py),
which drives `ferrowl --demo` headlessly in tmux, walks each view/dialog by keystroke, and renders the
captured terminal content to PNG — run it after UI changes to refresh them.

### General

#### Command Help

<p align="center">
    <p align="center">
        <img src="./images/command-help.png" style="border-radius: 8px">
    </p>
</p>

#### Session Dialog

<p align="center">
    <p align="center">
        <img src="./images/session.png" style="border-radius: 8px">
    </p>
</p>

#### Dialog: New Module

<p align="center">
    <p align="center">
        <img src="./images/new-module.png" style="border-radius: 8px">
    </p>
</p>

### Modbus

#### Dialog: New Module

<p align="center">
    <p align="center">
        <img src="./images/modbus/new-module.png" style="border-radius: 8px">
    </p>
</p>

#### Dialog: Add Register

<p align="center">
    <p align="center">
        <img src="./images/modbus/add-register.png" style="border-radius: 8px">
    </p>
</p>

#### Dialog: Edit Register

<p align="center">
    <p align="center">
        <img src="./images/modbus/edit-register.png" style="border-radius: 8px">
    </p>
</p>

#### Dialog: Edit Selection Register

<p align="center">
    <p align="center">
        <img src="./images/modbus/edit-selection-register.png" style="border-radius: 8px">
    </p>
</p>

### OCPP 

#### Dialog: New Module

<p align="center">
    <p align="center">
        <img src="./images/ocpp/new-module.png" style="border-radius: 8px">
    </p>
</p>

#### Dialog: Action

<p align="center">
    <p align="center">
        <img src="./images/ocpp/action.png" style="border-radius: 8px">
    </p>
</p>

#### Client View - General

<p align="center">
    <p align="center">
        <img src="./images/ocpp/client.png" style="border-radius: 8px">
    </p>
</p>

#### Client View - CS

<p align="center">
    <p align="center">
        <img src="./images/ocpp/client-cp.png" style="border-radius: 8px">
    </p>
</p>

#### Client View - Connector

<p align="center">
    <p align="center">
        <img src="./images/ocpp/client-con.png" style="border-radius: 8px">
    </p>
</p>

#### Server View - General

<p align="center">
    <p align="center">
        <img src="./images/ocpp/server.png" style="border-radius: 8px">
    </p>
</p>

#### Server View - CS

<p align="center">
    <p align="center">
        <img src="./images/ocpp/server-cp.png" style="border-radius: 8px">
    </p>
</p>

#### Server View - Connector

<p align="center">
    <p align="center">
        <img src="./images/ocpp/server-con.png" style="border-radius: 8px">
    </p>
</p>

## Configuration

### Session Configuration

The session configuration can be saved using `:write` and contains the module configuration consisting of the name, path to the device configuration, the role and endpoint information. Timings (`timeout_ms`, `delay_ms`, `interval_ms`) are part of the device configuration, not the session. A relative `device` path is resolved against the session file's own directory, not the working directory — unlike `--session`, `--device`, `--module`'s and `--ocpp`'s `device=` key, which are relative to the working directory. `:write` and `:write-device` re-encode a path as relative when it lies under the target file's directory and leave it absolute otherwise.

```toml
[[modules]]
name = "evse-1"
device = "evse.toml"
role = "server"        # "client", "server" or "monitor" (monitor: read-only bus observer, RTU/ASCII only, see below)

[modules.endpoint]
transport = "tcp"
ip = "127.0.0.1"
port = 5020
```

Besides TCP, a serial RTU endpoint is supported. `parity` (`even`, `odd` or `none`, case-insensitive), `data_bits` and `stop_bits` are optional; `baud_rate` defaults to `19200`.

```toml
[modules.endpoint]
transport = "rtu"
path = "/dev/ttyUSB0"
baud_rate = 19200
parity = "none"
data_bits = 8
stop_bits = 1
```

Four more transports round out the six supported: `rtu_over_tcp`, `udp` and `ascii_over_tcp`
reuse the TCP field set above; `ascii` reuses the RTU field set above. Each only changes wire
framing versus its TCP/RTU counterpart:

| `transport` | Carries the fields of | Framing |
|---|---|---|
| `tcp` | (its own table above) | Modbus TCP / MBAP header |
| `rtu` | (its own table above) | RTU binary (unit id + CRC) |
| `rtu_over_tcp` | `tcp` | RTU binary (unit id + CRC), over a TCP socket |
| `udp` | `tcp` | Modbus TCP / MBAP header, over a UDP datagram |
| `ascii` | `rtu` | ASCII (`:` start, hex PDU, LRC checksum, CR LF end) |
| `ascii_over_tcp` | `tcp` | ASCII (`:` start, hex PDU, LRC checksum, CR LF end), over a TCP socket |

```toml
[modules.endpoint]
transport = "rtu_over_tcp"
ip = "127.0.0.1"
port = 5020
```

An **OCPP** module session entry is tagged `type = "ocpp"` and carries only the name, the
device-config path and the websocket endpoint (`protocol` is `ws` or `wss`); the OCPP version,
role, timeout and Lua scripts live in the referenced device file.

```toml
[[modules]]
type = "ocpp"
name = "cs-1"
device = "cs.toml"
protocol = "ws"
ip = "127.0.0.1"
port = 9000
```

### Device Configuration

The device configuration can be saved using `:write-device` and contains the register information of the device and all necessary timings.

```toml
[definitions.setpoint]
slave_id = 1
read_code = 4          # 4 = holding register
address = 0
type = "U16"
access = "ReadWrite"
description = "charge setpoint (W)"
default = 0            # start at zero watts on every load

[definitions.power]
slave_id = 1
read_code = 4
address = 1
type = "U16"
access = "ReadWrite"
description = "active power (W)"
default = 0

[definitions.state]
slave_id = 1
read_code = 4
address = 2
type = "I16"
access = "ReadWrite"
description = "charge state"
default = 0            # start in the "waiting" state
values = [
    { name = "waiting", value = 0 },
    { name = "charging", value = 2 },
    { name = "error", value = -1 },
]

# Global Lua scripts (see :script). A script with no trigger runs every simulation cycle while enabled.
[[scripts]]
name = "mirror setpoint"
code = """
C_Register:Set("power", C_Register:Get("setpoint"))
"""
enabled = true

# A script with an interval trigger runs at start, then every `seconds`:
#   [scripts.trigger]
#   kind = "interval"
#   seconds = 5
# A script with a register trigger runs once per matching register event instead.
[[scripts]]
name = "log setpoint"
code = """
local event = ...
C_Log:Info("setpoint is now " .. tostring(event.new))
"""
enabled = true

[scripts.trigger]
kind = "register"
registers = ["setpoint"]
```

> [!IMPORTANT]
> It's possible to create virtual registers using `virtual = true` to store values not accessible over Modbus.

#### Register fields

| Field | Default | Description |
| ----- | ----- | ----- |
| `type` | *(required)* | Value encoding: `U8`…`U128`, `I8`…`I128`, `F32`, `F64`, `Ascii`. |
| `slave_id` | `0` | Modbus unit / slave id. |
| `read_code` | `3` | Read function code: `1`=Coil, `2`=DiscreteInput, `3`=InputRegister, `4`=HoldingRegister. |
| `address` | *(none)* | Start address. Omit (or set `virtual = true`) for a virtual register. |
| `virtual` | `false` | Hold the value locally instead of mapping it to a Modbus address. |
| `access` | `ReadWrite` | `ReadOnly`, `WriteOnly` or `ReadWrite`. |
| `endian` | `Big` | Byte order: `Big` or `Little`. |
| `resolution` | `1.0` | Scaling factor applied to the raw value for display; edit dialogs and `:set` take the unscaled raw value. |
| `bitmask` | *(none)* | Bit-field mask for integer types, as a hex (`"0xFF00"`) or decimal string; the shift is derived from the mask's trailing zeros. Ignored for float and ASCII types. |
| `length` | `1` | ASCII width in registers (ignored for numeric types). |
| `alignment` | `Left` | ASCII alignment: `Left` or `Right`. |
| `values` | `[]` | Named values for selection-style registers. A `Coil`/`DiscreteInput` register confirmed through the add/edit register dialog always ends up with the fixed pair `ON` = 1, `OFF` = 0 — the dialog offers no alias editing for it. |
| `default` | *(none)* | Default value written to memory on startup / configuration load. |
| `update` | *(none)* | *Deprecated.* Legacy per-register Lua snippet; migrated on load into the global `[[scripts]]` list (named after the register) and never written back. |
| `description` | `""` | Free-text description. |

#### Device-level options

Alongside `definitions`, a device file may carry a `version` (stamped automatically on save), default timings, and explicit client read ranges:

```toml
description = "EVSE charge point"
timeout_ms = 2000      # per-request timeout
delay_ms = 1000        # delay before the first read
interval_ms = 1000     # poll interval
reconnect = true       # client role: reconnect with backoff after a lost/refused
                       # connection (default true; false = stop on the first error)

# Client read batching per function code. Each value is a comma-separated list of inclusive
# address ranges (a bare "5" is the single address 5). When unset, contiguous registers are
# auto-merged into requests.
[read_ranges]
holding = "0-100,140-160"
input = "0-10"
# coils / discrete are also available
```

Timing precedence is device → built-in defaults (3000/1000/1000 ms).

#### TLS

A device file may carry an optional `tls` table, consulted only for instances using the `tcp`, `rtu_over_tcp` or `ascii_over_tcp` transport (transport is chosen per instance), holding
a `server` policy and a `client` policy, each independently defaulting to `mode = "none"` (plain
TCP); an absent `tls` table, an empty one, and one with both policies `mode = "none"` are the same
state. Only the policy matching the instance's own role (client or server, chosen per instance in
the session) is consulted; the other is inert. Setting a role's `mode` to `tls` or `mutual` makes
that role connect (client) or listen (server) over TLS instead. Every PEM path below (`cert_file`,
`key_file`, `ca_files`, `extra_ca_files`) is relative to this device file's own directory, not the
working directory:

```toml
[tls.server]
mode = "mutual"                     # "none" (default) | "tls" | "mutual"

[tls.server.identity]
source = "files"                    # "ephemeral" | "self-signed" | "files"
cert_file = "certs/server.pem"      # files: certificate chain (paired with key_file)
key_file = "certs/server.key"       # files: private key

[tls.server.verification]  # required when server mode = "mutual"
verify = "ca-files"                 # "skip" | "root-store" | "ca-files"
ca_files = ["certs/ca.pem"]         # ca-files: CA that client certs must chain to

[tls.client]
mode = "mutual"                     # "none" (default) | "tls" | "mutual"

[tls.client.verification]
verify = "root-store"               # "skip" | "root-store" | "ca-files"
extra_ca_files = ["certs/ca.pem"]   # root-store: extra trust anchors, alongside the native root store

[tls.client.identity]      # required when client mode = "mutual"
source = "files"
cert_file = "certs/client.pem"      # files: mutual-TLS client certificate (paired with key_file)
key_file = "certs/client.key"       # files: mutual-TLS client private key
```

An `identity` (and, under `mode = "mutual"`, a `verification`) is mandatory wherever `mode` is
`tls` or `mutual` — there is no block-form default for either, and an omitted one fails the load.
`source = "ephemeral"` makes the server generate an ephemeral self-signed certificate and log the
fallback; `source = "self-signed"` generates the same kind of certificate but is a deliberate
choice, not a fallback, and is not logged as one. (The bridge's dotted descriptor keys are the
exception: there, an unset `tls.identity.source`/`tls.verification.verify` under a set `tls.mode`
does default to `ephemeral`/`root-store` — see the bridge section above.) `verify = "skip"`
accepts any peer certificate unauthenticated (testing only). `verify = "root-store"` is rejected
as a server's own `verification` (there is nothing native to trust client certificates against);
`source = "ephemeral"` is rejected as a client's `identity`; `verify = "ca-files"` requires a
non-empty `ca_files`. See [Breaking changes](#breaking-changes) below for the retired flat fields
this block form replaces.

#### Monitor device configuration

A `role = "monitor"` module (RTU/ASCII transport only — it never writes to the bus, only decodes
traffic produced by other devices) uses a reduced device-config shape: no `access`, `update`,
timing fields, `read_ranges` or Lua `scripts` — a monitor never initiates a transaction, so none
of those apply. Interpretations use `kind` (`Coil`, `DiscreteInput`, `HoldingRegister` or
`InputRegister`) instead of `read_code`, otherwise sharing the register fields above.

```toml
reconnect = true       # retry the serial port with backoff after open/read failure (default true)

[definitions.power]
slave_id = 1
kind = "HoldingRegister"
address = 1
type = "U16"
description = "active power (W), as observed on the bus"

[definitions.running]
slave_id = 1
kind = "Coil"
address = 0
type = "U16"
description = "run/stop coil, as observed on the bus"
```

An **OCPP** device file (saved with `:write-device`) describes the charge point: its OCPP version,
role, reply timeout and the Lua simulation scripts. Endpoint (ip/port/protocol) is per-instance and
lives in the session, not here. Every PEM path in the `security` block below (`cert_file`, `key_file`, `ca_files`, `extra_ca_files`) is relative to this device file's own directory, not the working directory.

```toml
version = "0.4.4"        # ferrowl version, stamped on save
ocpp_version = "1.6"     # or "2.0.1" or "2.1"
role = "client"          # client = charging station, server = management system
timeout_ms = 30000       # awaited-reply timeout
auto_boot = true         # client only: send BootNotification after each connection (default)

[[scripts]]
name = "ramp"
enabled = true
code = "C_OCPP:Set(\"Power\", C_OCPP:Get(\"Power\") + 100)"

# Optional OCPP security profiles. All fields are optional and the whole
# section may be omitted (plain ws, no auth).
[security]
username = "cp001"            # profile 1: HTTP Basic Auth on the upgrade request
password = "secret"           #   (CS sends; a CSMS with credentials rejects mismatches with 401)

[security.tls.server]                      # profile 2/3, CSMS role
mode = "mutual"                            # "none" (default) | "tls" | "mutual"

[security.tls.server.identity]
source = "files"                           # "ephemeral" | "self-signed" | "files"
cert_file = "certs/csms.pem"               # files: TLS listener certificate chain
key_file = "certs/csms.key"                # files: TLS private key

[security.tls.server.verification]         # required when server mode = "mutual"
verify = "ca-files"                        # "skip" | "root-store" | "ca-files"
ca_files = ["certs/ca.pem"]                # ca-files: CA that client certs must chain to

[security.tls.client]                      # profile 2/3, CS role
mode = "mutual"                            # "none" (default) | "tls" | "mutual"

[security.tls.client.verification]
verify = "root-store"                      # "skip" | "root-store" | "ca-files"
extra_ca_files = ["certs/ca.pem"]          # root-store: extra trust anchor for a self-signed CSMS cert

[security.tls.client.identity]             # required when client mode = "mutual"
source = "files"
cert_file = "certs/cs.pem"                 # files: client certificate for mutual TLS
key_file = "certs/cs.key"                  # files: matching private key
```

Use `protocol = "wss"` in the session entry together with `[security.tls]`. A CSMS (server role)
`wss` instance whose `server` policy is `mode = "none"` does *not* fall back to plain TCP: it
resolves to `identity.source = "ephemeral"`, generating an **ephemeral self-signed certificate in
memory at each start** (never written to disk) and terminating TLS with it, and logging the
fallback. That fallback is reached by a config that pairs a `wss://` endpoint with `mode = "none"`
— a hand-written file, an `--ocpp` flag, or a pre-existing session — since the `:new`/`:edit` setup
dialog derives its endpoint scheme from its own TLS selector (Off / TLS / mTLS) and so cannot
produce that pairing itself: the selector maps one-to-one onto `mode` (`Off` → `none`, `TLS` →
`tls`, `mTLS` → `mutual`), Protocol is a display-only field showing `ws://` at Off and `wss://`
otherwise, and Basic Authentication is a separate On/Off selection carrying `username`/`password`,
valid with or without TLS (Profile 1). Because the identity changes on every start, a connecting
CS cannot pin it via `ca_files`/`extra_ca_files` in advance; either set
`mode = "tls"` with a real `[security.tls.server.identity]` at `source = "files"`, or have the CS
set `verify = "skip"` under `[security.tls.client.verification]`, which accepts any server
certificate without authenticating it. The connection is still TLS-encrypted, but the peer's
identity is not checked at all — **this is a test-rig convenience only; never enable it against a
production CSMS**, since it makes the connection vulnerable to a man-in-the-middle.

### Breaking changes

The flat TLS fields formerly sitting beside `username`/`password` in `[security]`, and their
Modbus TCP counterparts under a flat `[modules.endpoint.tls]`, are retired with no migration
path: `ca_file`, `client_cert_file`, `client_key_file`, `client_ca_file`, `client_ca_files`,
`client_cert_skip_verify`, `client_self_signed`, `require_client_cert`,
`insecure_skip_verify` — and a bare `self_signed`, `cert_file`, or `key_file` outside an
`identity` block (inside one, they are the current `CertSource::Files`/`SelfSigned` fields).
A saved config naming any of them
fails to load with an error naming the retired fields found and pointing at the `[tls.server]`/
`[tls.client]` (Modbus) or `[security.tls.server]`/`[security.tls.client]` (OCPP) block shape
above; no value is carried over automatically. The same strict checking applies to every field
inside a `tls`/`identity`/`verification` block itself — an unrecognized key there fails the load
rather than being silently ignored.

## Lua Support

As an additional feature, the tool also includes a Lua runtime to execute custom scripts that drive a simulation. For **Modbus** modules scripts are attached to the device config as a global, toggleable list managed from the `:script` dialog (legacy per-register `update` snippets are migrated into it on load); enabled scripts with no trigger run each simulation cycle, while a script with a register trigger runs once per register event instead (see below), interacting with the registers through `C_Register` and able to print to the module log via `C_Log`. For **OCPP** modules — in both the Charging Station (client) and CSMS (server) roles — scripts are attached to the device config and managed from the *Lua Scripts* dialog (the button under the state table); enabled scripts with no trigger run each simulation cycle (about once per second by default), while a script with an interval trigger runs on its own period (see below). Scripts interact with the OCPP state and actions through `C_OCPP`, and may print to the module log via `C_Log`. Besides the standard Lua libraries, the exposed modules are `C_Time`, `C_Log` and `C_Test` (all module types), `C_Register` (Modbus only), and `C_OCPP` (OCPP only).

Interval triggers (Modbus, OCPP and session scripts):

- Shape: `kind = "interval"` and `seconds`. The script runs when its sim thread starts, then each time `seconds` have passed since the start of its previous run, with no catch-up for periods missed while the thread was busy. It takes no argument. `seconds` resolves like the cycle interval: a non-finite or non-positive value falls back to 1.0, and a module script's period has the same 0.05 s floor.

Modbus register triggers:

- Shape: `kind = "register"`, `registers` a list of register names or `"all"`, and `every_write` (default `false`: only writes that change the value fire).
- The event is the script's only argument, a table with `name`, `old`, `new`, `source` (`remote`, `poll`, `set` or `lua`), `seq`, `timestamp` (milliseconds) and `dropped` (events dropped from the script's queue since its previous event; 0 when none).
- A script's own writes never trigger itself; other scripts selecting the register fire.
- Each triggered script has a queue of 4096 events; when it is full, the oldest event is dropped. A drop writes one Error `[sim]` line at the first drop of a burst (this trips `--exit-on-error`), and one more naming the further drops when the script next takes an event.
- Interval triggers exist on every script (Modbus, OCPP and session); register triggers on Modbus module scripts only. Any other combination fails to load.

### Session Scripts

Session-level Lua scripts run in their own context with access to every module in the session via the `C_Module` API, allowing cross-module simulation and orchestration. Edited in the `:session` dialog (script list + sim interval pane + live log tail), they are stored in the session file under `[[scripts]]` (array of `{name, code, enabled}` with an optional `trigger`) and `interval` (float seconds, default 1.0). Like module-level scripts, session scripts run if and only if at least one script is enabled — the Lua runtime starts when toggling any script on, stops when disabling all, and restarts (globals reset) on any code edit.

All module names in a session are auto-deduplicated on load or rename (duplicates get suffixed like "name (2)"), ensuring `C_Module` can reliably address each one by name.

In headless mode (`ferrowl run`), session scripts execute the same way; their output appears prefixed with the `session` log source, and an Error-level `[sim]` line triggers `--exit-on-error` (exit code 3).

#### Module C_Module

```
Method:   C_Module:List()

Return: Sorted array of current module names.
```

```
Method:   C_Module:Get(name)

Arguments:
               Name: name
               Type: String
        Description: Module name.

Return: ModuleHandle for the named module, or raises if the module is unknown.
```

A `ModuleHandle` re-resolves its target by name on every method call. If a module is removed after `Get`, subsequent calls raise "unknown module" instead of returning stale data.

```
Method:   ModuleHandle:Type()
Return:   "modbus" or "ocpp".

Method:   ModuleHandle:Role()
Return:   "client" or "server".

Method:   ModuleHandle:Register()
Return:   `C_Register`-shaped accessor for modbus modules; raises for others.

Method:   ModuleHandle:OCPP()
Return:   Role-specific `C_OCPP`-shaped accessor for ocpp modules; raises for others. A held accessor raises `module '<name>' was replaced; call OCPP() again` once the module instance behind the name changed (role or version change, or the module closed); call `OCPP()` again for the current one.

Method:   ModuleHandle:ConnectionStatus()
Return:   The module's displayed connection status at the moment of the call: "CONNECTED", "RECONNECTING" or "DISCONNECTED". Raises `unknown module '<name>'` if the module was removed.
```

#### Example: mirror a register between two modbus modules

```lua
local src = C_Module:Get("meter")
local dst = C_Module:Get("charger")
local val = src:Register():Get("voltage")
dst:Register():Set("voltage", val)
```

### Module C_Time

```
Method:   C_Time:Get()

Arguments: None

Return: Time in seconds since startup.
```
```
Method:   C_Time:GetMs()

Arguments: None

Return: Time in milliseconds since startup.
```

### Module C_Log

```
Method:   C_Log:Info(message)
Method:   C_Log:Warn(message)
Method:   C_Log:Error(message)

Arguments:
               Name: message
               Type: String
        Description: A line to append to the module's log (the on-screen log
                     pane, and the file sink when `:log <file>` is active) at
                     the corresponding level.

Return: nil
```

### Module C_Test

Assertion helpers for scripted checks, mainly with the headless mode's
`--exit-on-error` (a failed assertion raises a Lua error, which the sim loop logs
as an Error-level line, which trips it).

```
Method:   C_Test:Assert(cond, msg)

Arguments:
               Name: cond
               Type: Any
        Description: The condition to check; `nil` and `false` fail, everything
                     else passes (Lua truthiness).

               Name: msg
               Type: String
        Description: Message logged as "assertion failed: <msg>" when cond fails.

Return: nil (raises a Lua error on failure)
```
```
Method:   C_Test:Fail(msg)

Arguments:
               Name: msg
               Type: String
        Description: Message logged as "assertion failed: <msg>".

Return: never returns normally (always raises)
```

### Module C_Register

```
Method:   C_Register:Get(name)

Arguments:
               Name: name
               Type: String
        Description: Name of the register as defined in the configuration.

Return: Value of the register, typed to match it: a number for integer and
        floating-point registers, a string for strings and a boolean for booleans.
```
```
Method:   C_Register:Set(name, value)

Arguments:
               Name: name
               Type: String
        Description: Name of the register as defined in the configuration.

               Name: value
               Type: String | bool | integer | float
        Description: Value to set for the specified register

Return: nil
```
```
Method:   C_Register:ConnectionStatus()

Return: The module's displayed connection status at the moment of the call:
        "CONNECTED", "RECONNECTING" or "DISCONNECTED".
```

### Module C_OCPP

Exposed to the Lua scripts of an **OCPP** module, in both the charging-station (client) and CSMS
(server) roles. All loaded, enabled scripts run about once per second. `C_Time` is also available;
`C_Register` is **not** (it is Modbus-only).

The module has a flat surface plus role-specific scope accessors:

- **Client** — bare `Get`/`Set`/`<Action>` address the charging station itself; `Connector(id)`
  returns an accessor scoped to one connector with the same `Get`/`Set`/`<Action>` surface.
- **Server (CSMS)** — `GetChargingStations()` and `GetConnectors(cs)` enumerate the connected
  stations and their connectors; `ChargingStation(cs)` and `Connector(cs, id)` return accessors
  scoped to one station or one of its connectors.

`Get`/`Set` read and write the addressed scope's state by name. `name` is the label the view's state table shows, verbatim and case-sensitive (e.g. `"Session Energy"` on a client connector, `"SessionEnergy"` in the CSMS view). A name the scope does not show raises an unknown-field error.

On the client, `C_OCPP:Get("Registration Status")` returns `"None"`, `"Accepted"`, `"Pending"` or `"Rejected"`, and the field is read-only.

```
Method:   C_OCPP:Get(name)

Arguments:
               Name: name
               Type: String
        Description: State field label, as shown in the view's state table.

Return: Value of the field — a number for numeric fields, a string for textual ones — or an
        error for an unknown name.
```
```
Method:   C_OCPP:Set(name, value)

Arguments:
               Name: name
               Type: String
        Description: State field name. Numeric fields accept an integer or float; textual
                     fields accept a string.

               Name: value
               Type: integer | float | string

Return: nil (errors on an unknown name or a type mismatch).
```

In addition, every supported OCPP action is callable as `C_OCPP:<Action>(overrides?)`. The set of
actions is version-specific (OCPP 1.6, 2.0.1 and 2.1 differ), so a script must match the device's OCPP
version. The action's payload is built from the current state exactly like the on-screen action
buttons; an optional table of overrides is shallow-merged over it. The call returns `true` once the
action is queued, or `false` on an argument error. The result of the exchange with the CSMS appears
in the module's Messages table, not in the return value.

On a 2.0.1 or 2.1 client, `C_OCPP:Connector(id):TransactionEvent(overrides?)` differs from the send
dialog of the same action:

- The event names the connector's running transaction. The client fills in its ID, the next sequence
  number, the current time, the EVSE, the connector and the charging state.
- `eventType` is `Updated` unless you override it.
- Overrides of top-level text, number and boolean fields replace the filled-in values. An override of
  `transactionInfo` or `evse` makes the payload invalid.
- `eventType = "Ended"` also ends the transaction, as `StopTransaction()` does.
- Nothing is sent without a running transaction, for `eventType = "Started"` or for an invalid
  payload. Only the module log shows the reason, and the call still returns `true`.

```
Method:   C_OCPP:<Action>(overrides?)
          e.g. C_OCPP:Authorize(), C_OCPP:StartTransaction(), C_OCPP:MeterValues()
               C_OCPP:BootNotification({ chargePointModel = "Custom" })

Arguments:
               Name: overrides
               Type: table (optional)
        Description: Key/value fields shallow-merged over the state-derived payload.

Return: true when the action was queued, false on an argument error.
```
```
Method:   C_OCPP:ConnectionStatus()

Return: The module's displayed connection status at the moment of the call:
        "CONNECTED", "RECONNECTING" or "DISCONNECTED". On the server role this is
        the listener status, never one station's. Not available on scope accessors.
```

#### Scope accessors

The same `Get`/`Set`/`<Action>` surface is reachable on a narrower scope. On the **client** a
connector accessor is obtained by id; on the **server** the connected stations and their
connectors are enumerated and then addressed by id.

```
Method:   C_OCPP:Connector(id)                 -- client role
Return:   accessor scoped to connector `id`, exposing Get/Set/<Action>.

Method:   C_OCPP:GetConnectors()               -- client role
Return:   list of connector ids (numbers).

Method:   C_OCPP:GetChargingStations()         -- server role
Return:   list of connected charging-station ids.

Method:   C_OCPP:GetConnectors(cs)             -- server role
Return:   list of connector ids seen for station `cs`.

Method:   C_OCPP:ChargingStation(cs)           -- server role
Return:   accessor scoped to station `cs` (or nil if unknown), exposing Get/Set/<Action>.

Method:   C_OCPP:Connector(cs, id)             -- server role
Return:   accessor scoped to connector `id` of station `cs` (or nil if unknown),
          exposing Get/Set/<Action>.
```

#### Example

```lua
-- Ramp the charging current while a transaction is running, then report it.
local target = 16.0
local con = C_OCPP:Connector(1)
local current = con:Get("Current L1")
if current < target then
    con:Set("Current L1", current + 0.5)
    con:Set("Current L2", current + 0.5)
    con:Set("Current L3", current + 0.5)
    con:MeterValues()
end
```

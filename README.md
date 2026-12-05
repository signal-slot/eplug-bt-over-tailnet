# eplug-bt-over-tailnet

An ESP32 board that joins a Tailscale network (a tailnet) on its own and switches HomeLink ePlug BT smart plugs over Bluetooth LE.
The Tailscale node, the setup shell and the ESP32 platform under them are [tailnet-rs](https://github.com/signal-slot/tailnet-rs), which the firmware takes from crates.io; this repository adds Bluetooth, the plugs and their services.

```text
Remote PC ──Tailscale / TCP:35930──▶ XIAO ESP32S3 ──BLE advertisements──▶ ePlug BT (one or more)
```

## Status

- The protocol was worked out against real plugs on 2026-12-04: provisioning, on, off and the plug's state report.
- `eplugd` (the plug service on a Linux machine, with its own Bluetooth adapter) and `eplug` (the window) were tried with two plugs.
- The firmware runs on a XIAO ESP32S3 (since 2026-12-04): Wi-Fi, the tailnet, Bluetooth, switching two plugs, and the MCP server.
- The XIAO ESP32C3 has a variant file and builds (`MCU=esp32c3`, `--features board-xiao-c3 --target riscv32imc-esp-espidf`) but has not been run: without PSRAM there may be no room for the Bluetooth controller next to the node.

## The plug service

The board, or `eplugd`, takes one command per line on a TCP port (35930) and answers with lines of data and then `ok`, or with one line that starts with `error:`.

```console
$ echo scan | nc -N eplug 35930
a8ddec180ea3 product b044 rssi -52
ok
$ echo "pair a8ddec180ea3 desk" | nc -N eplug 35930
desk 1 a8ddec180ea3
ok
$ echo "on desk" | nc -N eplug 35930
desk on
ok
$ echo list | nc -N eplug 35930
desk 1 a8ddec180ea3 on
ok
```

`on` and `off` answer with the state the plug itself reports, about four seconds after the command; `error:` means the plug did not report or stayed as it was.
`status NAME` asks a plug for its state and switches nothing.
After a start, the plugs are asked once, so `list` shows their state within some seconds.
`help` lists the other commands (`adopt`, `rename`, `forget`).

### MCP

The board also serves the plugs as an MCP server on port 80 of the tailnet (JSON-RPC over HTTP POST, stateless); `eplugd` does with `--mcp ADDRESS:PORT`.

- `http://eplug/mcp`: every plug. `list_plugs`, and `power_status`, `power_on`, `power_off` and `power_cycle` with the argument `plug`.
- `http://eplug/mcp/NAME`: the plug NAME alone, the same four tools without the argument. This is the address for something that may switch one device, for example a resource of [connected](https://github.com/signal-slot/connected) (`kind = "mcp"`).

`power_off` and `power_cycle` cut the supply at once, without a shutdown of what is plugged in.

All the plugs of one controller share one key, and each has an id and a name.
A plug takes a key only while it has none.
One that was used with the HomeLink app or another controller must be reset first, or taken over with `adopt` if its id and key are known.

### On the board

Set the board up in the shell on its USB port (`screen /dev/ttyACM0 115200`, then Enter): Wi-Fi, a hostname, the Tailscale login. `port` in the shell changes the TCP port, and `status` shows the plugs.
The key and the list of plugs are kept in the board's flash: `reset` in the shell erases them, and the plugs then have to be reset too.

### On a Linux machine

```bash
cargo build --release -p eplugd
sudo target/release/eplugd                       # 127.0.0.1:35930, state in /var/lib/eplugd/state
sudo target/release/eplugd --listen 100.x.y.z:35930   # the machine's tailnet address
```

It needs root (CAP_NET_ADMIN) for the kernel's Bluetooth management socket, and may run next to bluetoothd.
The state file holds the key.

### The window

```bash
cargo run --release -p eplug-gui -- [HOST[:PORT]]
```

`eplug` (Rust and Slint) is a client of the service, so it is the same against `eplugd` and against a board on the tailnet.
It lists the plugs with their state, switches them, finds and adds new ones, renames and forgets them.

## The protocol

The ePlug BT speaks BroadLink's Fastcon (brMesh), which works with advertisements alone: no connection is made.
`crates/fastcon` has the details and test vectors; what differs from the lamps other projects describe:

- The advertising data must carry the Flags field before the manufacturer data (company 0xfff0). BlueZ's D-Bus API puts it after, and the plug ignores that; `eplugd` hands the bytes to the kernel's management socket instead.
- A plug without a key answers a scan with its device id, which is its Bluetooth address, and its product type, 0xb044.
- It takes the provisioning command at any time, not only after power-up, and acknowledges it.
- The relay is switched with `32 <id> <mask> <state>` (bit 0 of each is the outlet), not with the lamps' `22 <id> 80`.
- It reports its state (`a5 5a`, then a body with `<id> 00 20 01 <state>`) at power-up and about four seconds after a command.
- The relay command with an empty mask (`32 <id> 00 00`) switches nothing and is answered with the same report: this is how the state is asked for.

## Layout

| Path | Role |
| --- | --- |
| `crates/fastcon` | The Fastcon codec and the plug's commands; `no_std`. |
| `crates/eplug-core` | The list of plugs and the commands of the service; `no_std` with `alloc`. |
| `crates/eplug-node` | The controller: key, plugs, operations and the service's answers over a `Radio` and a `Store`. Tested against a simulated plug. |
| `crates/eplugd` | The service on Linux: the management socket as the radio, a file as the store. |
| `crates/eplug-gui` | `eplug`, the window (Slint). |
| `firmware` | ESP32 firmware (esp-idf-svc). Bluetooth is the controller alone, driven with raw HCI (`components/eplug_bt`). |

## Build

```bash
cargo test                                   # everything but the firmware
cd firmware
ESP_IDF_SDKCONFIG_DEFAULTS="sdkconfig.defaults;variants/xiao-s3.defaults" cargo build --release --features board-xiao-s3
tools/mkimage.sh xiao-s3 release             # -> dist/xiao-s3/
```

It needs the `esp` toolchain (`espup`) and `ldproxy`. ESP-IDF is fetched into `firmware/.embuild/` on the first build (several gigabytes); a symbolic link to the `.embuild` of another ESP-IDF v5.5.5 project saves that.

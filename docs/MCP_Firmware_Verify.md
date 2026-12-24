# Firmware Verification MCP Service (`openterface-mcp-verify`)

An MCP stdio server that verifies the **firmware flashing tool** (WCH control
chip USB ISP + MS21xx video chip EEPROM / SPI flash) implemented in
`crates/app/src/firmware/`. It reuses the protocol core in `crates/mcp`
(`initialize` negotiation, JSON-RPC 2.0 framing, `tools/list`, `tools/call`,
stdio transport) and adds four verification tools via the new
`McpServer::register_tool` extension.

Like the rest of the MCP stack it is a **debug-only** capability
(`#![cfg(debug_assertions)]`): release builds compile the library as empty and
the binary only prints a notice.

## Build and run

```sh
# Build the service binary (dev profile)
cargo build -p openterface-kvm-essential-mcp-verify
# -> target/debug/openterface-mcp-verify

# 1) MCP stdio server (default; stdout carries protocol frames only)
./target/debug/openterface-mcp-verify [--root <repo>]

# 2) One-shot audit for humans / scripts / CI
./target/debug/openterface-mcp-verify --verify
./target/debug/openterface-mcp-verify --verify --json
./target/debug/openterface-mcp-verify --verify --tests          # + cargo test
./target/debug/openterface-mcp-verify --verify --probe --json   # + hardware probe
```

`--verify` exits with `0` when every check passed and `1` when any check
failed. `--verify` options: `--root <path>`, `--json`, `--tests`,
`--probe`, `--filter <name>` (default `firmware`), `--timeout-secs <n>`
(default 300, max 1800).

The default repository root is the workspace root embedded at compile time
(`CARGO_MANIFEST_DIR/../..`), so MCP clients can launch the binary from any
working directory.

### MCP client configuration

Example for Claude Code / WorkBuddy style `mcpServers` config:

```json
{
  "mcpServers": {
    "openterface-firmware-verify": {
      "command": "/abs/path/to/Openterface_Rust/target/debug/openterface-mcp-verify",
      "args": []
    }
  }
}
```

## Tools

| Tool | Arguments | Purpose |
| --- | --- | --- |
| `verify_firmware_completeness` | `root?` (string), `run_tests?` (bool, default `false`), `test_filter?` (string, default `firmware`), `test_timeout_secs?` (1–1800, default `300`), `probe_hardware?` (bool, default `false`) | Full audit: sources, protocol modules, UI wiring, locales, test coverage; optional `cargo test` and read-only hardware probe |
| `probe_firmware_device` | none | Enumerate matched Openterface devices, open the HID chip session, report chip kind and firmware version (`25.02.27.13` / `25022713` / numeric code); list WCH USB ISP bootloader devices (`4348:55e0`) |
| `check_firmware_locales` | `root?` (string) | 13-language `burn.*` locale audit (JSON validity, key parity, placeholders, `i18n.rs` embedding, UI key references) |
| `run_firmware_tests` | `root?`, `filter?` (default `firmware`), `timeout_secs?` (default `300`) | Run `cargo test -p openterface-kvm-essential-app --bin openterface-kvm-essential <filter>` and return parsed summary, exit code, timeout flag and output tail |

All tools return a single JSON text content block. The server whitelists only
these four tools; the built-in KVM tools from `crates/mcp` are hidden and
return `-32602 Unknown tool` if called.

### Report shape

```json
{
  "ok": true,
  "root": "/Users/you/Openterface_Rust",
  "summary": { "total": 17, "passed": 15, "failed": 0, "skipped": 2 },
  "checks": [
    {
      "id": "protocol.wch",
      "category": "protocol",
      "title": "WCH CH32 USB ISP flashing engine",
      "status": "pass",
      "detail": "all 13 required symbols present in crates/app/src/firmware/wch.rs",
      "evidence": { "file": "crates/app/src/firmware/wch.rs", "missing": [] }
    }
  ],
  "tests": null,
  "hardware": null
}
```

`tests` is present when `run_tests=true` and `hardware` when
`probe_hardware=true`. `ok` is true when `summary.failed == 0`; skipped checks
do not fail the report. `probe_firmware_device` returns the probe report
directly (`ok`, `devices`, `wch_isp_devices`, `summary`,
`usb_device_count`).

### Check identifiers

| id | Category | Verifies |
| --- | --- | --- |
| `sources.firmware_files` | sources | `crates/app/src/firmware/{mod,wch,ms,net,ui}.rs` exist |
| `sources.module_wiring` | sources | `main.rs` declares `mod firmware;`; `mod.rs` exports wch/ms/net/ui |
| `protocol.wch` | protocol | WCH VID/PID (`0x4348`/`0x55E0`), packet builders, HEX parser, `scan_devices`, `WchFlasher::flash`, `WchChipReport::info_text` |
| `protocol.ms` | protocol | HID transport, firmware version read, EEPROM read/backup/write, SPI flash read/backup/write, chip-aware backup dispatch, `write_firmware` dispatch, `is_eeprom_chip` |
| `updates.net` | protocol | `INDEX_URL`, remote index fetch, version compare, firmware version extraction |
| `ui.window` | ui | `FirmwareUi`, two tabs, file dialog, dialog/effects types, `burn.title`/`burn.tab.*` |
| `ui.preview_wiring` | ui | Toolbar entry (`IconKind::Firmware`, `burn.toolbar_tip`), `show()`, host suspend/resume, input blocking, shutdown |
| `ui.test_hooks` | ui | Screenshot test opens both pages (`render_firmware_tool_screenshots`) |
| `locales.files` | locales | 13 locale JSON files parse |
| `locales.key_parity` | locales | Every language covers all 277 English keys with non-empty values |
| `locales.burn_keys` | locales | All 89 `burn.*` keys present in every language; core keys required |
| `locales.placeholders` | locales | `{placeholder}` multisets match English for every translated key |
| `locales.i18n_embedding` | locales | `i18n.rs` embeds every `locales/<code>.json` via `include_str!` |
| `locales.ui_keys` | locales | Every `burn.*` literal referenced in firmware UI/`preview.rs` exists in `en.json` |
| `tests.coverage` | tests | `#[test]` counts and test modules in wch/ms/net/ui modules meet minima (32 tests currently) |
| `tests.unit` | tests | Skipped unless `run_tests=true` / `run_firmware_tests`; passes only when `cargo test` exits 0 with `failed == 0` and `passed > 0` |
| `hardware.device` | hardware | Skipped unless `probe_hardware=true`; matched device or WCH ISP bootloader present |
| `hardware.firmware` | hardware | Skipped unless `probe_hardware=true`; MS chip firmware version readable for every matched device |

## Notes and limitations

- Static checks are marker/`include`-style source audits (fast, no compilation);
  `run_tests=true` is the authoritative compile + unit-test gate.
- `run_firmware_tests` / `run_tests=true` spawns `cargo test` in the repository
  root. Avoid invoking it while another cargo build is running (it waits on the
  target directory lock); default timeout is 300 s.
- `probe_firmware_device` is read-only: it opens the HID chip session like
  `--hardware` does and closes it. It never flashes, erases or resets. The WCH
  bootloader check only detects `4348:55e0` in the USB enumeration.
- On a host with no device attached, `probe_hardware=true` reports
  `hardware.device` / `hardware.firmware` failures with the enumerated USB
  count; leave `probe_hardware=false` (default) for device-independent audits.

## Tests

```sh
cargo test -p openterface-kvm-essential-mcp-verify   # 21 tests
cargo test -p openterface-kvm-essential-mcp          # protocol + custom tool tests
```

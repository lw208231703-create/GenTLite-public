# GenTLite

[![CI](https://github.com/lw208231703-create/GenTLite-public/actions/workflows/ci.yml/badge.svg)](https://github.com/lw208231703-create/GenTLite-public/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-yellow.svg)](LICENSE)

**English** | [简体中文](README.zh-CN.md)

A universal GenTL producer (`.cti`) for GigE Vision and USB3 Vision
machine-vision cameras. The goal is one CTI for compliant cameras, with
parameter control and image acquisition and no vendor SDK on the host.

Written in Rust, C ABI, MIT licensed.

## Capabilities

- GigE Vision (GVCP/GVSP, spec 3.0 / 1.2) and USB3 Vision (GenCP 1.3.1,
  spec 1.2) transport implementations
- GenTL 1.6 C ABI — all 64 entry points exported; GVSP payload datagrams are
  copied straight into the announced consumer buffer (no intermediate frame
  staging; that per-datagram copy is the only user-space copy); U3V blocks are
  reassembled from segmented transfers, with aligned payload windows read
  directly into the consumer buffer (no per-frame scratch allocation) and
  unaligned tail / drain pieces going through a reused scratch buffer
- Recognition of all 273 PFNC pixel formats with payload-size computation
  (planar formats are sized as one whole-buffer payload; their multi-part
  GenTL presentation needs Buffer Parts, which are not implemented); camera
  parameters via the camera's own GenICam XML; Chunk is implemented, while
  Buffer Parts / Composite buffers / flows report NOT_IMPLEMENTED (stacked
  buffer-info queries are implemented; `DSGetNumBufferParts` answers NO_DATA
  per GenTL 1.6 §6.3.5.15)

## Quick start

```bash
cargo cti    # build the producer crates, then place gentl_gige.cti /
             # gentl_u3v.cti next to the shared libraries in
             # target/release/ (Windows DLL or Unix .so)
             # (cargo ctid for a debug build; plain cargo build --release
             # still works, it just skips the .cti copies)
cargo all    # build every workspace target (release: libs, bins,
             # examples, tests) and refresh the .cti twins
             # (cargo all-debug for the same in debug)
```

Point a GenTL consumer at the build directory (add it to
`GENICAM_GENTL64_PATH`, or load a `.cti` explicitly).
`gentl/consumer-test/` is a C++ reference; run
`cargo run --example grab_u3v -- <id> 100` to grab frames, or
`cargo test --workspace` for a hardware-free regression.

## Diagnostics and tuning

Optional environment variables (all unset by default unless noted):

- `GENTLITE_LOG`: leveled diagnostics (`off`/`error`/`warn`/`info`/`debug` or
  `target=level` such as `gige=debug`; default `warn`).
- `GENTLITE_GEV_PACKET_SIZE`: `>0` fixes the GigE packet size, overriding the
  default §11.7 auto negotiation and legacy fire-test guard.
- `GENTLITE_GEV_STREAM_WATCHDOG_MS`: GVSP no-packet watchdog in ms; default `0`
  (off, safe for trigger mode). Values `>0` route a silent stream to the
  receiver-fatal path.
- `GENTLITE_U3V_BLOCK_TIMEOUT_MS`: U3V in-block read budget in ms (default
  `5000`, clamped to 1000–600000); waiting for the next block leader between
  blocks has no starvation deadline (external triggers may be arbitrarily spaced).
- `GENTLITE_DISCOVERY_TARGETS`: extra unicast GVCP discovery targets; and
  `GENTLITE_GEV_RCVBUF_KB`: socket receive buffer request in KB.

## Repository layout

```text
gentl/       universal GenTL producer: core, GVCP, GigE, U3V, simulator,
             packager, consumer-test and platform notes
gateway/     Linux relay gateway: relay core, camera backends, CLI
virtual/     virtual-camera fronts: GigE, U3V and the Null source
board/       Orange Pi deployment assets
docs/        engineering records (governance, design, validation, performance)
notes/       specifications (local only; AIA/A3/EMVA copyrights)
scripts/     shared build/deployment helpers
```

The GenTL producer source is shared by Linux and Windows; only the packaged
artifact differs (`lib*.so -> .cti` vs `*.dll -> .cti`). Platform-specific
build notes live under `gentl/platforms/`. See
[`docs/20-design/repository-layout.md`](docs/20-design/repository-layout.md) for the full tree
and dependency direction.

## Status

- USB3 Vision: verified with a Hikrobot U3V camera; on Windows, switch the
  device to WinUSB with Zadig first.
- GigE Vision: 1000/1000 frames verified with a project camera at a fixed
  1500-byte packet size and the camera's 1.2 eight-byte GVSP header (its
  firmware blocks §11.7 fire_test_packet negotiation, see
  `docs/00-governance/OPEN-QUESTIONS.md` Q35); Linux/aarch64 completed a
  380,000-frame, 2-hour-10-minute soak test (same fixed-packet-size setup).
- `vgige` virtual camera: Orange Pi 5 Plus / vendor kernel `6.1.115-rk35xx`,
  U3V and GigE fronts running `1280×1024 Mono16` at 30 fps.
  - NI-IMAQdx: 100/100 frames on both U3V and GigE.
  - GenTLite producer: 5-frame captures byte-identical to NI and to the
    simulated image for both transports.
  - GenTL U3V on Windows requires WinUSB for the U3V interface; NI-IMAQdx
    cannot share that interface at the same time.
  - The Null camera exposes both `Mono8` and `Mono16`; MVS/LD can use
    Mono8 while NI and GenTL can use Mono16.
  - Performance at 30 fps: about 10–16% of one board CPU core. GigE saturates
    at 44.7 fps / 117 MB/s (1 Gbps); U3V reaches about 95 fps / 249 MB/s.
    See `docs/40-performance/vgige-performance-2026-11-04.md`.
- GenTL CTI packaging: `cargo cti` produces `.cti` twins on both Windows
  (`.dll`) and Linux (`.so`), and `TL_INFO_PATHNAME` reports the loaded CTI
  path on both platforms.
- Latest regression (2026-12-31): all 64 GenTL entry points, the GenTL 1.6
  compliance fixes (flush/discard of in-flight buffers, incomplete
  `SIZE_FILLED` and header metadata, small-head delivery, stacked buffer-part
  results and event error codes) and packet-loss resend / heartbeat / fatal
  `abort_all` behaviour are covered by unit and simulator end-to-end tests;
  the full workspace regression passes with zero warnings on Windows and
  natively on Orange Pi aarch64 Linux (49 suites). Live grabs against the board's
  virtual cameras completed 200/200 complete GigE frames and, over real USB with
  the new WinUSB direct-read path, 2000/2000 complete U3V frames plus 10/10 clean
  start/stop cycles. Physical LeadingOE/Hikrobot cameras and external-link
  `recvmmsg` throughput remain to be verified on
  hardware.
- Standards status: the core GigE/U3V/GenTL paths are audited, but this is a
  supported-subset implementation, not a claim of complete GigE Vision 3.0 /
  USB3 Vision 1.2 compliance. See
  `docs/10-protocol/compliance-status-2026-11-11.md`.
- Third-party host status: NI MAX/NI-IMAQdx works; MVS native GigE opens the
  virtual camera and receives Mono16 tagged with the standard PFNC value
  `0x01100007` (the old `0x01100001` was not PFNC and made MVS display the
  16-bit stream as a garbled image). See `docs/30-validation/interop-matrix.md` and
  `docs/30-validation/vgige-board-kernel-interop-2026-11-04.md`.

## License

MIT — see [LICENSE](LICENSE). `gentl/include/GenTL.h` /
`gentl/include/PFNC.h` are EMVA-copyrighted headers (BSD-style, headers
retained).

*GenTL, GenICam, GigE Vision and USB3 Vision are trademarks of their
respective owners. Independent implementation from public specifications;
not affiliated with or endorsed by EMVA or AIA/A3.*

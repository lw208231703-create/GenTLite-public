# GenTLite

[![CI](https://github.com/lw208231703-create/GenTLite-public/actions/workflows/ci.yml/badge.svg)](https://github.com/lw208231703-create/GenTLite-public/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-yellow.svg)](LICENSE)

[English](README.md) | **简体中文**

通用 GenTL producer（`.cti`），面向 GigE Vision 与 USB3 Vision 工业相机。
目标是以统一 CTI 驱动合规相机完成参数调节与图像采集，主机端无需厂商 SDK。

Rust 实现，C ABI，MIT 许可。

## 能力

- GigE Vision（GVCP/GVSP，规范 3.0 / 1.2）与 USB3 Vision（GenCP
  1.3.1，规范 1.2）传输层实现
- GenTL 1.6 C ABI——全部 64 个入口均已导出；GVSP payload 数据报直接拷贝进
  consumer 预注册缓冲（无中间帧暂存，用户态只有这一处逐包拷贝）；U3V 按分段
  transfer 重组，对齐 payload 窗口快路径直读进 consumer 缓冲（复用缓冲、
  去掉整帧暂存与每帧分配），非对齐尾段/排片段走复用 scratch
- 可识别全部 273 个 PFNC 像素格式并计算 payload 尺寸（planar 格式按整块
  payload 计算总长；其多 part 的 GenTL 呈现需要 Buffer Parts，当前未实现）；
  相机参数经相机自带 GenICam XML 调节；Chunk 已实现，Buffer Parts /
  Composite buffer / flows 返回 NOT_IMPLEMENTED（stacked buffer-info 查询与
  buffer segment 查询已实现；`DSGetNumBufferParts` 按 GenTL 1.6 §6.3.5.15
  返回 NO_DATA）

## 快速开始

```bash
cargo cti    # 编译 producer crate，并在 target/release/ 的共享库旁
             # 生成 gentl_gige.cti / gentl_u3v.cti
             # （Windows DLL 或 Unix .so；cargo ctid 出 debug 版）
             # 直接 cargo build --release 也可以，只是不会生成 .cti 副本
cargo all    # release 构建全部 workspace 目标（lib/bin/example/test），
             # 并重新生成 .cti 副本（debug 版用 cargo all-debug）
```

把构建目录指给 GenTL consumer（加入 `GENICAM_GENTL64_PATH` 或显式加载
`.cti`）。`gentl/consumer-test/` 提供 C++ 参考实现；
`cargo run --example grab_u3v -- <id> 100` 可直接收图，
`cargo test --workspace` 无硬件回归。

## 诊断与调优

可选环境变量（不设即用默认值）：

- `GENTLITE_LOG`：分级诊断日志（`off`/`error`/`warn`/`info`/`debug` 或
  `target=level` 如 `gige=debug`，默认 `warn`）。
- `GENTLITE_GEV_PACKET_SIZE`：`>0` 固定 GigE 包长，覆盖默认 §11.7 自动协商与
  legacy fire 保护。
- `GENTLITE_GEV_STREAM_WATCHDOG_MS`：GVSP 无包看门狗（ms），默认 `0`（关闭，
  不误伤触发模式）；`>0` 时超时无数据报走 receiver fatal 路径。
- `GENTLITE_U3V_BLOCK_TIMEOUT_MS`：U3V 块内读预算（ms，默认 `5000`，范围
  1000–600000）；块间等下一帧 leader 不限时，不会误杀间隔很长的外部触发。
- `GENTLITE_DISCOVERY_TARGETS`：额外单播发现目标；`GENTLITE_GEV_RCVBUF_KB`：
  流 socket 接收缓冲申请值（KB）。

## 目录结构

```text
gentl/       通用 GenTL producer：core、GVCP、GigE、U3V、simulator、
             packager、consumer-test 和平台说明
gateway/     Linux 中转网关：relay core、相机 backends、CLI
virtual/     虚拟相机前端：GigE、U3V 和 Null 源
board/       Orange Pi 板端部署资产
docs/        工程记录（治理、设计、验收、性能）
notes/       规范原文（仅本地；AIA/A3/EMVA 版权）
scripts/     共享构建/部署脚本
```

GenTL producer 的源码由 Linux 和 Windows 共用，区别只在最终打包产物
（`lib*.so -> .cti` 与 `*.dll -> .cti`）；平台构建说明放在
`gentl/platforms/`。完整目录树和依赖方向见
[`docs/20-design/repository-layout.md`](docs/20-design/repository-layout.md)。

## 状态

- USB3 Vision：海康 U3V 相机已验证；Windows 使用前需用 Zadig 切换为 WinUSB。
- GigE Vision：自研相机在固定 1500 字节包长 + 相机 1.2 式 8 字节 GVSP 头下
  完成 1000/1000 帧验证（该相机固件会阻塞 §11.7 fire_test_packet 协商，见
  `docs/00-governance/OPEN-QUESTIONS.md` Q35）；Linux/aarch64 同样在固定包长下
  完成 380,000 帧、2 小时 10 分长稳测试。
- `vgige` 虚拟相机：Orange Pi 5 Plus / vendor 内核 `6.1.115-rk35xx`，
  U3V 与 GigE 均运行 `1280×1024 Mono16`、30 fps。
  - NI-IMAQdx：U3V / GigE 均 100/100 帧。
  - GenTLite producer：U3V / GigE 各 5 帧，与 NI 及模拟端逐字节一致。
  - Windows GenTL U3V 需要 WinUSB；与 NI-IMAQdx 不能同时占用同一接口。
  - Null 相机同时提供 `Mono8` / `Mono16`；MVS/LD 可选 Mono8，NI 和 GenTL
    可选 Mono16。
  - 30 fps 板端 CPU 约单核 10–16%；GigE 在 1 Gbps 下最高约 44.7 fps /
    117 MB/s，U3V 最高约 95 fps / 249 MB/s。详见
    `docs/40-performance/vgige-performance-2026-11-04.md`。
- GenTL CTI 打包：`cargo cti` 在 Windows（`.dll`）和 Linux（`.so`）都能
  生成 `.cti`；两平台的 `TL_INFO_PATHNAME` 都能返回实际加载路径。
- 最新回归（2026-12-31）：64 个 GenTL 入口、GenTL 1.6 合规修复（flush/丢弃
  含在飞 buffer、incomplete 真实 `SIZE_FILLED` 与帧头 meta、过小队首不阻塞、
  stacked part 逐项结果与事件错误码）及丢包重传/心跳/fatal `abort_all` 行为
  均有单元与模拟器 e2e 测试覆盖；Windows 与 Orange Pi aarch64 Linux 原生
  `cargo test --workspace` 均零警告全绿（49 套件），并实机连虚拟 GigE 相机
  200/200 完整帧、连虚拟 U3V 相机 WinUSB 直写路径 2000/2000 完整帧与 10/10
  轮启停无 incomplete。LeadingOE/海康物理相机及外网口 `recvmmsg` 吞吐仍待真机回归。
- 规范状态：GigE/U3V/GenTL 核心路径已审计，但当前是“核心路径合规 +
  明确支持子集”，不能宣称完全符合 GigE Vision 3.0 / USB3 Vision 1.2
  全部条款。详见 `docs/10-protocol/compliance-status-2026-11-11.md`。
- 第三方宿主：NI MAX/NI-IMAQdx 正常；MVS 原生 GigE 已按标准 PFNC
  `Mono16 = 0x01100007` 打开并取流（旧值 `0x01100001` 非 PFNC，MVS 会把
  16-bit 流显示成花屏）。详见 `docs/30-validation/interop-matrix.md` 与
  `docs/30-validation/vgige-board-kernel-interop-2026-11-04.md`。

## 许可

MIT —— 见 [LICENSE](LICENSE)。`gentl/include/GenTL.h` / `gentl/include/PFNC.h`
为 EMVA 版权头文件（BSD 风格，版权头保留）。

*GenTL、GenICam、GigE Vision、USB3 Vision 为各自所有方的商标。本项目
基于公开规范的独立实现，与 EMVA、AIA/A3 无隶属或背书关系。*

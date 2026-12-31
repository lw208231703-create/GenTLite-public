# 遗留事项清单（Pending Work）

> 状态截至 2026-11-04。协议栈纯规范零非标兼容；workspace 测试全绿。
> GigE 模拟链路 + U3V 海康真机已毕业；以下事项按优先级排列。
> 每条注明：前置条件、验收标准、关联 docs/00-governance/OPEN-QUESTIONS.md。

> **2026-11-26 对账说明**：本文件保留为 2026-11-04 的时点快照。2026-11 批次
> （含 11-23~25 的八轮外部 review 修复）已推翻其中多项；当前权威状态见
> [remaining-work-checklist.md](remaining-work-checklist.md)（截至 2026-11-25）。
> 已过时条目的索引见文末「九、过时条目索引」。

## 〇、2026-11-04 vgige 虚拟相机里程碑

已完成：

- Orange Pi 5 Plus / vendor `6.1.115-rk35xx` / Type-C SuperSpeed；
- 虚拟 U3V + GigE，`1280×1024 Mono16`，30 fps，payload `2,621,440`；
- GigE 端序、NI XML 缓存隔离、legacy 1.2 GVSP、1464 payload 切片；
- NI-IMAQdx U3V/GigE 各 100/100 帧；
- GenTLite GigE/U3V 5 帧与 NI、模拟端逐字节 0 差异；
- `u3vffs` vendor 模块、DTB overlay、systemd/udev 恢复资产归档到
  `board/orangepi5plus/`；
- 完整踩坑记录：`docs/30-validation/vgige-board-kernel-interop-2026-11-04.md`。

待收尾：

- NI test packet 已由 GigE front 的设备侧 `SCPS fire_test_packet` 实现，
  NI 5/5 帧验证通过；`.icd` 的 `PacketSize=1500` 仍建议保留。
- MVS/LD 的 16-bit 显示限制；Null 已增加 Mono8/Mono16 可选模式。
- GenTL U3V 与 NI-IMAQdx 驱动互斥；切换流程见记录文档。
- LD 重复设备需用当前 CTI 复测。
- 板端 vendor 内核/DTB/u3vffs 资产已归档；`install.sh` 自动安装脚本已加入。

### 2026-11-04 无真机收尾已完成

- `cargo cti` / `gentl-packager` 跨平台：Windows `.dll`、Linux `.so → .cti`。
- `TL_INFO_PATHNAME` 在 Windows `GetModuleFileNameW`、Linux `dladdr` 实现。
- Null 支持 Mono8 / Mono16 可写切换，PayloadSize 随格式变化。
- `FrameMeta` 携带实际 payload 字节数，未知 PixelFormat 的
  `BUFFER_INFO_SIZE_FILLED` 不再为 0。
- GVCP `write_reg_from` + CCP peer 绑定/过期测试。
- `board/orangepi5plus/install.sh` 自动安装板端资产。

## 一、U3V 收尾（相机在手边，半小时级）

### U-A. 异常路径验证（手册 U7）
- **内容**：拔线→恢复（UQ6 ENDPOINT_HALT 重同步是否失速）；接收线程死亡→引擎停止（C16 修复的真机验证：DSGetInfo(IS_GRABBING)=0、EventGetData 返回 ABORT）；启停循环（R-77st block_id 复位）
- **验收**：每项行为与修复设计一致，结果回填 UQ6/C16

### U-B. 第三方 consumer 验证（手册 U10）
- **内容**：pylon 加载 `gentl_u3v.dll` 建 nodemap 抓流（GenTL 语义终极第三方验证；`Local:` URL 消费见 UQ4）
- **验收**：pylon Viewer 出图

## 二、GigE 真机验收（等合规相机；自研相机等固件）

### P1. 真机收流验收 ~~（README M2 收尾）~~ **✅ 2026-10-19 完成：1000/1000 帧零丢失**（自研改良相机 192.168.1.92，1280x1024 Mono8，1.2 式 8 字节头；固定包长模式。遗留：自动协商被 Q35 固件 fire 缺陷阻塞，待厂家修复）
- **前置**：① 合规 GigE 相机（正规海康/Basler/大恒），或 ② 自研相机（**2026-10-16 Q31 更正：SCP/SCPS 位布局整改要求已撤销**——厂家原实现合规，我方 producer 已修正）
- **内容**：`grab_camera` 跑"枚举→打开→AcquisitionStart→收 1000 帧零丢帧"
- **工具就绪**：`grab_camera` / `dump_cti` / 预飞报告 §5.2 手册（G1-G9）
- **注意**：防火墙放行相机 IP 的 UDP 入站

### P1.5. 自研相机固件整改跟踪（非本仓库）
- 未整改：~~SCPx 位布局（#1）、SCPSx 位布局（#2）~~（Q31 更正：非违规，已撤销）；广播发现应答（#4，仍成立）
- 已整改：GVSP 帧结构（1.2 式，合规）、PayloadSize 端序（#5）
- **2026-11-27 新增未整改（LeadingOE LD-V4-SW1280170590S-UC-G，192.168.1.97，GV 1.2）**：
  - **WRITEMEM 假成功**：ACK status=0、SCD `0x8012_0000`（reserved 非 0、index=0），数据不落地；三种 SCD 布局均复现。WRITEREG/READREG 正常。建议固件实现真正写入 + 正确 ACK，或回 `NOT_IMPLEMENTED`。producer 已按"4 字节走 WRITEREG + 任意 WRITEMEM 失败回退"规避。
  - **小包高帧率丢失**：Mono8 90fps 时 `SCPS=1400` 每帧只交付约 230/961 个 payload 包，`SCPS=8000` 为 165/165；NI-IMAQdx 在 2000 字节包同样大量丢包。UDP 栈计数无接收错误，丢包发生在到主机协议栈之前。建议使用方将 `GevSCPSPacketSize` 设为 4000–8000（NI 测试上限 8000）。producer 侧 2026-11-27 已加规避：§11.7 test packet 不可用时自动回退到 XML 声明的最大包长（cap 8000，见 checklist AG），无需手动设置；相机固件仍建议修 fire test / SCPS 舍入。
  - **§11.7 fire_test_packet 挂死**（2026-11-27 复测）：默认包长协商写 `SCPS_FIRE_TEST_PACKET` 后相机 ACK 成功但 GVCP 随即失联（ARP/发现/FORCEIP 均无响应，需断电重启）。producer 已规避：GV < 2.0 且 XML 声明了包长上限时跳过 fire 探测、直接用 XML 上限（见 checklist AG.1），真机复验默认路径 `SCPS0=8000`、3/3 帧且不再挂死；相机固件仍需修复。
- 整改路径选型：保持 1.2（我方补 Q28-3a）或升 3.0（receiver 零改动）

### P2. 三品牌兼容性矩阵（README M3 条目）
- **前置**：P1 完成 + 海康/Basler/大恒各至少一台；报告存 `compliance/`

## 三、M3 生产化（不依赖采购，可随时开工）

| # | 项 | 说明 | 关联 |
|---|---|---|---|
| M3-1 | **GVSP 丢包重传** | ✅ 2026-10-19：§16.7 全套——能力门控（R-197ca，GVCP Capability 0x4）+ fire-and-forget PACKETRESEND（CR-198ca/CR-201cd，GvcpClient::packet_resend）+ 乱序窗口重传（§16.7.3 QoI：1ms 初始 / 20ms 重发 / 100ms 保留，env 可调）+ 尾部缺口登记（trailer packet_id = 末包+1，R-264st）+ CR-204st/Table 19-1 标记 + CR-205st 错误包按不可恢复 + RESEND_RANGE_ERROR（CO-206st）+ S-6 重复包查重销账 + S-7 trailer block_id 不符即弃销账；sim 端块缓存重发 + 0x800C 错误包 + `set_packet_drop` 丢包注入；集成测试 resend.rs（注入 (1,3)/(1,7) 两缺口，块 1 完整恢复）。**2026-12-31 追加闭环**：legacy 1.2 PACKETRESEND 12B 线格式修复（1.2 §14.7.1 Fig 14-13）、独立 `PacketResendSender` socket（不占控制锁）、`0x8010/0x8014` 延后重试不闭合 gap、异块包隔离计数、resend 关闭有 gaps 丢弃不交付完整帧、先跑 resend tick 再喂数据报（测试 `legacy_12_packet_resend_recovers_and_uses_legacy_wire_form` 等；真机多包/连丢恢复待真机回归） | Q16/Q20 |
| M3-2 | **包大小协商（§11.7）** | ✅ 2026-10-16：test packet 二分（挂接点 `GevDataStream::start`）；`GENTLITE_GEV_PACKET_SIZE` 固定值模式；SCPS 写被拒 → FIRE-only 回退（Q33）；测试包判定 = block_id 0 + 总包长匹配 + test_data 能力的 LFSR 校验（§24.5/§24.5.1，QoI）；sim 发测试包 + 取整 clamp。**2026-12-31 追加闭环**：二分成功写回无 FIRE 最优 SCPS 并读回取整排空（`open_channel_writes_back_best_negotiated_scps`），自动回退候选钳制 NIC MTU−28B（`clamp_auto_packet_size_respects_mtu_and_floor`），通道 `x>0` 复用通道 0 XML max 判定 legacy fire 保护 | Q16/Q33 |
| M3-3 | **断线检测与恢复** | 🟡 **2026-12-31 部分闭环**：心跳改 `read_reg(CCP)` + `recv_timeout` 可唤醒（`DevClose` <200ms 返回）；非 Monitor 下 CCP 控制权位全 0 或连续 ≥3 次读失败触发一次 `control_lost`（关闭中抑制），中止全部流 engine 并对所有 DS/设备事件队列 `abort_all()` 唤醒全部 `EventGetData` 线程，此后 `DSStartAcquisition`/`DevOpenDataStream` 返回 `ACCESS_DENIED`；Monitor 只保活。新增可选 GVSP 无包看门狗 `GENTLITE_GEV_STREAM_WATCHDOG_MS`（默认 0 关）。测试 `heartbeat_close_is_immediate_and_control_loss_aborts_all_waiters`。**仍 open**：自动重连 CCP/控制通道重建未实现，真机拔网线/断链恢复待真机回归 | Q35/S-1/S-2 |
| M3-4 | **多网卡/多相机并发** | ~~多流通道扇出~~ ✅ 2026-10-16（单 DS 内扇出 K 通道，每通道 socket+线程；sim 整帧轮转；`GENTLITE_GEV_STREAM_CHANNELS` 默认 8）。~~剩余：SO_RCVBUF/绑核~~ ✅ 2026-10-16（M3-2 A 档：`GENTLITE_GEV_RCVBUF_KB` 默认 4096 读回存 ChannelCtx；`GENTLITE_GEV_RX_CORES` 接收线程亲和；connect/SIO_UDP_CONNRESET 动机不成立，不做——stream.rs 模块注释）。剩余：多 tap 相机 per-channel 槽。架构：docs/20-design/gige-100g-rx-design.md | — |
| M3-5 | ~~性能对比报告~~ ✅ 2026-10-19 初版：合规/m3-5-perf-report.md。60fps 同帧率下 GenTLite ≈10% 单核（1.37ms/帧）零丢失 vs MVS 进程 ≈0.5%（内核驱动接收，口径差异已注明）；系统级同口径复测留作可选后续 | 依赖 P1 |
| M3-6 | **FrameSink 签名贯通** | 未知格式 `SIZE_FILLED=0` 贯通真实字节数 | Q22 |
| M3-7 | **DeviceHandler peer 上下文** | sim CCP 完整语义 | Q7 |
| M3-8 | **TL_INFO_PATHNAME** | GetModuleFileNameW 取 DLL 路径 | Q10 |
| M3-9 | **1.2 式 GVSP 头接收** | ✅ 2026-10-19：8 字节 EI=0 头 + 36 字节 leader body 收发（1.2 §24 Fig 24-1/24-3，规范渲染图 + Aravis 0.8.30 双核验，简报原引布局已按图更正——Q34）；`decode_auto` 按 EI 位逐包判别；组帧 stride 统一改首 payload 推断（SCPS-stride 传入删除，legacy/3.0 头开销语义 36/48 不再影响组帧）；sim `StreamConfig.legacy_headers` 发射模式（SCPS 语义按 36）；集成测试 `legacy_12_header_stream_end_to_end`（含协商共存）。真机 1.2 相机（Q28，#1 SCP 阻塞解除后）验收 | Q28-3a/Q34 |
| — | **GVRSP（RoCEv2）传输** | 协商/切换骨架 ✅ 2026-10-16：Streaming Capability(0x092C)/Configuration(0x0960) 读写、Table 36-2 校验、R-667cd BUSY、GVRSP-only 设备在 DevOpenDevice 干净报 NOT_IMPLEMENTED（含 sim 三模式 + 端到端测试）。**数据路径未做**：需 WinND SPI FFI + RDMA 网卡 + 无损网络（PFC）+ 对端支持，硬件到位后按 Part 4（§27-35）逐章实现； RxBackend trait 挂接点 = GevDevice.transport / GevDataStream::start 的 match | — |

## 四、U3V 生产化观察项（真机长尾）

| # | 项 | 说明 | 关联 |
|---|---|---|---|
| UQ6 | ENDPOINT_HALT 重同步 | 🟡 2026-12-31 更新：双端点 `flush`+`reset_pipe`（Linux `clear_halt` / Win `WinUsb_ResetPipe`）与 Windows 非超时错误 best-effort reset 已落地并测试；`request_id` 先比过滤杂 ACK/PENDING_ACK，去 8 轮上限改 5s 总 deadline。EP0 `SET_FEATURE(ENDPOINT_HALT)` 人为 stall 经裁定**不做**（xHCI software stall 兼容风险，NI 驱动设 `stalling_disabled`，§4.1.4.1.2 记为已知偏差）。**拔线物理恢复/自动热插拔仍 open**，待 U-A 真机验证 | U-A |
| UQ7 | DEI 事件通道投递 | ✅ 已实现（见九）；2026-12-31 再闭环：`EVENT_DATA_VALUE` 精确 SCD 裁剪、`EVENT_SIZE_MAX` 按 EIRM 对齐实值、末注销 `EI_CONTROL=0` 停泵/重注册重启（`register_unregister_stops_and_restarts_pump`）、事件队列上限 1024（满丢最旧）。仍不支持一包多 MultiEvent 拆分 | — |
| UQ9 | 传输粒度特性 | 1MiB TS 已验证可用；高带宽下的粒度调优属 RAW_IO 完整档 | R1 |
| — | GenDC payload 模式 | 干净拒绝（UQ8）；真机有需求再实现 | UQ8 |

## 五、RAW_IO 优化（PENDING.md R1）

- **最小档：已完成并真机验证**（2026-10-14）：RAW_IO 策略 + MPS 对齐请求 + 非对齐片暂存拷贝；100/200 帧复验通过（见 UQ16）
- **完整档（挂起，仍 open）**：完整多 URB 异步预投递池（libusb async 池）未做；触发条件：高带宽 U3V 相机实测丢帧/吞吐不足
- **2026-12-31 已闭环的流路径优化（测试通过，真机吞吐待验）**：`scratch`/`leader`/`trailer` 循环复用（去每帧 ~512KiB 分配）；payload 对齐快路径经 `with_target_window` 直读 consumer buffer（`direct_write_multi_piece_matches_pixels_and_size_filled`）；去掉 30s 硬饥饿死线（块间只 100ms 轮询查 stop 不限时，块内预算默认 5000ms，`GENTLITE_U3V_BLOCK_TIMEOUT_MS`，clamp 1000..=600000）；WinUSB `read_stream_direct` 去 `PendingRead` staging 直写调用者缓冲（已对开发板 U3V 虚拟相机实 USB 验证 2000/2000 帧完整 + 10/10 启停循环 0 incomplete；物理海康相机待回归）。

## 六、可选大项（讨论后定）

| 项 | 说明 | 预估 |
|---|---|---|
| **Linux 可移植** | **Phase A ✅ 2026-10-21（GigE 链路 + 公共 crate）**：sys 后端抽象落地（`gentl-gige/src/sys.rs`、`gentl-simulator/src/sys.rs`，cfg 双实现，Windows 代码原样搬入零行为变化）；gentl-u3v 加 Linux 编译桩（枚举空/打开 NOT_IMPLEMENTED，运行时安全）；windows-sys 移入 `[target.'cfg(windows)'.dependencies]`，unix 侧加 libc；consumer_dll 测试双平台（Linux 加载 `libgentl_gige.so` 全量导出回归）。双端验证：Windows 132 测试全绿 0 警告；板子（Orange Pi 5 Plus aarch64）122 测试全绿 0 警告（差 10 = u3v WinUSB 专属 9 + mask_from_prefix 1，均按预期跳过）；aarch64 环回基线入库 docs/20-design/gige-100g-rx-design.md §8（22.1–22.2 Gbit/s / 0.17 Mpps）。**Phase B ✅ 2026-10-23 代码完成（U3V rusb/libusb 后端）**：`usbio` 重组为 `UsbPipe` trait（最小面：bulk 读写/flush/策略/MPS）+ `winusb.rs`（WinUSB 原样迁入）+ `libusb.rs`（rusb，链系统 libusb）；control/stream 完全平台无关（GenCP 事务/SIRM 重组经 trait 收发）；Linux 发现按 §3 描述符层一次匹配，Device Info 重序列化喂共享解析器（`descriptors.rs` 双端单测）；UQ16 累积读层下沉 usbio/mod.rs 并新增 8 个 MockPipe 单测双端运行；Linux 宿主侧 QoI 裁定记 docs/00-governance/OPEN-QUESTIONS.md Q37，事实回填 docs/10-protocol/u3v-wirefacts.md "Linux 后端事实"节。Windows 150 测试全绿 0 警告（143 基线 + 7 新增）。**遗留：~~板子 aarch64 构建+测试验证~~ ✅ 2026-10-23 晚补齐：板端 0 警告 0 错误（rsproxy 镜像配置于板子 /root/.cargo/config.toml，rusb 链系统 libusb-1.0.28）；`cargo test -p gentl-u3v` 29/29 全绿（packets 10 + descriptors 3 + usbio 累积层 8 + control 2 + stream 2 + lib 2 + linux-discovery 2）；vgige 四 crate 11/11（core 4/back 1/cli 2/relay_e2e 4）；zopfli 0.8.1 钉完好**。**剩余唯一遗留：真机验收待海康相机插板子 USB3 口**（`lsusb` 应见 `2bdf:` 前缀 VID；然后 `cargo run --release --example grab_u3v` 自枚举自抓图（默认 50 帧，自动选第一台），或 `grab_u3v <GUID> 100` 抓 100 帧；或 `dump_cti target/release/libgentl_u3v.so` 看枚举/GUID） | 3-4 天 |
| GenTL 可选特性 | chunk(v1.3)/parts(v1.5)/composite(v1.6)——桩合法返回 NOT_IMPLEMENTED，真机有需求再填 | 按需 |
| M5 社区化 | 英文文档、语义化版本发布、camera_prj 切换吃狗粮 | 按 README M5 |

## 七、已完成（备查）

M1 ✅ / M2 模拟链路 ✅（100 帧零丢帧）/ M4 ✅（海康真机 200/200 + 规范复核）/
预飞审计双路径 ✅（不合规项全修复）/ RAW_IO 最小档 ✅ / Basler 风格命名对齐 ✅

## 八、智能相机网关（vgige，台账 docs/20-design/linux-vgige-design.md）

### GW-1. v1 ✅ 2026-10-22（单体 linux-vgige，真机毕业）
- **内容**：Orange Pi 双网口盒子智能相机网关——对外网口 `GvcpServer::start_bound(up_ip, …)` 扮演虚拟 GigE 设备，对内 GVCP 常驻 CCP(EA) 驱动真机（DownGuard 孤儿守卫 + EA 后 1s 稳定窗，Q35 族）
  - 控制面：bootstrap/厂商区透传 + GEV 状态原样映射（错误透传）；虚寄存器（DEVICE_MAC/CURRENT_IP=对外网口真值、FIRST_URL→注入 XML、GVCP_CAPABILITY 掩 packet_resend/R-197ca、CCP 简化模型 §36.46）；定制窗口 0x2000_0000（Version/AI_Result/AI_Score/FrameCountRelayed/UserCommand + 通用 RW 槽）；XML 注入内建 SmartCamera Category + `--ext-nodes` 用户片段
  - 图像面：虚拟通道 0——SCP≠0 开流（R-586cd/BUSY、R-091ca 级联关流），`GvspReassembler` 重组（1.2/3.0 自适应）后**恒以 3.0 式重发**（EI=1 20B 头 §24.2、36B leader §25.2.1、block_id 自 1 R-259st、按虚拟 SCPS0 切片）
  - 真机整改：zip XML 透明解压（§14.1.1）、READMEM 512B 分片（13KB 分片是 LeadingOE 控制面失能触发器）
- **验收**：真机 1000/1000 帧（192.168.1.89）+ 烤机 44000/44000 帧 @≈0.94Gbit/s（compliance/relay-burn-15min-report.md）

### GW-1.5. Step 1 拆分 ✅ 2026-10-23（linux-vgige → vgige/ 四 crate）
- **结构**：`vgige-core`（传输无关：`CameraBack`/`FrameSource`/`FrameSession`/`CanonicalFrame`/`RegisterSpace`/`XmlMerger`/`Relay` 驱动环）+ `vgige-back-gige`（GVCP/GVSP 后端）+ `vgige-front-gige`（GvcpServer 前端 + GVSP 3.0 会话）+ `vgige-cli`（bin/netid/signal/e2e）；根 members 替换，旧目录删除
- **零行为变化**：143 测试语义原样（唯一测试修正：关流静默断言改"先冲刷在途包再监听"，消除既有竞态）；接缝克制（trait 只到能插 U3V 为止）
- **验证**：Windows `cargo test --workspace` 143 全绿 0 警告；aarch64 板四 crate 测试复核（SSH 配方，结果回填台账 §6.4）

### GW-1.6. Step 2 back-u3v ✅ 代码完成 2026-10-26（真机待相机）
- **内容**：gentl-u3v 加 **pub client facade**（`U3vCamera`/`U3vStream`，库形态复用 control/packets/stream/usbio 全部协议件，零复制；`from_pipes` 测试缝）；`vgige-back-u3v` 实现 `CameraBack`（GenCP→GEV 状态码映射表，公共码 0x8001-0x8007 同命名空间透传）+ `FrameSource`（SIRM 开流 + 块拉取 → CanonicalFrame，CR-86st/R-127sr 语义与 GenTL producer 一致）；`CameraBack::fetch_identity` 接缝（U3V=ABRM 快照零线上读取）；fake GenCP 设备 e2e 4 项（透传/错误码/XML 注入/U3V→3.0 流中继）；CLI `--back u3v`（编译特性二选一，双 producer 同图链接符号冲突）
- **验证**：Windows 全 workspace 155 全绿 0 警告（gentl-u3v 28 零回归）；aarch64 板 45 项全绿（含 u3v e2e）；**待 U3V 相机真机验收**（Q38）

### GW-1.7. Step 3 front-u3v ✅ 代码完成 2026-10-26（整机集成待验）
- **结构**：`vgige-front-u3v` 两层分离——`device/`（设备侧协议状态机：ABRM/SBRM/SIRM 寄存器文件 + GenCP 命令服务 + §5.5 块发射器 + §3.2 描述符构造，纯内存可测）+ `gadget.rs`（Linux FunctionFS 物理层，configfs/ep0/端点桥接）。gentl-u3v 下沉设备侧编解码（packets 模块转 pub）
- **接缝**：`U3vStreamSession`（FrameSession）+ `Relay::open()`（Stream Enable 触发的编程式开关）；寄存器语义与 back 对称（bootstrap/厂商区转发 CameraBack、定制窗口本地、manifest 暴露注入 XML）
- **测试（无硬件验收）**：**配对测试=王冠**（device/ 内存字节流 ↔ gentl-u3v 自家 U3vCamera：bootstrap/能力门控/XML 注入/SIRM 配置/Mono8 逐字节）；矩阵格 e2e 4 项（Stream Enable 级联开闭下游）；desc 字节级 4 项（EF/02/01 身份三元组 + Device Info 经 gentl-u3v 解析器往返）；Windows 全绿 0 警告、板端全绿
- **待验**：Orange Pi dwc3 gadget bring-up（libcomposite/configfs/Type-C），Q39 记录 MPS/GUID/VID 等 QoI 裁定；矩阵 "GigE相机→U3V设备" 格因双 producer 符号冲突编译期拒绝（Q38-7），v1 由相邻格覆盖拼合

### GW-1.8. back-null 合成模式 ✅ 2026-10-26（gadget 演示解锁）
- **内容**：`vgige/vgige-back-null`——无相机时网关照跑：`NullBack`（读 0[XML 三寄存器按流几何播种]/写 no-op/内建最小 GenApi 合法 XML[LittleEndian，SmartCamera 由注入器补]）+ `NullFrameSource`（30fps 1280×1024 Mono8，`(k+block) mod 256` 可校验图案）；CLI `back-null` 特性 + `--back null`（`--down` 可省）
- **矩阵**：新增两格——back-null×front-gige、back-null×front-u3v（**后者=gadget 整机演示形态**：`--no-default-features --features back-null,front-u3v --back null --front u3v --u3v-payload 1310720`）；back-gige×front-u3v 编译期拒绝不变
- **测试**：NullBack 4 项（寄存器语义/身份/XML、帧尺寸+图案逐字节[blocks 1/2]、next_frame 契约[None⇒等满窗口，调度容忍写法]、close no-op）；Windows workspace 174 全绿 0 警告、板端 vgige 33 全绿；READY 冒烟 `down=null xml=6289B nodes=5 stream=on`
- **板端**：UDC `fc000000.usb` 已出现，gadget 演示前提就绪（整机联调由用户执行）

### GW-2. v2 候选（讨论后定）
| 项 | 说明 |
|---|---|
| 双 producer 符号去冲突 | 把 gentl-gige/gentl-u3v 的 GenTL 导出面移到独立 wrapper crate（或 unions），解锁 "GigE 相机 → U3V 设备" 单体链接格 |
| 整机 bring-up | front-u3v gadget 在 Orange Pi 上跑通 + PC 侧 pylon/MVS 抓流（Q39 清单）；back-u3v 真机验收（Q38） |
| Step 2/3 真机闭环 | U3V 相机 ↔ 网关 ↔ U3V 客户端全链路；GigE 相机 ↔ 网关 ↔ U3V 客户端 |
| 多客户端抢占 | DeviceHandler peer 上下文（M3-7 同款阻塞）+ 虚拟 CCP 真实语义 |
| 多通道扇出 | 虚拟通道 x>0 → 真机通道映射或单通道多播 |
| 对外 PACKETRESEND | 虚拟侧块缓存 + §16.7 应答（重组缓冲即缓存源） |
| SmartCamera 挂 Root | 解析真机 Root Category 补 pFeature（需轻量 XML 结构解析） |
| 业务层 | AI_Result/AI_Score 真实生产者（front-gige 的 RegisterSpace 与 front-u3v 的 RegisterFile 均已留 `set_ai_result/set_ai_score` 钩子） |
| GenApi 消费验证 | consumer-test C++ 经网关连 sim（复用 sim_server 手册模式） |

## 九、过时条目索引（2026-11-26 文档对账）

以下条目的结论已被后续实现推翻，阅读时以 `remaining-work-checklist.md` 为准：

- `:39-47` U-A/U-B（U3V 异常路径、pylon 第三方 consumer）：U3V 全链路与 gadget
  前端已在板端验收（500/500 帧、SuperSpeed、NI 矩阵 96/96），仅剩异常注入专项。
- `:84-85` UQ7「DEI 事件通道投递未接」：已实现（EIRM/DEI 事件泵与
  EVENT_REMOTE_DEVICE 全链路），见 OPEN-QUESTIONS UQ7 后续状态。
- `:86` UQ9 与 `:91` RAW_IO「1 MiB TS 已验证可用」：实测 1 MiB 分段触发 EPIPE，
  现用 512 KiB（见 OPEN-QUESTIONS UQ9 后续状态与 docs/40-performance/u3v-bandwidth-2026-11-04.md §8）。
- `:99`「GenTL 可选特性 chunk 桩」：chunk 已实现（GigE/U3V 双端 + DSGetBufferChunkData）；
  仍为桩的只有 Buffer Parts / Composite / flows。
- `:116-135` GW-1.5~1.8 的 `vgige/` 四 crate 路径：2026-11-10 已重构为
  `gateway/`（core/backends/cli）+ `virtual/`（gige/u3v/null）。
- `:137-148` GW-2 中「双 producer 符号去冲突 / back-gige×front-u3v 编译期拒绝」：
  已由 `cti-exports` feature 隔离解决，该组合可以链接；「对外 PACKETRESEND」
  已实现（块缓存 + 能力位广播）；「SmartCamera 挂 Root」已实现（XmlMerger）。
- `:72` M3-4 遗留「多 tap 并行块撞 DsCore 单 in-flight 槽 / per-channel 槽位」：
  2026-11-26 已实现（`FrameSink` token 化，多通道可并发持有帧；见
  docs/00-governance/remaining-work-checklist.md AD 节）。
- `:85` UQ7 与虚拟 U3V 前端事件：2026-11-26 已实现下游相机事件 → EIRM
  `EVENT_CMD` 转发（见 AD 节），不再只是"能力缺口"。

## 十、2026-12-31 补充闭环记录（GenTL 1.6 合规与传输健壮性）

以下项本轮已闭环（依据为单元/模拟器集成测试与全工作区回归；Windows
`cargo test --workspace`/`cargo all` 通过，Linux 交叉 `cargo check --workspace --all-targets`
零警告通过）。**均未经 LeadingOE / 海康 U3V 真机回归验收**：

- **DsCore flush / 交付语义**（`gentl/core/src/ds.rs`）：
  - `ACQ_QUEUE_ALL_DISCARD`（op=4，§6.4.4.2）与 `ACQ_QUEUE_ALL_TO_INPUT`（op=2，
    §6.4.4.1）覆盖 Filling 在飞 buffer（释放前保持 Filling 防过早 revoke，释放后回
    干净 `Announced` / input，不进 output、不发 NewBuffer）——修 flush 后旧在飞帧
    复活推事件缺陷（测试 `all_discard_prevents_filling_buffer_resurrection`）。
  - 过小队首 buffer 不再队头阻塞：`begin_frame` 立即交付 `Filled` +
    `IS_INCOMPLETE=1` + `DATA_LARGER_THAN_BUFFER=1` + `SIZE_FILLED=0` +
    `DATA_SIZE=payload_size` 并发 NewBuffer，传输层照常排空（测试
    `too_small_buffer_delivered_without_blocking_head`、`too_small_buffer_reports_data_larger_than_buffer_without_stall`）。
  - 半帧 `abort_frame` 填真实 `SIZE_FILLED` 与帧头 `meta`（见 OPEN-QUESTIONS Q22 补充）。
- **Buffer Parts / 事件错误码 / 其他 GenTL 合规**：
  - `DSGetBufferPartInfoStacked`（GigE/U3V）按 §6.3.5.18 逐项执行写 `iResult`
    （不支持 part 写 `GC_ERR_NOT_IMPLEMENTED`），整体成功返回 `GC_ERR_SUCCESS` 并
    保存/恢复 `GCGetLastError`；非法句柄返回 `GC_ERR_INVALID_HANDLE`（原 -1003 已修）。
  - 事件接口错误码（对应 preflight **S-8**，已销账）：句柄 token 不存在或模块类型与
    请求事件类型不匹配（及非事件模块句柄传 `EventGetData`）返回 `GC_ERR_INVALID_HANDLE`；
    模块匹配但 event id 不支持仍 `GC_ERR_NOT_IMPLEMENTED`。
  - GigE `BUFFER_INFO_PIXELFORMAT_NAMESPACE` 改回 `4`（PFNC_32BIT，§6.4.4.6，原误为 GEV=1）。
  - `GevStatus` 不再一律映射 `IO`：`0x8001→NOT_IMPLEMENTED`、`0x8002/0x8005→INVALID_PARAMETER`、
    `0x8003→INVALID_ADDRESS`、`0x8004/0x8006→ACCESS_DENIED`、`0x8007→BUSY`，其余仍 `IO`
    （测试 `gev_status_maps_to_gentl_codes`）；XML URL 读取走带 `0x8001` READREG 回退的 `read_mem`。
  - 事件测试：`abi_part_info_stacked_buffer_info_and_event_handle_errors`（两家 `lib.rs`）。
- **GVCP/GVSP 与发现/URL**：
  - `GVCP wait_ack` 过滤非设备 IP、`req_id`/`acknowledge` 不符或非 GVCP CMD/ACK 标识
    杂包，PENDING_ACK 延长受总上限 `max_tx_timeout`（默认 5s）约束并恢复 500ms 读超时
    （测试 `pending_ack_flood_bounded_by_max_tx_timeout_and_restores_socket_timeout`）。
  - 发现 `discover_all` 每 NIC 绑定本机 IPv4 并行发现、按 req_id 过滤 ACK、同 MAC
    去重优先同子网 IP；控制 socket `connect` 自动绑路由出口 IP，流/消息事件 socket
    绑定并过滤来源 IP == 相机 IP；`GCGetNumPortURLs` 识别 Second URL（0x400），
    `local:` 大小写不敏感，内部拉取支持 `file:`（百分号解码+zip）与 `local:`。
- **仍明确 open（勿误标完成）**：U3V 完整多 URB 异步预投递池（UQ16/libusb async 池）、
  物理拔插自动重连/热插拔恢复、CCP 自动重连、一包多 MultiEvent 拆分、
  Multi-part/GenDC/Buffer Parts/Composite/Flow、Action Command、PTP、CSE、
  `DSGetStatistics`、组播发现/组播流、IPv6、U3V EP0 SET ENDPOINT_HALT（裁定不做）。

### 2026-12-31 NI-IMAQdx 26.8 交叉验证补充（设备侧/模拟器/中转站）
用 NI-IMAQdx 官方 C API（`niimaqdx.dll` 26.8，与 NI MAX 同一协议栈）交叉测试发现并闭环：
- 中转站/虚拟 GigE `SCPS`：**不再按链路 MTU 静默圆整**（2026-12-31 二次修正，`relay.rs` `clamp_scps_size`）。此前的 MTU 圆整虽让 §11.7 test packet 在 MTU=1500 链路上可达，但 NI-IMAQdx 写入 `PacketSize=8000` 后不回读 SCPS0，仍按 7952B/包偏移重组，而实际每包 1452B，导致整帧约 82% 为零（NI MAX 黑底稀疏横线花屏）；现改为 SCPS0 原样保留请求值（clamp 52..65535、4B 对齐），超 MTU 的数据报由 IP 分片透明承载，test packet 在 DF 发送失败时回退为可分片发送。实测 NI 默认 PacketSize=8000 下 1280×1024 Mono16、4096×4096 Mono8 像素内容正确（零占比 0.5%/98.6%），GenTLite producer 仍正确。
- Null 后端 `read_block`/`write_block`（`virtual/null`）原先非单字长度返回全零/丢弃写，改为逐 4 字节循环调 `read_reg`/`write_reg`（非 4 对齐返回 `0x8005`），修复 GenApi 多字块读写出错。
- `gentl/simulator` XML 补 SFNC 必需只读 `PayloadSize` 节点及 `REG_PAYLOAD_SIZE`（`0x10034`）动态同步与写保护（`WRITE_PROTECT`）：原模拟器 XML 缺 `PayloadSize` 导致经中转转发后 NI 读到 `PayloadSize=0` 丢弃全部帧。
- 中转站上游 R-567s 修复（`relay.rs` `acq_gate` + `space.rs` XML `AcquisitionStart`/`AcquisitionStop` 地址解析）：XML 声明 `AcquisitionStart` 时，上游在收到主机 `AcquisitionStart` 前只排空缓冲不发常规流帧（测试包窗口干净、SCPS 可写、测试包正常发出）；未声明 `AcquisitionStart` 的测试 XML 保持原行为。新增 e2e `relay_holds_regular_stream_until_acquisition_start_r567s`。
- NI-IMAQdx 实测结果（默认参数、无手工设包长）：直发虚拟 GigE `cam5` 100/100 帧、穿两跳中转链路 `Null 源 → 中转站 → NI` 100/100 帧（NI 自身统计 `lostBuf=0, lostPkt=0, reqResend=0`）；NI 原生 USB3 Vision 栈（U3V 接口切 `niu3vk` 驱动，测后已切回 `oem92.inf` WinUSB）对虚拟 U3V gadget `cam4` 100/100 帧；NI 动态改 ROI `640×480`/`1280×1024` 各 50/50 帧。XML 经 NI 自带 `GenApiSchema_Version_1_1.xsd` 校验 0 错误。

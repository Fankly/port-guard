# port-guard

跨 Windows/macOS 的本机端口白名单工具。当前处于**预览阶段**：macOS 已接通桌面界面 ↔ 后台服务 ↔ PF 规则挂载 / pflog 持续采集 / 事件库链路，并可由应用安装 LaunchDaemon；Windows 仍只有预览壳，缺少 WFP 执行层。真机流量验收、代码签名与公证尚未完成。

## 当前能力

- 将端口、TCP/UDP、多个 IP/CIDR 编译为独立 PF anchor 内容。
- 同时生成 IPv4、IPv6 规则；配置端口的反向流量也参与实验规则匹配。
- 调用本机 `pfctl -n` 检查语法，不加载规则。
- 生成限定来源 IP、本机 IP、协议和端口的双向状态清理请求；指定接口用于核对本机地址，默认只预览。
- 提供明确标记的实验性 `DIOCKILLSTATES` 调用，用于具备管理员授权的实验机。
- 解析 Darwin PFLOG 的真实 action、地址、端口和规则信息；拒绝把普通网卡抓包当成防火墙日志。
- 从已存在的 pflog 接口读取元数据；支持离线 classic pcap 解码。
- 后台服务 `port-guard-service` 在 macOS 上挂载独立 PF anchor、按策略启动 pflog 持续采集、写入 SQLite 事件库（聚合、扫描告警、保留与缺口记录）；桌面端与浏览器预览均可通过本机 Unix socket 查询服务状态、应用/撤销规则、读取事件与告警。
- 当新策略把某个**单 IP 来源**移出白名单时，服务在挂载新规则后尝试对该来源、端口、协议发送精确状态清理请求（实验性 ABI；不执行全量状态清理，CIDR 来源无法枚举，实际撤权效果仍需真机流量验证）。
- 应用内提醒：检测到新的拦截事件、采集停止或日志缺口时弹出 toast，并通过 macOS 通知中心发送系统通知（`osascript display notification`，不需要额外插件）；Windows 系统通知尚未接入。
- 提供双端口 TCP 和单向 UDP 测试工具。
- 提供 Tauri 2 桌面壳：React 界面通过受限 IPC 读写本机 SQLite，并由 Rust 侧复用规则校验；端口规则页提供“系统防火墙执行”面板，可预览应用计划、确认应用、撤销规则；设置页显示后台服务状态、诊断项，并可在 macOS 上请求管理员授权安装/卸载 LaunchDaemon；访问日志页在服务可用时读取持续采集的事件与扫描告警。浏览器预览仍可独立运行。
- 在“端口规则 → 电脑原有规则”中，根据后端运行系统自动读取原有防火墙规则，按允许、阻止、地址转换/端口转发、规则入口和其他配置分类，支持搜索、来源筛选和分页。

系统规则读取为只读快照，不会导入应用白名单或修改防火墙。macOS 读取 `/etc/pf.conf` 及其 `load anchor` 引用文件、内核 PF 过滤/转发规则（递归 anchors）、应用防火墙状态与应用规则；配置文件与内核规则分别标记。Windows 使用 PowerShell `Get-NetFirewallRule -PolicyStore ActiveStore`，保留协议、地址、端口、应用、规则启用状态及配置文件信息。权限不足、超时和不支持的系统会显示明确的读取状态。Windows 读取器已做数据解析测试，仍需 Windows 实机验证。

尚未完成：Windows 执行层（WFP 过滤器与防火墙规则写入、Windows 事件采集、Windows 服务注册）、Windows 系统通知、macOS 真机流量验收（P0 尚未执行）、网段来源的精确撤权、代码签名与 macOS 公证。原型有意不提供自动启用 PF、全量加载主规则集或全量清理状态的命令。不能仅凭语法检查或 ioctl 返回成功就宣布访问权限已撤销。

**卸载会清空本应用的 anchor**：设置页卸载后台服务时，服务执行 `pfctl -a dev.portguard -F all` 移除 `dev.portguard` anchor 下的全部规则，并删除 `/etc/pf.anchors/dev.portguard`。它不会触碰主规则集或其他 anchor，但“清空 anchor”确实是一次全量删除；若你手工往该 anchor 里加过规则，卸载时这些规则也会一并消失。事件数据库和日志保留在数据目录，不会删除。

## 界面设计预览

`ui/` 是 React + TypeScript 的界面（Tailwind CSS 4 + Radix UI/shadcn 风格组件 + Motion + Zustand + TanStack Query + Recharts），包含总览、端口规则、访问日志、操作日志、设置五个页面和规则编辑抽屉。浏览器通过本机回环 HTTP 后端读取系统规则及 SQLite，Tauri 桌面端通过 IPC 访问相同 Rust 逻辑；空数据库不写入演示规则。

```sh
cd ui
npm install
npm run dev    # 同时启动界面 :1420 与本机 API :1421
```

若提示端口已占用，可直接使用已启动的界面 `http://127.0.0.1:1420`，或在原终端按 Ctrl+C 停止服务后重启。需要同时运行另一实例时，在 `ui/` 中执行 `npm run dev -- --port 1423 --ui-port 1424`，打开 `http://127.0.0.1:1424`；API 代理自动使用指定端口。

也可先运行 `npm --prefix ui run build`，再运行 `python3 tools/web.py`，打开 `http://127.0.0.1:1422/#/rules`。两种浏览器运行方式均读取运行后端的电脑，而非浏览器所在设备。

需要 Node.js 20.19+（仓库提供 `ui/.nvmrc`，当前为 Node 24）。设计说明、页面截图和待确认项见 [`docs/界面设计.md`](docs/界面设计.md)。

## 桌面端（Tauri 2 + SQLite）

`src-tauri/` 按 [`docs/技术选型与验证计划.md`](docs/技术选型与验证计划.md) 的技术方向搭建：

- React/TypeScript 界面运行在系统 WebView 中，浏览器预览仍可独立使用。
- Rust 命令层调用 `pf-probe` 的规则核心重新校验端口、协议和 IP/CIDR，再写入 SQLite（rusqlite）；前端不能绕过校验。
- 桌面端通过 `src-tauri/src/service_client.rs` 使用 `port-guard-ipc` 帧协议连接后台服务（macOS：`/var/run/port-guard/service.sock`，开发环境自动回退到 `<项目目录>/.port-guard-dev/service.sock`，可用 `PORT_GUARD_SERVICE_SOCKET` 覆盖）。规则不会由界面进程直接写入系统；必须经后台服务校验、生成应用计划并由用户确认后挂载。
- 后台服务二进制作为 Tauri `externalBin` sidecar 随安装包分发；macOS 安装包在设置页“后台服务管理”中请求管理员授权安装为 LaunchDaemon（`port-guard-service --install --user <uid>`），卸载使用 `--uninstall`（会清空 `dev.portguard` anchor，详见上文说明）。
- `preview_policy` 仍只生成独立 anchor 预览文本。
- 服务不可用（未安装、未启动）时，界面明确显示原因与安装入口，规则只保存在本机 SQLite，不会宣称已生效。

macOS 真机挂载/撤销仍需管理员权限与流量验证；Windows 执行层（WFP）、Windows 命名管道传输与 Windows 服务注册仍未实现，Windows 安装包只包含界面、SQLite 与后台服务程序（Windows 平台会明确拒绝挂载规则）。

前后台 IPC 契约、联调步骤与本轮验收结果见 [`docs/前后台联调.md`](docs/前后台联调.md)。

### 后台服务开发联调（无管理员权限）

```sh
# 终端 1：启动开发模式服务（普通用户权限、不挂载规则、不采集真实流量）
cargo run -p port-guard-service -- --dev

# 终端 2：启动桌面端或浏览器预览，界面会自动发现 .port-guard-dev/service.sock
python3 tools/desktop.py dev
# 或
python3 tools/web.py --dev
```

开发模式用于验证状态读取、诊断、事件查询与告警确认；`plan_apply`/`apply` 会被服务以“开发模式不采集真实流量”拒绝，这是预期行为。要验证真实挂载，请在 macOS 上构建安装包并通过设置页安装后台服务（或由管理员直接运行 `port-guard-service --install --user <uid>`）。

### Windows 现状

- 预览包（界面 + SQLite + 后台服务 sidecar）通过 `.github/workflows/windows-build.yml` 在 `windows-latest` 上验证；每次 push/PR 运行 `cargo test --workspace`，手动触发可构建 NSIS 安装包。推送版本标签后，Release 工作流自动构建并发布安装包。产物不包含 WFP 执行层，因此不会拦截任何流量。
- `doctor`、`check`、`plan-update`、`kill` 只在 macOS 可用；在 Windows 上执行会返回明确的“仅 macOS”错误，而不是找不到 `pfctl` 的模糊失败。`render`、`decode` 和桌面壳在各平台都可用。
- 界面的设备名、引擎名、日志源与首次演示数据按平台渲染：Windows 显示 `WFP` / `WFP 事件` / “这台 PC”，macOS 显示 `PF` / `PF 日志` / “这台 Mac”。
- `bundle.targets` 为 `all`，Windows 安装器使用 `embedBootstrapper`（未内嵌 WebView2 离线包，目标机缺少 WebView2 时需要联网）。产物未做代码签名，Windows 会提示 SmartScreen“未知发布者”。

首次准备与启动：

```sh
npm install                  # 安装 Tauri CLI
npm --prefix ui install      # 安装界面依赖
python3 tools/desktop.py dev # 启动桌面窗口；需要 Node.js >= 20.19
```

构建前端和桌面二进制：

```sh
npm --prefix ui run build
python3 tools/desktop.py build --no-bundle
```

`tools/desktop.py` 与 `tools/dev.py` 共用 `.local-toolchain.json` 的本地 Rust 工具链配置；`build`/`dev` 会先通过 `tools/release.py sidecar <target>` 构建后台服务 sidecar 到 `src-tauri/binaries/`，再调用 Tauri（`externalBin` 需要该文件存在）。SQLite 文件位于系统应用数据目录，实际路径显示在设置页“运行状态”中；删除它等同于清空本机预览数据。

## GitHub Releases

推送 `v*` 版本标签后，[Release 工作流](https://github.com/Fankly/port-guard/actions/workflows/release.yml) 自动构建 Windows x64、Mac Apple 芯片和 Mac Intel 安装包（每个平台先构建后台服务 sidecar），全部成功后发布到 [Releases](https://github.com/Fankly/port-guard/releases)，并附上更新说明与 SHA-256 校验文件。标签含 `-beta`、`-rc` 等后缀时自动标记为预发布。`tools/release.py prepare` 会同步全部 workspace crate 的版本号与 `Cargo.lock`。

完整步骤、仅构建验证与失败重试见 [`docs/RELEASING.md`](docs/RELEASING.md)。

## 开发

要求：macOS、Command Line Tools、Rust 1.99.1、Python 3。Rust 版本在 `rust-toolchain.toml` 固定，依赖在 `Cargo.lock` 固定。

普通环境可直接执行：

```sh
python3 tools/release.py sidecar "$(rustc -vV | sed -n 's/^host: //p')"
cargo test --workspace
cargo build
python3 -m unittest discover -s tests -v
```

桌面端把 `port-guard-service` 作为 Tauri `externalBin` 打包，Tauri 的构建脚本要求 `src-tauri/binaries/port-guard-service-<target-triple>` 已存在；首次运行 `cargo test --workspace` 前需要先执行上面的 `sidecar` 命令（`python3 tools/desktop.py build` 会自动执行）。

当前机器使用工作目录内安装的 Rust，不修改全局环境。`.local-toolchain.json` 记录本机位置，已被 Git 忽略：

```sh
python3 tools/dev.py test
python3 tools/dev.py build
python3 tools/dev.py test -p port-guard-desktop
python3 -m unittest discover -s tests -v
```

换机器时可以使用自己的 Cargo，或通过 `PORT_GUARD_TOOLCHAIN` 指定包含 `cargo/` 和 `rustup/` 的本地工具链目录。

## 无系统修改的运行方式

当前机器已生成 `dist/macos-arm64/pf-probe`，可以直接运行 `./dist/macos-arm64/pf-probe doctor`。这是在本机编译的 Apple 芯片命令行程序，不是通用安装包，也不表示 Intel 或其他系统版本已通过实测。

示例中的 `192.0.2.*`、`2001:db8::*` 是文档地址。`18080` 为实验受管端口，`18081` 为对照端口；实际网页服务的 `8080` 可以之后作为另一份策略配置。

```sh
python3 tools/dev.py run -- doctor
python3 tools/dev.py run -- render --policy examples/policy.json
python3 tools/dev.py run -- check --policy examples/policy.json
python3 tools/dev.py run -- kill --source 192.0.2.20 --local 192.0.2.10 --port 18080 --protocol tcp --interface en0
```

`render` 输出的是 **anchor 内容**，不是主规则集。若指定 `--out`，目标文件必须不存在，防止覆盖已有配置。

`doctor` 区分 `/etc/pf.conf` 源文件与内核中的实际规则。普通用户无法读取 `/dev/pf` 是系统权限结果，不代表生成器或解析器失败。

## 实验性状态清理

`kill` 默认返回 JSON 预览和请求字节，完全不访问 PF 写接口。真正调用 ioctl 必须同时提供 `--execute` 和 `--experimental-abi`，并由管理员运行已编译的二进制。

这条实验路径要求：

1. 在可恢复的实验机上审查生成规则、实际 root anchor 位置及已有规则。
2. 先应用并验证只针对实验端口的阻断策略。仅清理状态可能让连接重新通过，不能当作防火墙策略。
3. 本机 IP 必须属于指定接口；来源必须是单个具体 IP，不能是网段或 `any`。
4. 显式填写当前 `uname -r`，避免旧命令在系统升级后误执行。该参数只是实验确认，**不是 ABI 已验证的证明**。
5. 同时观察受管端口和对照端口的数据；ioctl 成功与流量被阻断分别记录。

源码采用 216 字节请求布局，并有编译期偏移断言；结构来源见 `SOURCES.md`。运行时兼容性尚未验证，当前不承诺所有 macOS 版本均能使用。

实验会分别匹配“远端到本地服务”及“本地服务到远端”的原始状态方向。状态接口过滤字段保持为空，以覆盖原先的 floating state；精确地址、协议和本地服务端口在两次请求中始终保留。两次 ioctl 不是一个原子事务，任一步失败都需要重新核验状态。

目前实验性撤权拒绝 IPv6 link-local 地址，因为它们还需要可靠的接口 scope 区分；完整 IPv6 兼容性仍是后续验收项。规则生成和日志解析本身支持 IPv6。

先在普通用户环境构建程序，再对必要的诊断/实验命令授权。不要用 `sudo cargo` 构建第三方依赖。

## PF 日志

离线：

```sh
python3 tools/dev.py run -- decode --pcap capture.pcap
```

读取已经正确配置的 pflog 接口时，运行已编译的 `pf-probe capture --interface pflog7 --port 18080 --seconds 10`。这通常需要管理员授权。该命令不创建接口、不修改 PF 规则、不保存包内容，标准输出为元数据 JSONL，标准错误输出为采集统计。

解析器拒绝普通 Ethernet pcap、未知 action，以及无法安全取出端口的非首片分片。截断或不支持的事件会被统计，不能冒充“没有访问”。本软件的 allow 事件只证明相应 PF 过滤裁决，不证明网页已响应或其他过滤层也放行。

## 双机验证工具

服务端在 Mac 上启动，`MAC_LAN_IP` 替换为这台 Mac 的真实地址：

```sh
python3 tools/traffic_lab.py server --bind MAC_LAN_IP --seconds 300
```

另一个获授权的局域网设备安装 Python 3 并运行同一脚本：

```sh
python3 tools/traffic_lab.py observe --host MAC_LAN_IP --seconds 120
```

观察器一次建立两条 TCP 连接，并只发一次请求启动 UDP 下行流。它每秒输出各通道接收数量；不会把网络计数直接称为防火墙结果。手动规则实验、日志和观察记录需要相互核对。

完整步骤与未通过的门槛见 `docs/P0-实验流程.md`。当前无法进行内网双机测试，自动测试只验证工具本身的回环通信。

## 文件组织

- `src/policy.rs`：策略校验与规则生成。
- `src/native.rs`、`native/pf_native.c`：精确状态清理请求及实验接口。
- `src/pflog.rs`、`src/capture.rs`：PFLOG 解码与有界实时采集。
- `src/main.rs`：命令行入口。
- `src-tauri/`：Tauri 2 桌面壳、IPC 命令与 SQLite 存储。
- `ui/`：桌面界面（React + Vite + Tailwind CSS + Radix UI）；`ui/src/bridge.ts` 是浏览器预览与 Tauri IPC 的切换层。
- `tests/`：CLI、合成日志与测试工具回环验证。
- `crates/port-guard-events/`：访问事件模型、聚合、扫描识别、保留与查询 SQL（纯 Rust，可单测）。
- `crates/port-guard-ipc/`：帧格式、协议类型与授权规则。
- `crates/port-guard-store/`：事件库的 SQLite 适配层（迁移、批量写入、查询、保留）。
- `crates/port-guard-service/`：特权后台服务（规则挂载、采集、本机 IPC）；`--dev` 可无特权运行。
- `tools/`：构建入口、桌面端入口、双机测试工具、只读管理员诊断脚本。
- `docs/`：需求规格、技术选型、界面设计及验收记录；访问日志、扫描识别与双平台常驻采集的落地设计见 [`docs/访问日志与扫描告警-实现方案.md`](docs/访问日志与扫描告警-实现方案.md)。

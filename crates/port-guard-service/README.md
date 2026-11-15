# port-guard-service

Port Guard 的特权后台服务：挂载规则、持续采集防火墙裁决、向桌面应用提供本机
IPC 接口。设计见 [`docs/访问日志与扫描告警-实现方案.md`](../../docs/访问日志与扫描告警-实现方案.md)。

## 运行

```sh
port-guard-service --check   # 打印本机能力后退出
port-guard-service --dev     # 普通用户权限、独立数据目录、不采集真实流量
port-guard-service           # 真实服务，需要 root / SYSTEM
```

`--dev` 不会挂载任何规则，也不会打开 pflog；`status` 会如实报告
"开发模式不采集真实流量"。它的用途是让界面和测试在真实 socket、真实协议上联调，
而不需要管理员权限。

## 模块

| 模块 | 职责 | 能否在没有特权的机器上测试 |
| --- | --- | --- |
| `handler` | 鉴权、参数校验、方法分发、审计 | 是 |
| `server` | 读帧、分发、写回、空闲超时 | 是（真实 socket） |
| `transport` | Unix socket / Named Pipe、对端凭据 | 是（macOS 真实内核凭据） |
| `pipeline` | 有界队列、聚合、扫描、批量写库 | 是 |
| `collector` | 采集器边界、健康、停止标志 | 是 |
| `service` | 服务上下文、平台 trait、策略校验 | 是 |
| `platform::macos` | PF anchor 挂载、pflog 采集 | 否（需管理员） |
| `platform::windows_spec` | WFP 过滤器与防火墙规则编译 | **是**（纯逻辑） |
| `platform::windows` | WFP 引擎调用 | 否（需 Windows 实机） |

把 Windows 的**规则编译**从 `cfg(windows)` 里拆出来是刻意的：真正容易错的是
"IPv4 白名单不该顺带放行 IPv6""每个端口都要在两个地址族各加一条 block"这类
逻辑，它们在 macOS 上就能测。

## 鉴权

端点（socket / pipe）对普通本机用户可连接，**授权在服务内部按传输层报告的凭据判断**：

| 调用方 | 查询 | 变更 |
| --- | --- | --- |
| root / SYSTEM / 管理员组 | 允许 | 允许 |
| 安装时记录的受信任用户 | 允许 | 允许 |
| 其它本机用户 | 允许 | 拒绝 `not_authorized` |
| 传输层拿不到凭据 | 拒绝 | 拒绝 |

拿不到凭据时一律拒绝，绝不退化成"假定管理员"。变更操作全部写审计。

## 三个必须保持的约定

1. **每个请求用连接自己的身份**。`ServiceContext` 里没有"当前对端"，对端随连接
   传入；用上下文里的占位身份会变成"每个请求都按空身份鉴权"。
2. **一个 `SharedState`**。服务上下文与采集管线共享同一个状态对象，否则采集器
   往一个计数器写、`status` 读另一个，永远显示为零。
3. **一次只服务一个连接**。请求处理串行化，消除"策略变更与查询之间的顺序"问题；
   代价是空闲连接必须有超时，否则崩溃的客户端会堵住后续所有请求。

## 测试

```sh
cargo test -p port-guard-service
cargo clippy -p port-guard-service --all-targets -- -D warnings
```

- 单元测试：鉴权矩阵、未知方法与版本、参数校验、诊断项、管线计数器与背压、
  macOS anchor 渲染与 PFLOG 归类、Windows 规则编译。
- `tests/socket.rs`：真实 Unix socket 上的端到端往返、内核报告的对端 uid、
  世界可写 socket 不等于管理员、超大帧被拒后服务存活、卡住的连接被驱逐。

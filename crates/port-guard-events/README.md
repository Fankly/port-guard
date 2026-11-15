# port-guard-events

访问事件模型、写入侧聚合、扫描识别、保留策略与查询 SQL。macOS（pflog）与
Windows（WFP / 防火墙日志）两个采集器共用，不包含任何平台 API，也不链接数据库驱动。

设计依据见 [`docs/访问日志与扫描告警-实现方案.md`](../../docs/访问日志与扫描告警-实现方案.md)。

## 为什么是独立 crate

采集层需要 root/SYSTEM，无法在普通开发机和 CI 上跑；但真正容易出错的是聚合键、
扫描阈值、保留边界和分页游标。把这些放进独立的纯 Rust crate，就能在没有特权
环境的机器上把逻辑测透。SQLite 只在测试里出现：`tests/sql.rs` 用真实 SQLite 执行
真实的 DDL 与语句，所以建表语句、冲突目标或分页谓词写错会在这里失败，而不是在
用户机器上的常驻服务里失败。

## 模块

| 模块 | 职责 |
| --- | --- |
| `model` | `AccessEvent`（单条裁决）、`EventRow`（聚合行），字段校验与文本枚举 |
| `aggregate` | 10 秒分桶、按 `(来源, 本机地址, 端口, 协议, 动作, 方向, 规则)` 合并，基数上限 |
| `scan` | 端口扫描、顺序扫描、拦截洪泛、混合探测的滑动窗口启发式 |
| `retention` | 7/14/30 天保留、数据库大小上限、最旧优先裁剪 |
| `query` | 过滤 + 键集分页查询构建、游标编解码、UPSERT 参数 |
| `schema` | 建表语句、PRAGMA、所有 SQL 常量 |

## 四个刻意的设计选择

1. **聚合键不含来源端口。** 端口扫描每次用不同的临时端口，把来源端口放进键会让
   行数随攻击速率增长。来源端口只保留一个样本值用于排查。

2. **基数溢出要留痕。** 每个桶最多 2048 个键，超出的来源折叠进 `_other` 并标记
   `truncated`，而不是静默丢弃。界面需要能说"这里发生了截断"。

3. **迟到的数据要计数。** 已经关闭的桶再收到事件时累加 `late_events`，由服务转成
   可见的采集缺口，不用"没有访问"掩盖丢失。

4. **扫描告警是启发式。** 告警里带着判定依据（窗口、端口数、拦截数），界面展示
   "为什么触发"，不断言"这是攻击"。阈值全部可配置。

## 示例

```rust
use port_guard_events::{Aggregator, Detector, ScanConfig};

let mut aggregator = Aggregator::default();
let mut detector = Detector::new(ScanConfig::default())?;

for event in events {
    aggregator.push(&event)?;              // 同步、无 I/O
    detector.observe(&event, now_ms)?;
}

for row in aggregator.flush_ready(now_ms) {
    // 交给服务批量 UPSERT；调用方拥有事务和重试
}

for alert in detector.evaluate(now_ms) {
    // alert.notify 为 true 时才弹通知，抑制期内的重复只更新记录
}
```

调用方显式传入 `now_ms`，所以时间相关行为在测试里是确定的。

## 测试

```sh
cargo test -p port-guard-events
cargo clippy -p port-guard-events --all-targets -- -D warnings
```

- `src/**/tests`：模型校验、聚合合并与溢出、扫描各类型与抑制/升级、保留边界、游标。
- `tests/sql.rs`：真实 SQLite 上执行 DDL、UPSERT、键集分页、保留删除、告警确认、缺口。
- `tests/throughput.rs`：20 万事件聚合、5 千来源连续评估、单来源 2000 端口扫描。
  这些是断言而不是基准，防止热路径出现数量级回退。

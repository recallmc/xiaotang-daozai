# 新连接蓝牙/外设时电量显示不准确（v0.6.75）

用户反馈：新连上蓝牙耳机（或 2.4G 接收器）时，岛上电量显示不对——要么半天不更新、要么显示上一个连过的旧值。

按「首次连接 → 电量读取 → 状态同步 → 缓存刷新」四条链路逐段排查后，定位到三处。

## 现象

- 耳机刚连上时，圆环一直是「正在读取」虚线；过一会儿才出数字，有时要等一分钟以上。
- 重新连回同一台设备时，短暂显示上一段连接的电量（例：之前 80%，断开重连后仍显示 80%）。
- 偶发：连上后没有立刻读取（等 60 秒周期），读数滞后。

## 目标行为

- 新设备连上后**立刻**发起一次读取；若这一次落空（Windows 的电量节点还没生成），
  应尽快重试，而不是等一分钟。
- 断开再连回时，不沿用上一段连接的电量读数（Windows 的缓存值尤其不可信）。
- 电量读数要有明确的「新鲜期」判断，过期读数不能当实时值显示。

## 排查链路与根因

### 1. 首次连接：新设备出现时不会立刻读取

`src/bt/windows.rs` 的 `PollSchedule::begin_read` 以前只有一个触发条件：

```rust
if !self.due(now) && targets == self.targets { return false; }   // due = 距上次读满 60 秒
```

这意味着：**只有「距上次读取满 60 秒」或「目标列表变了」才会重新读取**。
刚连上时第一次 `discover` 那一刻，Windows 的 GATT 服务/电量节点往往还没生成，第一次读落空；
之后目标不变、又没到 60 秒 —— 于是要**再等满 60 秒**才重试。这就是「首次连接电量半天不出来」。

### 2. 断开重连：上一段连接的 Windows 缓存读数被直接沿用

`src/bt/state.rs` 的 `State::discover` 在重连时：

```rust
entry.readings.retain(|r| r.value.source == BatterySource::Windows);   // 保留旧 Windows 读数
for r in &mut entry.readings { r.active = false; }
```

保留本身没错（同一段连接里缓存值可作兜底），但它没有区分「一次扫描抖动」与「真的断开过」。
只要 Windows 在重连后第一帧扫描里仍缓存着同样的值，就按旧值重新 `active`，显示出来的是**上一段连接**的电量。

### 3. 读数过期判定与刷新

`FRESH_FOR = 180s`、`stale_at()`、`devices()` 的 `(fresh, Gatt, observed)` 排序本身是对的：
新鲜优先，GATT 优于 Windows，再比时间。这里没有改。
问题出在「**刷新时机**」——见第 1 条：刷新被 60 秒周期卡住。

另有一处边界：预热窗口里第一次读取失败时，旧实现没有任何「尽快重试」的路径。

## 改动

| 文件 | 改动 |
| --- | --- |
| `src/bt/windows.rs` | `PollSchedule` 记录 `last_seen`（上一轮目标）与 `warmup`（预热截止时刻）。`begin_read` 三个触发条件：① 60 秒周期 ② 出现没见过的目标（首次连接/换 session）**立刻读** ③ 预热期（30 秒）内每 5 秒重试一次。 |
| `src/bt/state.rs` | `Entry` 记录 `disconnected_at`；重连时若断开 ≥10 秒，`readings.clear()`（含 Windows 旧缓存）重新读；<10 秒的扫描抖动仍保留 Windows 读数但 `active=false`，要等新 ingest 才生效。 |
| `src/bt/state_tests.rs` | 新增 `reconnect_after_a_real_gap_discards_the_old_windows_reading`。 |
| `src/bt/windows.rs` | 新增 `newly_connected_target_is_read_immediately`、`new_device_retries_within_a_warmup_window`；更新 `bluetooth_poll_interval_and_reconnect` 的新语义。 |

## 验证

- 单元测试：`cargo test --lib bt::` → **59 passed / 0 failed / 5 ignored**；
  `bluetooth_ui` 24 条、`state::tests` 9 条全过。
- 全量：`cargo test --lib` → 见提交说明。
- 实机（`cargo run`，正式版已退出）：常驻条正常，蓝牙设备未连接时没有电量环（符合当前状态）。
  实际连接/断开耳机的完整过程需要用户在设备上操作验证（见下）。
- 本机蓝牙实时来源测试 `bluetooth_live_sources`（ignored）跑通：`snapshot devices=0`（当前没有已连接设备）。

### 用户验证步骤

1. 连上一只蓝牙耳机（确保「无线设备」页开启、常驻条上有它的位置）。
2. 观察：岛上的电量环在 **1~5 秒内**从「正在读取」变成具体数字，不应再等一分钟。
3. 断开耳机、等 10 秒以上、重新连上：应重新读出当前电量，而不是上一段的旧值。
4. 看 `%APPDATA%\Daozai\diagnostics\` 是否有异常；如需，可在「无线设备」页看读数来源与时间。

## 未处理项

- **读数来源精度**：Windows 的 PnP 电量节点可能滞后或多节点取 min，这是系统侧行为，本次没有改动。
- **macOS/Linux**：本次改动只涉及 Windows 后端（`bt/windows.rs`、`bt/state.rs` 的 Windows 分支），
  其他平台行为不变。
- **HaloBattery 组件**（2.4G 接收器电量增强）未改动：它的 `generation` 已有重连失效逻辑。

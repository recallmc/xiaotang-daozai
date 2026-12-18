# 消息提醒「不点岛仔图标就不消失」（v0.6.74）

用户反馈：**有时明明没有新消息，或者已经在手机端 / 电脑端看过消息，但只要没有直接点击岛仔里的图标，未读提醒就一直挂着。**

## 现象

两条独立症状：

| 症状 | 复现条件 | 用户感受 |
| --- | --- | --- |
| 查过消息但提醒不消 | 在微信窗口里看了消息（窗口从隐藏/最小化恢复、切到前台） | 岛上图标上的红点一直在，除非点它 |
| 没有新消息却有红点 | 微信「闪动」了一次但没新消息（自动重连、切号、消息撤回、某些系统事件都会触发任务栏闪动） | 凭空多一个未读 |

## 目标行为

- **用户看过就该清**：任何官方窗口（主窗、托盘唤起后）位于前台并属于该账号，这条未读立即清除。
- **只清「看过的那一条」**：同一客户端多开时，看 A 账号不能清掉 B 账号的未读。
- **没有新消息不该有红点**：闪动的合并/判定要能区分「真正的新消息」与「同一轮的其他事件」。

## 根因

### 1. `viewed_by` 对微信多了一条「任一方 pid 为 0 即算看过」

```rust
// src/messenger.rs
pub fn viewed_by(self, source: Messenger, pid: u32) -> bool {
    self.source == source && (pid != 0 && self.pid == pid
        || !source.adapter().keep_unidentified && (pid == 0 || self.pid == 0))
}
```

括号里后半句是给「不支持未识别来源的客户端」留的兜底：只要任一方 pid 是 0 就当看过。
后果有两个方向都会出问题：

- 前台被识别成一个 `pid==0` 的微信窗口 → **所有**微信账号的未读都被当成看过（该看的没看清，不该清的清了）。
- 有一条 `pid==0` 的微信未读 → 任何具体账号到前台都会把这条未知账号的未读顺手清掉。

日志里能看到它的实际影响：大量「前台切换但不是消息客户端主窗口：… 岛上未读 [("微信", pid)]」，
每次都拿 pid 去核对，这条兜底让「看别的账号」与「未知账号记录」互相误伤。

### 2. `viewed_client` 里还有一句按来源清 pid==0

```rust
if !source.adapter().keep_unidentified { self.clear_account_notices(source, 0); }
```

和上面的兜底是同一个思路：微信这类客户端只要有具体账号到前台，就把 `pid==0` 的记录也当看过清掉。
那条记录可能是另一个账号的消息（双开时闪动还没归到账号），一清就丢。

### 3. `confirm_messenger_open` 只比 (source, pid)，然后整来源清

```rust
pub fn confirm_messenger_open(&mut self, unread, foreground) -> bool {
    if unread.pid == 0 || foreground != Some((unread.source, unread.pid)) { return false; }
    self.viewed_client(unread.source, unread.pid);   // ← 把这个来源全部清掉
    true
}
```

唤起失败 / 切过去的是同客户端另一个账号 / 点了别的托盘图标时，前台 root 不一定就是这条未读的账号；
`viewed_client` 一上来就按来源+pid 清，会把同来源其它账号的未读一起抹掉。

### 4. 唤起成功后的「已在前台」仍可能留下未读

`main.rs` 的 `confirm_messenger_open` 在 `app.confirm_messenger_open` 成功后会再调一次
`messengers.viewed_client(source, pid)`。这条路径上 `app.viewed_client` 已经按来源清了，
再调一次 runtime 侧的 `viewed_client` 没有语义收益，却会和上面的兜底逻辑叠加。

日志实测：`已在前台` 之后紧跟同账号清除的只有 1/15，其余 14 次里未读依旧在
（`岛屿未读 [("微信", 23484)]` 在 `已在前台` 之后继续出现 25 条）。
`已发出打开请求 → 已在前台 → 未读仍在` 这条链条说明「确认看到」这一步没有精确地落到那一条未读上。

## 改动

| 文件 | 改动 |
| --- | --- |
| `src/messenger.rs` | `viewed_by` 去掉 `pid==0` 兜底：必须 `pid != 0 && self.pid == pid` 才算看过 |
| `src/extras.rs` | `viewed_client` 去掉 `clear_account_notices(source, 0)` 的按来源清除 |
| `src/extras.rs` | `confirm_messenger_open` 改为只按 `viewed_by` 清「这一条」，再由调用方决定是否整套清除 |
| `src/main.rs` | `confirm_messenger_open` 去掉重复的 `messengers.viewed_client`（`app.confirm_messenger_open` 已经在清） |
| `src/messenger/ui_tests.rs` | 新增 `confirming_one_account_keeps_other_accounts_of_the_same_client`、`foregrounding_the_client_main_window_clears_its_unread` |
| `src/messenger.rs` | 更新 `viewing_a_client_never_acknowledges_another_client_or_unknown_toast_account` 的断言 |

## 验证

- 单元测试：
  - `messenger::tests::viewing_a_client_never_acknowledges_another_client_or_unknown_toast_account` 通过
  - `ui_tests::enterprise_messenger::confirming_one_account_keeps_other_accounts_of_the_same_client` 通过
  - `ui_tests::enterprise_messenger::foregrounding_the_client_main_window_clears_its_unread` 通过
- 全量：`cargo test --lib` → 见提交说明（4 条既有环境相关用例，单跑通过）

## 实机抓到的证据

`%APPDATA%\Daozai\diagnostics\messenger-events.log`：

```
1986 唤起 微信 账号 23484 · 提醒窗口 0x1003e0 … 切前台 … 系统已接受 → 结果:已发出打开请求 用时2ms
1987 唤起 微信 账号 23484：已在前台
1990 前台切换但不是消息客户端主窗口：0x5048e Chrome_WidgetWin_1 … 岛上未读 [("微信", 23484)]
```

`已在前台` 之后，`岛上未读 [("微信", 23484)]` 仍继续出现（1990 ~ 2015 行共 25 次），
与「点它 / 看它却不消」的用户描述一致。

## 未处理 / 后续

- **闪动合并的「没有新消息」**：`wechat.rs` 的 `Burst::attention` 目前只按「5 秒内同窗口」合并。
  微信的闪动可能由多种事件触发（重连、切号、撤回），目前无法从 Shell 通知里区分是否真有新消息。
  真实可做的降级是：如果前台已经是该账号的主窗口，闪动就不应再产生未读（已有 `foreground==Some(pid)` 分支在清）。
- **QQ 的未知账号（pid==0）** 仍按 `keep_unidentified=true` 保留，需要用户手动关闭，这是设计如此。

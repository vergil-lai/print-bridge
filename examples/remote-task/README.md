# Remote task examples

这里放的是 PrintBridge 远程任务轮询的服务端示例。它们模拟业务服务器，给 PrintBridge 提供同一个远程任务接口：

```text
GET  /print-task  拉取任务
POST /print-task  接收状态上报
```

默认监听地址：

```text
http://127.0.0.1:18080/print-task
```

默认 Bearer Token：

```text
dev-token
```

在 PrintBridge 设置页的远程任务配置里填写：

```text
任务接口 URL: http://127.0.0.1:18080/print-task
Bearer Token: dev-token
```

## 心跳联调 / Heartbeat walkthrough

三个示例都接受 `POST /print-task`（`dev-token`）和 `POST /heartbeat`（`monitor-token`）。两种凭证都只允许示例工位 `warehouse-01`，可用环境变量 `DEVICE_ID` 更改。使用 PHP 8.1+ 与 PDO SQLite，在两个终端分别启动。以下命令仅用于本机联调，凭证都是占位符。

All three examples authenticate the route before processing test headers. Both credentials are scoped to `DEVICE_ID` (default `warehouse-01`). Run these in separate terminals. Use PHP 8.1+ with PDO SQLite. Replace the demo credentials and use HTTPS outside local tests.

```sh
# A
PORT=18080 node examples/remote-task/node/remote-task-server.mjs
# B
php -S 127.0.0.1:18081 examples/remote-task/php/remote-task-server.php
```

在已运行的测试 Agent 上执行。开启轮询会真实下发示例任务，监控联调请保持关闭。

Run on a test Agent. Keep polling off to avoid sending real sample jobs.

```sh
print-bridge remote disable
print-bridge remote set-device-id warehouse-01
print-bridge remote set-url http://127.0.0.1:18080/print-task
print-bridge remote set-token dev-token
print-bridge heartbeat test --inherit
token_file=$(mktemp)
printf '%s' monitor-token > "$token_file"
print-bridge heartbeat test --url http://127.0.0.1:18081/heartbeat --token-file "$token_file"
php examples/remote-task/php/remote-task-server.php
print-bridge heartbeat set --url http://127.0.0.1:18081/heartbeat --token-file "$token_file" --enabled true
print-bridge heartbeat status
php examples/remote-task/php/remote-task-server.php
print-bridge heartbeat set --enabled false
rm "$token_file"
```

PHP 默认在系统临时目录的 `printbridge-demo.sqlite` 保存状态。可为服务和查询命令指定相同的 `HEARTBEAT_DB` 文件。新库在测试后仍显示 unknown，收到正式心跳后显示 online。停止超过 100 秒后再次查询显示 timeout。Node、Go 演示请求路由，PHP 演示事务、去重与清单合并。生产中按租户和设备隔离数据，为事件和已替换会话安排符合延迟窗口的保留策略。

PHP stores state in `printbridge-demo.sqlite` under the system temp directory. Set the same `HEARTBEAT_DB` path for both PHP commands to isolate runs. A fresh database remains unknown after tests. Check again after a real heartbeat for online and over 100 seconds after disabling for timeout. Node and Go demonstrate routing. PHP demonstrates transactional ordering and inventory merging. In production isolate tenants and devices and retain deduplication and retired-session records beyond the delivery window.

```sh
node --test examples/remote-task/heartbeat.test.mjs
```

[中文协议](../../docs/printbridge-technical.md#设备心跳) · [English contract](../../docs/printbridge-technical_en.md#device-heartbeat)

## Node

运行：

```bash
node examples/remote-task/node/remote-task-server.mjs
```

默认返回一个 PDF 单任务，打印文件来自 JSSDK examples assets：

```text
https://raw.githubusercontent.com/vergil-lai/print-bridge-jssdk/main/examples/assets/printbridge-a4-sample.pdf
```

需要修改端口、Token 或文件 URL 时，直接改示例代码里的常量。

## PHP

运行：

```bash
php -S 127.0.0.1:18080 examples/remote-task/php/remote-task-server.php
```

默认返回一个图片单任务，打印文件来自 JSSDK examples assets：

```text
https://raw.githubusercontent.com/vergil-lai/print-bridge-jssdk/main/examples/assets/printbridge-a4-sample.jpg
```

需要修改 Token、文件 URL 或格式时，直接改示例代码里的变量。

可在启动 PHP 前设置 `PRINT_PROFILE=product-label`。只有对应的 `DEVICE_ID` 上报该方案可用时才返回方案任务，否则返回 204。未设置时仍返回原示例任务。正式上报的 `profiles` 全量替换该设备的列表，空数组清空，缺少字段保留原列表。

## Go

运行：

```bash
go run examples/remote-task/go/remote-task-server.go
```

默认返回一个批量任务，包含 JSSDK examples assets 里的 PDF 和 JPG：

```text
https://raw.githubusercontent.com/vergil-lai/print-bridge-jssdk/main/examples/assets/printbridge-a4-sample.pdf
https://raw.githubusercontent.com/vergil-lai/print-bridge-jssdk/main/examples/assets/printbridge-a4-sample.jpg
```

需要修改端口、Token 或文件 URL 时，直接改示例代码里的常量。

## 连接测试

PrintBridge 保存远程配置或点击测试连接时，会发送带有下面请求头的测试请求：

```text
X-PrintBridge-Test: true
```

三个示例都会对测试 `GET` 和测试 `POST` 返回 `204 No Content`，不会发放真实任务，也不会写状态。

## 状态上报

PrintBridge 拉取任务后，会把远程状态通过 `POST /print-task` 上报回来。示例会把收到的 JSON 打印到终端。

当前会收到的状态主要是：

```text
accepted
success
failed
```

`success` 表示任务已提交到系统打印队列，不表示打印机已经真实出纸。

## 可选详细回调 / Optional tracking

启动示例后执行 `print-bridge monitor tracking --enabled true --report true`。旧 `event=status` 中的 success 只代表提交。新增 `event=job_status` 按 attempt_id 区分每次提交，按 event_id 去重，并以 seq 防止旧事件覆盖新状态。Node 示例演示进程内去重，生产环境需将去重记录和状态更新放在同一个数据库事务中。重复回调也应返回 2xx。不得在超时后自动重新发单。

Enable with `print-bridge monitor tracking --enabled true --report true`. Legacy success confirms submission. For `job_status`, deduplicate by event_id and apply only increasing seq per attempt_id. The Node sample uses memory. Persist both checks atomically in production and acknowledge duplicates with 2xx. Never reprint on timeout.

[中文字段与顺序](../../docs/printbridge-technical.md#打印追踪与设备状态) · [English callback and sequences](../../docs/printbridge-technical_en.md#job-tracking-and-device-status)

## 重复拉取

这些示例不会持久化任务状态；每次 `GET` 都会返回同一个固定任务。PrintBridge 会按 `job_id` 记录远程任务，已经处理过的 `job_id` 不会重复进入打印队列。

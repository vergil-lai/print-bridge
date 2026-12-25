# PrintBridge 技术说明

[English](./printbridge-technical_en.md)

## 技术栈

| 层级        | 技术                                                                                 |
| ----------- | ------------------------------------------------------------------------------------ |
| 框架        | [Tauri 2](https://v2.tauri.app/)                                                     |
| 前端        | [Vue 3](https://vuejs.org/) + [TypeScript](https://www.typescriptlang.org/)          |
| UI          | [shadcn-vue](https://www.shadcn-vue.com/) + [Tailwind CSS](https://tailwindcss.com/) |
| 构建        | [Vite](https://vite.dev/)                                                            |
| 后端        | Rust + [Axum](https://docs.rs/axum/latest/axum/) + [Tokio](https://tokio.rs/)        |
| 存储        | JSON配置文件 + [SQLite](https://www.sqlite.org/)                                     |
| Office 转换 | `native`: office2pdf / `system`: Windows：Microsoft Office → WPS Office → LibreOffice；macOS/Linux：LibreOffice     |
| 平台打印    | [PDFium](https://pdfium.googlesource.com/pdfium/) + GDI (Windows) / CUPS `lp` (macOS/Linux)   |

## 当前架构

PrintBridge 采用 Cargo workspace，将纯业务模型、运行时能力、功能命令和最终产品分开。Vue 前端属于完整桌面产品，因此放在 `apps/desktop`，不放进 Rust crate。

```text
PrintBridge/
├── Cargo.toml
├── crates/
│   ├── core/       # 纯模型与规则
│   ├── cli/        # 统一功能命令、Clap parser、本地 IPC client
│   └── runtime/    # Agent 状态、worker、平台适配器、WebSocket、本地 IPC server
├── apps/
│   ├── desktop/
│   │   ├── src/            # Vue 3 前端
│   │   └── src-tauri/      # Tauri 产品入口与薄 IPC adapter
│   └── server/             # Linux headless 产品、systemd、deb/rpm packaging
├── scripts/
└── docs/
```

### 依赖方向

```mermaid
flowchart TD
    core["crates/core<br/>配置、协议、任务、队列模型"]
    cli["crates/cli<br/>CommandService、Clap、IPC client"]
    runtime["crates/runtime<br/>Agent、worker、打印与转换适配器"]
    desktop["apps/desktop<br/>Vue + Tauri"]
    server["apps/server<br/>Linux headless"]

    cli --> core
    runtime --> cli
    runtime --> core
    desktop --> runtime
    desktop --> cli
    server --> runtime
    server --> cli
```

`crates/core` 不依赖 Tauri、Axum、Clap 或 SQLite。`apps/desktop` 和 `apps/server` 只负责产品入口、平台路径、生命周期组合和打包，不复制队列、配置或打印业务。

### crate 职责

| 模块 | 主要职责 | 不负责 |
| --- | --- | --- |
| `crates/core` | `AgentConfig`、WebSocket/远程协议、IP/Origin 校验、打印模型、队列模型、任务历史 DTO | 文件系统产品路径、SQLite、网络 listener、Tauri |
| `crates/cli` | 强类型 `Command` / `CommandResult`、`CommandService`、Clap parser、配置导入导出、本地 IPC client | 启动 Agent、执行打印 worker、Tauri UI |
| `crates/runtime` | `AgentState`、`RuntimeBuilder`、`AgentRuntime`、队列和远程 worker、SQLite stores、打印/Office/HTML 适配器、WebSocket 与本地 IPC server | GUI、systemd 安装脚本、产品参数分发 |
| `apps/desktop` | Vue 设置界面、Tauri commands、托盘、自启动、桌面打包 | REST API、业务规则、headless `serve` |
| `apps/server` | `serve` 入口、Linux 固定路径、依赖预检、signal/systemd readiness、deb/rpm | GUI、桌面托盘、用户级服务安装 |

### 统一功能命令

设置、打印机和纸张查询、日志、任务历史、配置导入导出、远程连接测试和测试打印都表示为 `crates/cli::Command`。GUI 和 Clap 不直接操作配置文件、SQLite 或打印后端，而是调用同一个 `CommandService`。

```mermaid
flowchart LR
    vue["Vue 设置界面"] --> tauri["Tauri 薄 adapter"]
    clap["print-bridge CLI"] --> service["CommandService"]
    tauri --> service
    service --> inprocess["GUI 在线 executor<br/>进程内 AgentState"]
    service --> online["CLI 在线 executor<br/>本地 IPC"]
    service --> offline["离线 executor<br/>本机配置和 stores"]
    inprocess --> agent["运行中的 AgentState"]
    online --> agent
    offline --> local["RuntimeBuilder 组装的本地状态"]
```

命令策略分为：

- `OnlineOnly`：必须由运行中的 Agent 执行，例如状态、内存日志、远程连接测试和测试打印。
- `OnlinePreferred`：优先调用运行中的 Agent；只有明确返回 `NotRunning` 时才允许离线执行。
- `OfflineAllowed`：可以直接在离线 executor 中执行，例如配置文件校验。

权限错误、IPC 协议错误和 runtime 错误不会被当成“Agent 未运行”，因此不会静默回退并产生两份状态。

### 本地 IPC

外部 CLI 管理运行中 Agent 时不经过 HTTP。Unix 使用 runtime 目录下的 `agent.sock`，权限固定为 `0660`；Windows 使用稳定命名管道。请求和响应使用带 `protocol_version`、`request_id` 的 JSON envelope，外层帧为 4-byte big-endian 长度，单帧最大 8 MiB。GUI 的 Tauri adapter 与 Agent 位于同一进程，直接调用同一个 `CommandService`，不启动子进程，也不解析 CLI stdout。

桌面默认 runtime 目录位于应用配置目录的 `run/`；Linux headless 使用 `/run/print-bridge/agent.sock`。IPC server 和 WebSocket、队列 worker、远程 worker 共用同一个取消信号，并由 `AgentHandle` 统一等待关闭和清理。

### Agent 生命周期

`RuntimeBuilder` 创建目录、读取 `config.json`、打开 `task_history.sqlite3` 和 `remote.sqlite3`，并注入当前平台的打印后端与 HTML renderer。`AgentRuntime::start()` 完成 WebSocket listener 和本地 IPC listener 的绑定，再启动队列与远程 worker，最后返回 `AgentHandle`。

关闭时，`AgentHandle::shutdown()` 停止接收新连接，取消后台 worker，等待已有任务退出，并删除 Unix socket。headless 在所有组件成功启动后才发送 systemd `READY=1`，停止前发送 `STOPPING=1`。

### 两个产品

两个产品的软件包不同，但都只交付名为 `print-bridge` 的可执行文件：

| 产品 | package | 无参数行为 | `serve` |
| --- | --- | --- | --- |
| Desktop | `print-bridge-desktop` | 启动 GUI | 明确拒绝 |
| Linux headless | `print-bridge-server` | 显示 CLI 帮助 | `print-bridge serve` 显式启动 Agent |

Linux desktop 与 headless 包双向声明冲突，不能同时安装，也不会自动替换另一产品。headless 安装时创建 `printbridge` 系统用户并自动启用 systemd system service。

### 网络边界

Axum router 只暴露 `GET /ws`。配置、打印机、纸张、日志、任务历史和测试打印均不提供 REST API。WebSocket 连接同时受客户端 IP 白名单和浏览器 Origin 白名单限制；打印任务、查询消息、ping/pong 和任务状态事件继续使用既有 WebSocket 协议。

## 产品边界

PrintBridge 是本机打印 Agent，不是打印机驱动，也不替代系统打印队列。

- 配置中的 `service.host` 保持为 `127.0.0.1` 兼容字段；当前服务实际绑定 `0.0.0.0:{port}`
- 浏览器侧主要通过 WebSocket `/ws` 下发任务
- 网络安全模型同时包含客户端 IP 白名单和 WebSocket Origin 白名单
- 同一打印机按入队顺序处理，不同打印机可并行。Agent 自动计算资源预算，无需配置打印机总数
- 启动时按每份转换 2 个逻辑 CPU、1 GiB 内存估算，只将可用内存的一半纳入预算。初始名额 N 取 CPU 和内存允许数量的较小值，向下取整，至少为 1。内存读数缺失时也保留 1 个名额。Linux 优先读取当前进程所在 cgroup 的限制，读取失败时回退到系统 cgroup
- 文件下载上限为 N + 1，其中转换前的下载最多占 N 个。系统提交上限为 2 × N，所有 PDF 合计最多占 2 × N − 1 个，给 RAW 留一个提交名额。这些上限启动后保持不变。RAW 在途上限等于提交上限，直接打印 PDF 的在途上限等于下载与提交上限之和
- HTML、图片和 Office 共用转换预算。开始转换前按当前可用内存重算，受 CPU 和总内存限制。预算下降时不中断任务。因内存不足而等待时，队首任务每秒复查，转换结束也会唤醒等待者
- 转换类在途任务按最近的转换预算额外预取一份。Office 转换始终串行，最多再预取一份。等待转换不占用下载或提交名额
- 等待和已派发任务共享启动时可用内存的 1/8，最多 1 GiB，无法取得有效内存读数时使用 128 MiB。按任务结构、标识和输入字符串（包括 Base64、内联 HTML 和 PDF data URL）的字节数估算。此预算不限制整个进程的实际内存
- 超出预算时 WebSocket 返回 `QUEUE_FULL`，本次请求整批拒绝，可保留 ID 稍后重试。超大批次请拆分，单份内联数据过大时请改用文件 URL。远程轮询会回滚未接收任务的去重记录，需要远端再次下发这些任务
- `get_print_queue` 返回等待派发及已派发但尚未结束的任务摘要，按 `job_id` 匹配。提交到系统、失败或提交结果不确定后移出
- `submitted` / `success` 表示已提交到系统打印队列，不表示打印机已经真实出纸
- Windows 使用随包的 PDFium 和系统 GDI
- macOS 和 Linux 使用系统 CUPS 命令行工具

## 支持范围

当前版本适合以下文件类型：

- PDF
- PNG/JPEG 图片，任务格式可传 `image`，本地服务会按文件内容识别
- DOCX、XLSX、PPTX 文件按任务选择转换器，生成临时 PDF 后再提交打印。
- 原始打印指令（Raw Commands），任务格式传 `raw`，内容使用 `data_base64`

### Office 转换

Office 文件会先按 OOXML 容器内容确认格式，再复制到任务专属的临时目录并补上正确扩展名。

**0.3.x 兼容性变更** — `docx`、`xlsx` 和 `pptx` 默认使用 `renderer: "native"`。内置的 `office2pdf` 复用 HTML 的中文字体，无需安装 Office。复杂排版可能有差异。检测到 Excel 公式缺少缓存结果或转换器报告内容遗漏时，任务会在送印前失败。依赖公式重算或原有排版时，请为该任务指定 `renderer: "system"`。两种模式之间不会自动切换。

`native` 模式关闭 Typst 默认字体，注册 Noto Sans SC 常规体、粗体及 Noto Serif SC 常规体，使用 Noto Sans SC 兜底。原生模式只检查公式缓存是否存在，不会重算或验证缓存是否最新。显式缓存的空字符串合法。字体替换和局部排版降级会记录警告。

`system` 模式下，macOS/Linux 使用带隔离用户配置的 LibreOffice headless 进程转换，并把宏安全级别设为最高且不配置可信路径。Windows 先通过 Microsoft Word/Excel/PowerPoint COM 转换，再尝试 WPS Writer/Spreadsheets/Presentation COM，最后尝试 LibreOffice；只在可执行文件或 COM 不可用、不能确认新建进程归任务所有，或必要的自动化安全控制不可用时回退。文档打开、密码、转换、超时和无效 PDF 等任务失败不会回退。

Windows COM 转换会关闭宏自动化和外部链接交互，并只关闭通过 PID、启动时间和进程名确认由本任务新建的实例，不复用或关闭用户已有进程。WPS 若不能证明独立实例所有权，会被视为不可用；单组件模式持续复用已有进程时，可以尝试多组件安装模式。成功任务日志会记录实际使用的转换器。

发布 Windows WPS 能力前，应在真实 Windows 环境分别验证 DOCX、XLSX、PPTX：转换成功、无可见窗口、宏不执行，并且用户已打开的 WPS 会话不受影响。

Agent 等待转换的时限为 120 秒。原生任务串行复用独立的转换子进程和内存字体。超时后 Agent 会终止并回收子进程，下次转换时重新启动。转换后会校验输出文件存在、非空且以 `%PDF-` 开头，随后清理临时文件。Windows 超时时会按进程 PID、启动时间和进程名确认归属后，只终止本任务启动的 Office 实例；不会关闭用户已有的 Office 会话。

raw 模式可以承载调用方已经生成好的 ESC/POS、TSPL、TSPL2、ZPL、EPL、PCL、PostScript 等设备指令。PrintBridge 只负责把 bytes 原样提交到系统打印队列，不解析这些指令，也不生成标签、小票或 RFID 指令。

原始打印指令任务不支持 `file_url`、`paper`、`copies`。如果业务需要多份 raw 输出，应由业务系统生成多份 raw 指令或发送多个 job。

HTML 模式支持 `html` 和 `raw-html`：前者由本机 Agent 下载 URL 页面并渲染，后者由本机 Agent 渲染调用方直接提供的 HTML 文本。两者都会先转换为临时 PDF，再进入普通 PDF 打印链路。

## 开发

安装依赖：

```bash
pnpm install --frozen-lockfile
```

启动桌面开发模式：

```bash
pnpm --dir apps/desktop tauri dev
```

Tauri 会同时启动 Vite 开发服务：

```text
http://localhost:1420/
```

本地服务默认监听：

```text
0.0.0.0:17890
```

同机 Web 页面通常连接 `127.0.0.1`。局域网内其他设备如果需要连接这台电脑上的 PrintBridge 服务，可以使用这台电脑的局域网 IP，例如 `192.168.1.23`。

## 使用前配置

首次运行后，需要在 PrintBridge 设置界面完成：

1. 选择默认打印机
2. 选择或填写默认纸张
3. 把业务系统的 Origin 加入白名单，例如 `https://example.com`
4. 如果需要远程任务轮询，在“远程”选项卡填写任务 URL 并打开开关

Origin 必须精确匹配浏览器 WebSocket 握手中携带的 `Origin`，包括协议、域名和端口。示例：

```text
http://localhost:5173
https://example.com
```

白名单只校验发起连接的网页来源，不校验被打印文件 URL 的域名。

## CLI 运维入口

PrintBridge 提供 `print-bridge` CLI，用于在不打开 GUI 的情况下查看和修改功能状态。desktop 和 headless 共用 `crates/cli` 中的 Clap parser。允许离线的命令可以在 Agent 未运行时执行；`status`、内存日志、连接测试和测试打印等 `OnlineOnly` 命令要求 Agent 已运行。

```bash
print-bridge printer
print-bridge printer "Printer Name"
print-bridge printer set-default "Printer Name"

print-bridge paper
print-bridge paper set 60 40

print-bridge service
print-bridge service set-port 17521

print-bridge origin
print-bridge origin add "https://example.com"
print-bridge origin delete "https://example.com"
print-bridge ip
print-bridge ip add "192.168.1.0/24"
print-bridge ip delete "192.168.1.0/24"

print-bridge remote
print-bridge remote enable
print-bridge remote disable
print-bridge remote set-url "https://example.com/print-task"
print-bridge remote set-token "token"
print-bridge remote set-device-id "factory-pi-01"
print-bridge remote set-device-name "packing-station-01"
print-bridge remote set-interval 10
print-bridge remote set-max-retries 10
print-bridge remote generate-device-id

print-bridge task
print-bridge task "JOB-001"
print-bridge task clear
print-bridge status
print-bridge logs
print-bridge test-remote
print-bridge test-print
print-bridge doctor
print-bridge doctor --json

print-bridge config export ./printbridge-config.json --only service-port --only allowed-ips
print-bridge config import ./printbridge-config.json --preview
print-bridge config validate

# 仅 Desktop 产品支持
print-bridge autostart enable
print-bridge app language zh-CN

# 仅 Linux headless 产品提供
print-bridge serve
```

CLI 与 GUI 共用强类型 `CommandService`；GUI 在进程内执行命令，外部 CLI 通过本地 IPC 调用运行中的 Agent。`serve` 只存在于 Linux headless 产品。

`doctor` 只检查本地配置、目录权限、Agent/IPC、端口、打印机、浏览器、Office 转换器、远程配置完整性以及 Headless systemd 环境；不会启动 Office、连接远程任务服务器、提交打印或修改配置。仅 `system` 模式依赖这些转换器，检查拆分为 `office.docx`、`office.xlsx`、`office.pptx`，显示候选顺序和首个被动探测到的转换器；真正的 COM 激活、进程所有权和转换能力在任务运行时验证。有 FAIL 时退出码为 1，只有 WARN 时仍为 0。其他稳定退出码为：参数错误 2、Agent 未运行 3、权限错误 4、冲突 5。

## Headless Linux 部署

`print-bridge serve` 只存在于 `print-bridge-server`。deb/rpm 安装时创建 `printbridge` 系统用户并启用 `print-bridge.service`；桌面包不接受 `serve`。GUI 与 headless 软件包双向冲突，升级保留数据，purge 才删除 `/etc/print-bridge` 和 `/var/lib/print-bridge`。

服务使用 `Type=notify`，配置、状态和 runtime 目录分别为 `/etc/print-bridge`、`/var/lib/print-bridge`、`/run/print-bridge`。使用 `systemctl status print-bridge`、`journalctl -u print-bridge` 或 `print-bridge status` 排障。

## 配置导出与导入

设置界面支持把部分配置导出为加密 JSON 文件，也可以从加密 JSON 文件导入配置。导出文件默认名为：

```text
printbridge-config.json
```

导出时可以勾选以下配置项，默认全部选中：

- 本地端口
- Origin 白名单列表
- IP 白名单列表
- 设备心跳配置及单独可选的心跳 Token
- 远程任务开关
- 远程任务 URL
- 远程任务 Authorization Token
- 轮询时间
- 上报重试次数

CLI 默认导出全部字段，也可以重复使用 `--only` 选择 `service-port`、`allowed-origins`、`allowed-ips`、`remote-enabled`、`remote-url`、`remote-token`、`remote-interval` 和 `remote-max-retries`。密码交互时隐藏输入；自动化使用 `--password-file`，不提供会把密码暴露到进程列表的 `--password`。导入总是先生成差异预览，并只覆盖文件实际包含的字段；非交互导入需要 `--password-file --yes`。

导出时需要填写密码，密码可以留空；留空时仍然会按同一套加密流程生成文件。如果勾选了 Authorization Token 且密码为空，界面会要求二次确认。

导入时需要选择配置文件并输入导出时使用的密码。导入会先展示预览，确认后只覆盖文件中包含的配置项；文件中没有包含的配置会保留现有值。

`--only heartbeat` 选择心跳设置，另加 `--only heartbeat-token` 才包含心跳凭证。导入保留本机身份。目标 URL 改变时清除原凭证，除非同时提供新凭证。任务 URL 不变时，缺失、null 或空白任务 Token 保留原值。独立心跳 URL 不变时，缺失保留，显式 null 或空白清除。

加密文件是普通 JSON 外壳，内部配置 payload 使用 Argon2id v1.3 和 AES-256-GCM 加密：

```json
{
  "format": "printbridge-config-encrypted",
  "version": 1,
  "crypto": {
    "kdf": "argon2id13",
    "memory_kib": 19456,
    "iterations": 2,
    "parallelism": 1,
    "cipher": "aes-256-gcm",
    "tag_bytes": 16,
    "salt": "<base64>",
    "nonce": "<base64>"
  },
  "payload": "<base64(ciphertext || tag)>"
}
```

解密后的 payload 格式为：

```json
{
  "format": "printbridge-config",
  "version": 1,
  "config": {
    "service": {
      "port": 17890
    }
  }
}
```

ERP 或其他系统如果需要生成可导入配置，可以参考 `examples/config-transfer/` 下的 PHP、Go 和 Node 实现。桌面端项目目录提供统一验证命令：

```bash
pnpm --dir apps/desktop verify:config-transfer-examples
```

## 本地管理与 WebSocket

网络 router 只暴露 `GET /ws`。桌面设置、配置导入导出、日志、任务历史和测试打印统一通过 `CommandService` 执行；GUI 使用进程内 Tauri adapter，外部 CLI 使用本地 IPC，不提供 REST API。运行状态使用 `print-bridge status`、systemd notify 或 WebSocket ping/pong 检查。

配置示例：

```json
{
  "service": {
    "host": "127.0.0.1",
    "port": 17890
  },
  "security": {
    "allowed_origins": []
  },
  "printing": {
    "default_printer": null,
    "default_paper": null,
    "default_copies": 1
  },
  "limits": {
    "max_file_size_mb": 20,
    "max_batch_jobs": 20,
    "max_copies": 100,
    "download_timeout_seconds": 30
  },
  "app": {
    "autostart": false
  },
  "remote": {
    "enabled": false,
    "endpoint_url": null,
    "bearer_token": null,
    "device_id": null,
    "device_name": null,
    "poll_interval_seconds": 10,
    "max_report_retries": 10,
    "history_retention_days": 3
  }
}
```

`service.host` 是兼容字段，保存时保持为 `127.0.0.1`；当前本地服务实际固定监听所有网卡。

## WebSocket API

连接地址：

```text
ws://127.0.0.1:17890/ws
```

浏览器连接时，本地服务会在握手阶段校验 `Origin`。如果不在白名单中，连接会被拒绝。

### 心跳

请求：

```json
{
  "type": "ping",
  "time": 1780000000000
}
```

响应：

```json
{
  "type": "pong",
  "time": 1780000000000,
  "agent_status": "ready",
  "agent_version": "0.3.0"
}
```

`agent_version` 是运行中的 Agent 版本，旧版响应可能省略此字段。

### 单个打印任务

```json
{
  "type": "print",
  "request_id": "REQ-001",
  "job_id": "JOB-001",
  "format": "pdf",
  "printer_name": "Office Printer",
  "file_url": "https://example.com/label.pdf",
  "copies": 1,
  "paper": {
    "width_mm": 60,
    "height_mm": 40
  }
}
```

`printer_name` 可以省略。省略时使用设置里的默认打印机。`paper` 可以省略。省略时使用设置里的默认纸张。

Office 任务：

```json
{
  "type": "print",
  "request_id": "REQ-OFFICE-001",
  "job_id": "JOB-OFFICE-001",
  "format": "docx",
  "renderer": "system",
  "file_url": "https://example.com/report.docx",
  "copies": 1,
  "paper": {
    "width_mm": 210,
    "height_mm": 297
  }
}
```

Office 任务使用 HTTP(S) `file_url`，可省略 `renderer` 使用默认的 `native`，或像上例一样指定 `system`。不支持 data URL 和 `wait_ms`。转换失败或超时后，任务状态为 `failed`。

HTML URL 任务：

```json
{
  "type": "print",
  "request_id": "REQ-HTML-001",
  "job_id": "JOB-HTML-001",
  "format": "html",
  "file_url": "https://example.com/invoice/1",
  "renderer": "browser",
  "wait_ms": 1000,
  "copies": 1,
  "paper": {
    "width_mm": 210,
    "height_mm": 297
  }
}
```

内联 HTML 任务：

```json
{
  "type": "print",
  "request_id": "REQ-RAW-HTML-001",
  "job_id": "JOB-RAW-HTML-001",
  "format": "raw-html",
  "html": "<main><h1>出库单</h1></main>",
  "copies": 1,
  "paper": {
    "width_mm": 210,
    "height_mm": 297
  }
}
```

`html` 必须提供 HTTP(S) `file_url`，不接受内联 `html`。`raw-html` 必须提供非空 `html`，不接受 `file_url`。两者均支持 `copies` 和 `paper`，不接受 `data_base64`。

**0.3.x 兼容性变更** — `html`（网页地址）和 `raw-html`（内联源码）均默认使用 `renderer: "native"`。依赖 JavaScript、外部资源或 Chromium 排版的任务请显式指定 `renderer: "browser"`。PDF、图片和 `raw` 不接受 `renderer`。

`native` 使用内置 turbo-html2pdf 引擎，不回退到浏览器。对于 `html`，Agent 按下载大小和超时限制获取 UTF-8 文档。请使用静态 HTML、内联 CSS、PNG/JPEG/SVG 的 data URL 或内联 SVG 图形。脚本和外部资源不受支持。CSS 和分页效果可能与 Chromium 不同。按任务纸张尺寸输出，页边距为零，优先于文档的 `@page`。标签需要贴边时请设置 `body { margin: 0 }`。

原生引擎按打印环境处理 `@media` 和 `<style media>` 中的 `print`、`screen`、`all`。含复杂媒体条件、SVG 文字或 SVG 内嵌 SVG 图片的模板请指定 `renderer: "browser"`，否则任务会在送印前失败。也可以把 SVG 文字转成路径。

原生引擎在解码前检查像素数，单图最多 1,600 万像素，每个任务累计最多 3,200 万像素。SVG 按栅格化尺寸计算。同一任务中重复使用相同的内联 SVG 或相同的图片 data URL 只计一次。

内置 Noto Sans SC 常规、粗体和 Noto Serif SC 常规。微软雅黑、黑体、苹方及 sans-serif 映射到 Noto Sans SC，宋体和 serif 映射到 Noto Serif SC。

JSSDK 对应字段为 `fileUrl`、`renderer` 和 `waitMs`。两种格式均接受 0 到 30000 毫秒的 `wait_ms`。`browser` 在页面加载后等待，默认 1000 毫秒。`native` 忽略该值。

### HTML 渲染前置条件与超时边界

两种引擎均检查网页地址和每次重定向。默认只允许公网地址。使用 `http://127.0.0.1:6688/label` 等受支持的本机回环地址时，协议、主机和端口必须与已获准连接的 WebSocket Origin 完全一致。浏览器加载页面资源时也会经过过滤代理。

| 平台 | 浏览器渲染器 |
| --- | --- |
| Windows | Edge → Chrome → Chromium |
| macOS | Chrome → Chromium |
| Linux | Chrome → Chromium |

桌面端与 Linux headless 服务均可在无浏览器环境启动。只有 `renderer: "browser"` 任务需要安装 Chromium 系浏览器，缺少浏览器时会返回 `RendererUnavailable`。

代理会安全拦截没有 `Referer` 或 `Origin` 的被拒资源；但这类请求无法可靠关联到当前 HTML 页面，任务历史未必记录 `BlockedResource`，生成的 PDF 也可能缺少该资源。

浏览器渲染使用统一的超时时间。超时后，Agent 不再启动后续浏览器操作。已开始的同步调用会在自身的等待时限内返回，随后清理资源，浏览器进程可能不会立即退出。

raw 任务：

```json
{
  "type": "print",
  "request_id": "REQ-RAW-001",
  "job_id": "JOB-RAW-001",
  "format": "raw",
  "printer_name": "TSC TE244",
  "data_base64": "XlhB..."
}
```

raw 任务不支持 `file_url`、`paper`、`copies`。TSPL/TSPL2 这类标签指令中的纸张、间隙、份数、文字、条码、RFID 等参数需要由业务系统写入 raw 指令内容。

### 批量打印任务

```json
{
  "type": "print_batch",
  "request_id": "REQ-002",
  "batch_id": "BATCH-001",
  "jobs": [
    {
      "job_id": "A-001",
      "format": "image",
      "file_url": "https://example.com/a.png",
      "copies": 1
    },
    {
      "job_id": "B-001",
      "format": "raw",
      "printer_name": "TSC TE244",
      "data_base64": "XlhB..."
    }
  ]
}
```

一个批次可以混合 PDF、image、Office 和 raw。批量和单个任务共用调度规则。未指定打印机时，以派发时的默认打印机为准。同一打印机的任务依次处理到提交或失败，不同打印机的任务可能按不同顺序完成。请用 `job_id` 匹配状态事件。

### 任务状态

任务被接收后，本地服务会返回或推送 `job_status`：

```json
{
  "type": "job_status",
  "request_id": "REQ-001",
  "job_id": "JOB-001",
  "status": "queued",
  "message": "queued"
}
```

状态值包括：

```text
queued
downloading
printing
submitted
completed
failed
unknown
cancelled
```

## 设备心跳

在桌面「远程 → 设备心跳」中开启。升级后默认关闭。启用或测试前确认接收方有权获取工位身份、设备名和队列名，这些名称可能含内部信息。Agent 只向指定的 HTTP(S) 地址发起 POST，生产环境请使用 HTTPS。没有新增监听端口、官方服务或打印指令通道。

下面是仅监控的配置片段。要同时拉取任务，请为 `remote` 设置任务 URL、可选 Token 和 `enabled: true`。两个开关互相独立，关闭心跳不会改变任务 GET、status、job_status 或 WebSocket ping/pong。关闭任务后可以继续用已保存的任务地址发送心跳。

```json
{
  "remote": {
    "enabled": false,
    "endpoint_url": null,
    "bearer_token": null,
    "device_id": "warehouse-01",
    "device_name": "packing-station-01",
    "heartbeat": {
      "enabled": true,
      "endpoint_url": "https://monitor.example.net/heartbeat",
      "bearer_token": "token-c",
      "interval_seconds": 30,
      "include_printers": true,
      "include_virtual_printers": false
    }
  }
}
```

| 心跳地址 | 认证选择 |
| --- | --- |
| 缺失、null、空串或纯空白 | 使用完整的任务 URL（保留查询参数）和任务 Token，忽略心跳 Token 残值 |
| 同域独立路径，例如 `https://erp.example.com/print/heartbeat` | 只用心跳 Token。显式输入和任务完全相同的 URL 也适用 |
| 不同服务，例如 `https://monitor.example.net/heartbeat` | 只用心跳 Token。无 Token 时完全省略 Authorization |

默认勾选「使用远程任务接口」。取消后必须填写完整地址。更换地址会清除旧凭证，切回继承会撤销独立 Token。任务或独立 Token 留空均不发送认证头。继承时缺少任务 URL 可改填独立地址，无需启用轮询。首次保存启用设置时，空白 ID 自动生成 UUID。自定义 ID 保留，配置迁移不覆盖本机身份。手工配置缺少 ID 时，心跳暂停，可用 `doctor` 检查。

### Headless 操作

前四条命令用于配置和检查监控。后四条按需选用。重试只恢复已暂停的心跳，启用状态下切回继承需要已保存的任务 URL。

```sh
print-bridge remote set-device-id warehouse-01
print-bridge heartbeat test --url https://monitor.example.net/heartbeat --token-file ./monitor.token
print-bridge heartbeat set --enabled true --interval 30 --printers true --virtual-printers false --url https://monitor.example.net/heartbeat --token-file ./monitor.token
print-bridge heartbeat status

print-bridge heartbeat retry
print-bridge heartbeat set --clear-token
print-bridge heartbeat set --inherit
print-bridge heartbeat set --enabled false
```

`set` 一次保存所有传入字段。`--url` 未同时给出 `--token-file` 时清除独立凭证。请限制凭证文件和本机配置的读取权限。`test` 也可接受这些临时参数，只发一次带 `X-PrintBridge-Test: true` 的 POST，使用独立测试会话和序号 0，缺少设备 ID 时使用临时 UUID。不会保存、启用或覆盖最近成功时间。需要服务端预先授权 ID 时先设置本机 ID。原 `test-remote` 仍测试任务 GET 和 POST。

### 请求和清单语义

请求使用 `Content-Type: application/json`、`X-PrintBridge-Device-Id`、可选的 `X-PrintBridge-Device-Name`（UTF-8 字节）及可选的 `Authorization: Bearer …`。JSON 中的可选设备名保留 Unicode。共享入口按 `event` 分流。接收方忽略未知字段。以下是本地测试服务捕获的完整请求体。模拟队列 Label 报告缺纸，Slow 查询超时，两台都没有直连证据。

```json
{
  "device_id": "01a29820-0243-7783-9679-a7375a9269fe",
  "device_name": "仓库打印工作站",
  "event": "heartbeat",
  "event_id": "01a29820-0255-79a3-8ea2-1c9c205a6aed",
  "interval_seconds": 10,
  "occurred_at": "2026-12-21T10:22:45.820602Z",
  "printers": [
    {
      "device": {
        "observed_at": null,
        "reachability": "unknown",
        "reasons": [],
        "source": null,
        "stale": false,
        "state": "unknown"
      },
      "is_default": true,
      "is_virtual": null,
      "name": "Label",
      "printer_id": "6afcddc4-2b8f-c310-3ada-1af84cd112ad",
      "queue": {
        "accepting_jobs": true,
        "observed_at": "2026-12-21T10:22:44.319759Z",
        "queued_jobs": null,
        "reasons": [
          "paper_out"
        ],
        "source": "cups",
        "stale": false,
        "state": "unknown"
      }
    },
    {
      "device": {
        "observed_at": null,
        "reachability": "unknown",
        "reasons": [],
        "source": null,
        "stale": false,
        "state": "unknown"
      },
      "is_default": false,
      "is_virtual": null,
      "name": "Slow",
      "printer_id": "056d10c7-1b62-07b2-d6ed-4f83f32e2b45",
      "queue": {
        "accepting_jobs": null,
        "observed_at": null,
        "queued_jobs": null,
        "reasons": [],
        "source": null,
        "stale": false,
        "state": "unknown"
      }
    }
  ],
  "printers_included": true,
  "schema_version": 1,
  "seq": 1,
  "session_id": "01a29820-0255-79a3-8ea2-1c81fe239fcd",
  "snapshot_complete": true
}
```

- 省略整个心跳配置或单个字段时，默认关闭、地址和 Token 为 null、周期 30 秒（允许 10–3600）、含清单、过滤已识别的虚拟打印机。关闭清单时只发送 `printers_included: false`，省略 `printers` 和 `snapshot_complete`，服务端保留旧清单。
- 新生成的设备、事件、会话和打印尝试 ID 使用 UUIDv7。已有 UUIDv4 和自定义设备 ID 保持不变。匿名工位自动补齐 ID 后，各任务地址沿用各自的匿名去重记录和待发回执。例如从 A 切到 B 后首次启用心跳，再切回 A，仍能发出 A 的旧回执。手动更换设备 ID 后，任务历史按新身份隔离。
- 并发保存发生冲突时，请重新读取配置再编辑。手工写入的无效心跳地址或周期不影响关闭通道和保存无关设置。重新启用、修改或测试心跳前须修正配置。
- 心跳的 `printer_id` 取设备 ID、零字节和本机队列名的 SHA-256 前 16 字节，以 UUID 格式表示。Windows 名称转小写。相同 ID 下同名重装沿用，改名或更换 ID 产生新标识。详细任务事件仍用原队列名。禁止按名称或 IP 跨工位合并。
- `queue` 表示系统队列，未知长度或接单能力为 null。`device` 只用已绑定的 IPP / SNMP 证据。可达性为 reachable、unreachable 或 unknown，状态为 idle、processing、stopped 或 unknown。缺纸可以是 reachable + stopped + paper_out。枚举成功不能证明设备在线。原因可同时包含 paper_jam、door_open、offline、paused、toner_low 等。按各来源的 UTC `observed_at` 和 `stale` 判断新鲜度。
- 轻量枚举和状态查询各限 1.5 秒，最多 512 条。系统队列查询使用最多 4 个并行的短时子进程，到期或取消时终止未完成的查询。单台查询超时保留队列，未知字段为 null 或 unknown。只有成功完整枚举才允许 `snapshot_complete: true`，包括完整空数组。失败、旧缓存、截断只合并出现的条目，过期缓存保留原时间。连续两次完整清单缺失才标记不在清单，不推断关机。

### 服务端处理

打印机样本按收到该样本时的周期计算有效期。后续仅上报 Agent 的心跳即使延长周期，也不能让过期样本恢复有效。

1. 先验证入口凭证，限制可用的 device_id 并核对请求头。测试请求验证后返回 204，不更新时间或分发任务。正式快照按 event_id 去重，同一 session_id 只接受更大的 seq。新会话允许重置，记录被替换会话并拒绝迟到包。多台机器共用 ID 会互相覆盖。不要依赖客户端时间排序。
2. 初始 unknown。用服务端收到有效新事件的时间更新 last_seen_at。超过 `3 × clamp(interval_seconds, 10, 3600) + 10` 秒（默认 100 秒）标记 Agent 心跳超时。可能是休眠、网络、认证或退出。保留历史并标过期，新包恢复在线。独立评估每个打印机来源，不能据此标记所有设备离线、确认任务完成或自动重打。
3. 任意 2xx 表示接收，建议 204。响应体一律丢弃。HTTP 总超时 5 秒，网络错误和 5xx 按 2、4、8 倍周期退避，最长一小时。429 遵守有界 Retry-After。3xx 不跟随，401、403、404 等只暂停心跳，修正配置或主动重试。每次只发送新快照，无积压重放或凭证回退。

[两个本地端口与 PHP SQLite 在线判定示例](../examples/remote-task/README.md)

## 远程任务轮询

远程任务轮询适合业务服务器统一维护打印任务，而 PrintBridge 只负责在用户本机按配置拉取并打印的场景。

开启后，PrintBridge 会使用同一个 `remote.endpoint_url` 执行两种请求：

```text
GET  {endpoint_url}  拉取任务
POST {endpoint_url}  上报任务状态
```

如果配置了 `bearer_token`，请求会携带：

```text
Authorization: Bearer <bearer_token>
```

如果配置了设备标识，也会携带对应请求头：

```text
X-PrintBridge-Device-Id: <device_id>
X-PrintBridge-Device-Name: <device_name>
```

`device_name` 可选。启用任一通道并保存时会补齐缺失的 `device_id`。旧任务请求只发送已有身份字段。

### 拉取任务

`GET` 响应可以为空、`null`、单个任务对象，或任务对象数组。单个任务格式：

```json
{
  "type": "print",
  "request_id": "REQ-001",
  "job_id": "JOB-001",
  "format": "pdf",
  "file_url": "https://example.com/label.pdf",
  "copies": 1
}
```

raw 任务格式：

```json
{
  "type": "print",
  "request_id": "REQ-RAW-001",
  "job_id": "JOB-RAW-001",
  "format": "raw",
  "printer_name": "TSC TE244",
  "data_base64": "XlhB..."
}
```

批量任务格式：

```json
{
  "type": "print_batch",
  "request_id": "REQ-002",
  "batch_id": "BATCH-001",
  "jobs": [
    {
      "job_id": "A-001",
      "format": "image",
      "file_url": "https://example.com/a.png",
      "copies": 1
    },
    {
      "job_id": "B-001",
      "format": "image",
      "file_url": "https://example.com/b.jpg",
      "copies": 2
    }
  ]
}
```

远程任务使用和 WebSocket 相同的打印字段。Agent 按 API 地址、Agent 标识和 `job_id` 去重。不同服务可以使用相同的任务号。升级前无法确认来源的旧任务会保留防重记录，其待发回调暂停投递，请先核对原服务的任务记录。

### 状态上报

PrintBridge 只向远程服务器上报三个状态：

```text
accepted
success
failed
```

本地队列状态会按以下规则映射：

```text
queued    -> accepted
submitted -> success
failed    -> failed
cancelled -> failed
```

`downloading`、`printing`、`completed` 和 `unknown` 只保留在本地日志、任务历史和 WebSocket 状态中，不上报给远程服务器。

状态上报请求体示例：

```json
{
  "event": "status",
  "event_id": "019f36de-d100-74c1-9e8e-1f0a60f5c813",
  "request_id": "REQ-001",
  "job_id": "JOB-001",
  "status": "success",
  "message": "submitted to system print queue",
  "occurred_at": "2026-07-06T10:00:00Z",
  "device_id": "f77160d2-fa59-4ddb-93d9-205cd2dec3ac",
  "device_name": "packing-station-01"
}
```

`event_id` 由 PrintBridge 本地生成 UUID v7，并持久化到 SQLite。远程服务器可以用它做状态上报的幂等键。

PrintBridge 只把 HTTP `2xx` 视为上报成功。网络错误或非 `2xx` 响应会按 `max_report_retries` 重试，默认最多 10 次。`401`、`403` 和 `404` 会被视为配置类错误，远程轮询和状态上报会暂停，等待用户修改配置后恢复。

保存远程配置或点击“测试连接”时，PrintBridge 会先用同一个 URL 测试 `GET` 和 `POST`。测试请求会携带：

```text
X-PrintBridge-Test: true
```

## 开发验证

前端检查：

```bash
pnpm --dir apps/desktop typecheck
pnpm --dir apps/desktop lint
pnpm --dir apps/desktop build
```

Rust 检查：

```bash
cargo fmt --all -- --check
cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

部分 Rust 测试会绑定本地 TCP 端口。如果沙箱或安全软件拦截本地网络，先在普通终端重跑后再判断是否是代码问题。

## 平台说明

Windows 桌面 Agent 通过独立工作进程加载随包的 `pdfium.dll`，按任务配置纸型、方向和份数，再通过 GDI 提交打印。驱动拒绝所需方向时，任务在提交前失败。安装目录中的 `pdfium-licenses.zip` 包含第三方许可，版本和校验值见 [第三方声明](../THIRD_PARTY_NOTICES.md)。

Windows 默认由 PDFium 直接绘制到打印机设备上下文（HDC）。如某台打印机出现乱码、内容缺失或空白，请在桌面端「设置」的「打印兼容模式」中选择该打印机，勾选「以图像方式打印 PDF」并保存。该设置按 Windows 打印队列名称保存，不改变默认打印机。任务使用实际目标打印机对应的设置，包括转换为 PDF 的文件和校准页。图像模式按打印分辨率分块渲染，可能增加耗时和内存占用。取消勾选并保存即可恢复 HDC。RAW 打印不受影响。

macOS 和 Linux 打印依赖系统 CUPS 命令行工具：`lpstat`、`lpoptions` 和 `lp`。PrintBridge 不会自动安装 CUPS 或打印机驱动；如果系统缺少这些命令，CLI 和 Agent 会返回明确错误，提示先安装或启用 CUPS。

## 打印追踪与设备状态

ERP 应将“已提交”与“作业完成”分开保存。缺纸、断线、超时、回执不确定和重启都不会让 Agent 自动重印。补纸后继续查看同一 `attempt_id`。人工补打前请先核对队列和实际单据。

### 启用与查询

桌面设置中的“追踪系统打印任务”默认开启，远程设置中的详细上报默认关闭。两项设置分别对应 `printing.track_jobs` 和 `printing.report_job_status`。保存设置后生效。任务历史展示作业号、来源、时间和可用的进度，选择一行查看该次尝试的记录。页数可能缺失，不能根据页数推断实际纸张数。

在“打印机状态与直连设置”中选择已安装的队列，输入设备地址，测试后保存。绑定操作立即生效。未绑定时“刷新状态”只查询系统队列。直连仅在测试或刷新时读取设备，无需打印任务。Headless 通过本地 IPC 使用同样的操作，设备命令要求 Agent 正在运行。

```sh
print-bridge monitor tracking --enabled true --report false
print-bridge monitor inspect "Label-A"
print-bridge monitor bind "Label-A" ipps://printer.local:631/ipp/print --test
print-bridge monitor bind "Label-A" ipps://printer.local:631/ipp/print
print-bridge monitor status "Label-A"
print-bridge monitor events 01a29781-d8d8-7f67-bcfa-055dc4ef1e87
print-bridge monitor disable "Label-A"
```

- IPP 使用 `ipp://host:631/ipp/print`。IPPS 校验证书，可加 `--username 用户名 --secret-file /私有目录/password`。仅 IPPS 支持 Basic 认证。请按设备实际路径配置。
- SNMP v2c 使用 `print-bridge monitor bind "Label-A" snmp://printer.local:161 --secret-file /私有目录/community`。必须显式设置只读 community。SNMP v2c 在网络上明文传输，仅适合可信网络。只读 HR Printer 状态、错误位和 Printer-MIB 告警，不发送 SET。达到查询上限或告警字段不完整时，`alerts_incomplete:warning` 表示可能还有未显示的告警。
- 凭证与地址保存在配置旁的本机私有文件 `printer-links.json`，不进入配置迁移包。文件含明文凭证，请限制服务账号和目录权限。解绑删除对应记录。测试不保存。网页和远程任务均不能配置探测地址。不会向 RAW、USB 或 9100 端口发送探测字节。
- `system` 与 `device` 是两个快照。Agent 在线、队列接受作业、设备可达和设备工作状态独立。超时只代表本次不可达，认证和证书问题不能判定关机。相同设备与凭证共享短期缓存，成功通常缓存 5 秒，失败退避 15 秒。过期值带 `stale` 和原采集时间。设备告警如 `paper_out:error`、`media_low:warning` 不能改变任何任务的状态。

### 证据与边界

| 来源 | 作业级依据 | 限制 |
| --- | --- | --- |
| Windows PDFium HDC、Bitmap 和 RAW | 匹配提交令牌的队列作业，通知及 GetJobW。PRINTED 可确认系统完成 | COMPLETE 仅表示数据已发送。删除、错误、队列空闲均不能证明完成 |
| macOS、Linux CUPS | lp 返回的队列和编号，向 libcups 默认调度器查询 IPP 作业属性 | `lp` 启动后异常退出且无法确认提交时标记 `uncertain`。历史被清理或令牌不可核实时保守停止。queued-in-device 只表示转交设备 |
| 直连 IPP、IPPS、SNMP v2c | 仅设备状态 | 当前驱动未提供可信的设备作业映射，`device_job_confirmation=false`。不按同号、文档名、时间或页数猜测 |

`submission` 表示回执，取值为 pending、submitted、rejected、uncertain。只有 Windows 的完整结束回执或 lp 成功才确认提交。缺失最终回执时，有可信系统编号仍可继续观察。`tracking` 取 active、unsupported 或 stopped。常规轮询间隔 2 秒，最多跟踪 30 分钟。连续丢失或超时后记录 unknown，保留已知回执。重启只恢复未到期且能核对队列、系统编号和随机提交令牌的观察。旧历史缺失的证据保留为空。`submitted_at`、`tracking_ended_at` 和 `completed_at` 分别表示提交、追踪结束和报告完成的时间。

### 对接示例

WebSocket 建立后先发送 `{"type":"subscribe_job_tracking","request_id":"sub-1","enabled":true}`，收到 `job_tracking_subscription` 确认后再提交。仅该连接接受的任务可收到 `type=job_tracking`。字段与下方回调一致，将 `event` 换成 `type`，本地 `device_id` 为空。传 false 取消订阅。旧版 `job_status`、ping/pong 和提交语义不变。独立 JS SDK 可后续增加订阅方法、类型及按序去重，无需修改原状态枚举。

远程 GET 拉取方式不变。旧版 POST `event=status` 的 accepted、success、failed 语义不变，success 仅确认提交。uncertain 时保留最后已知回执，旧端应凭 job_id 查本机历史并核对队列，不要自动重新发单。打开 `print-bridge monitor tracking --report true` 后，仅远程来源额外向原 API 发送以下 POST。沿用现有认证。校准页、本机任务和设备采样均不发送。

```json
{
  "event": "job_status",
  "schema_version": 1,
  "event_id": "01a29781-dcc0-7de3-820d-b2249ab86103",
  "device_id": "agent-01",
  "printer_id": "Label-A",
  "request_id": "req-15",
  "batch_id": null,
  "job_id": "order-1024",
  "attempt_id": "882abb11-da7d-4f67-bcfa-055dc4ef1e87",
  "seq": 6,
  "system_job_id": "72",
  "backend": "windows-pdfium",
  "submission": "submitted",
  "status": "blocked",
  "confirmation": "spooler",
  "source": "windows_spooler",
  "tracking": "active",
  "stale": false,
  "reasons": [
    "paper_out"
  ],
  "total_pages": 3,
  "printed_pages": null,
  "outcome": null,
  "observed_at": "2026-12-21T07:30:00Z",
  "occurred_at": "2026-12-21T07:30:00Z",
  "submitted_at": "2026-12-21T07:29:58Z",
  "tracking_ended_at": null,
  "completed_at": null
}
```

- 正常完成可依次收到 queued → preparing → submitted → printing → completed。短作业可跳过中间阶段。系统编号刚返回时可能再次收到 preparing。
- 缺纸恢复可依次收到 printing → blocked（paper_out）→ printing → blocked → printing → completed。保留每次变化。仅作业级证据可触发 blocked。
- 回执丢失可收到 preparing → unknown（uncertain）。如果随后获得可靠的系统完成证据，status 可更新为 completed，submission 仍保留 uncertain。outcome 为 warnings 或 errors 时可能部分输出。系统报告完成也不能保证纸面正确。

`device_id` 是 Agent 标识，`printer_id` 是本机队列名。每个批量子任务有独立 attempt_id。接收方按 event_id 幂等写入，按 attempt_id 和递增 seq 更新当前状态，重复或旧事件仍返回 2xx。重试使用同一事件 ID。详细回调单独持久化并按远程重试上限投递。达到上限后停止该事件。切换 API 地址或 Agent 标识不会把原有待发记录转给新目标。清空历史后，已清除的任务不会重新出现在列表中。运行中的追踪、网页订阅和待发回调继续处理，完成追踪后释放临时记录。参见[远程任务示例](../examples/remote-task/README.md)。

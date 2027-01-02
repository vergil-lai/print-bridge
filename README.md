<p align="center">
  <img src="apps/desktop/src-tauri/icons/icon.png" alt="PrintBridge 图标" width="96">
</p>

<h1 align="center">PrintBridge</h1>

<div align="center">

[网站](https://printbridge.vergil.page/zh-CN/) | [在线示例](https://printbridge.vergil.page/zh-CN/demo) | [下载](#安装) | [快速开始](#quick-start) | [技术文档](docs/printbridge-technical.md) | [JS SDK](https://github.com/vergil-lai/print-bridge-jssdk) | [English](./README_en.md)

</div>

<p align="center">
  <a href="./LICENSE"><img src="https://img.shields.io/badge/License-Apache%202.0-blue.svg" alt="Apache 2.0 License"></a>
  <a href="https://github.com/vergil-lai/print-bridge/releases/latest"><img src="https://img.shields.io/github/v/release/vergil-lai/print-bridge?display_name=tag&amp;sort=semver" alt="Latest Release"></a>
  <a href="https://github.com/vergil-lai/print-bridge/releases"><img src="https://img.shields.io/github/downloads/vergil-lai/print-bridge/total" alt="Downloads"></a>
</p>

PrintBridge 是一个运行在用户电脑上的本地打印代理程序。它让受信任的 Web 页面或远程业务服务器，把 PDF、图片、Office 文件和原始打印指令发送到本机打印队列，用于标签、面单、小票、报表等需要稳定静默打印的业务场景。

它不替代打印机驱动，也不绕过系统打印队列。PrintBridge 负责接收任务、校验来源、下载或转换文件，并把任务提交给本机操作系统；真正的出纸仍由系统打印队列、打印机驱动和打印机完成。

## 核心能力

- 手动打开桌面端时显示主窗口，开机自启和关闭窗口后在系统托盘常驻
- 支持 Windows、macOS、Linux。Linux headless
- 本地 WebSocket 服务与进程内管理 IPC
- 网站白名单（Origin 白名单），用于限制哪些 Web 页面可以连接本机服务，例如 `https://example.com`
- IP 白名单，用于限制哪些客户端地址可以访问本机服务，支持单个 IP 和 CIDR 网段
- 支持 PDF、PNG/JPEG 图片和 Office(.docx/.xlsx/.pptx) 文件
- 支持 HTML 页面：`html` 使用 URL，`raw-html` 使用内联 HTML 文本
- 支持原始打印指令 (Raw Commands)，原样提交 ESC/POS、TSPL、ZPL、EPL、PCL 等设备指令
- 每个任务可指定打印机和纸张尺寸；不指定时使用设置里的默认值。
- 每个文件任务可指定单面、双面长边翻转或双面短边翻转，默认跟随打印机设置。
- 同一台打印机按入队顺序执行，不同打印机可并行处理。队列容量不足时返回 `QUEUE_FULL`，可保留原任务 ID 稍后重试
- 远程任务轮询，适合工位、门店、仓库终端自动拉取打印任务
- CLI 运维模式，可在不打开 GUI 时查看和修改本机配置
- 打印机枚举、纸张枚举、配置持久化和最近任务日志
- 配置可加密导出和导入，便于批量部署工位
- Desktop 支持 Tauri 在线更新；Headless 支持通过 APT/RPM 软件仓库更新

## 适合场景

- 仓库、门店、工位电脑常驻一个本地打印代理
- Web ERP、WMS、OMS、收银系统需要直接下发本机打印
- 标签、面单、小票、拣货单、发货单等需要减少人工选择打印机
- 业务服务器集中生成任务，本机代理定时拉取并回报打印状态

<a id="quick-start"></a>

## 🚀 快速开始

1. 从 [Releases](https://github.com/vergil-lai/print-bridge/releases/latest) 下载并安装 PrintBridge，也可以选择下方的[平台安装方式](#安装)。
2. 启动 PrintBridge，选择默认打印机和纸张，并把业务系统的 Origin 加入网站白名单。
3. 在业务系统中安装 [`print-bridge-sdk`](https://github.com/vergil-lai/print-bridge-jssdk)：

```bash
npm install print-bridge-sdk
```

连接本机 Agent 并发送第一个 PDF 打印任务：

```ts
import { PrintBridgeClient } from "print-bridge-sdk";

const client = new PrintBridgeClient();

client.on("status", (event) => {
  console.log(event.jobId, event.status, event.message);
});

await client.connect();
const accepted = await client.print({
  type: "pdf",
  fileUrl: "https://example.com/label.pdf",
});

console.log(accepted.jobId, accepted.status);
```

`print()` 返回 `queued` 只表示任务已经进入 PrintBridge 队列。下载、转换和提交系统打印队列等后续结果通过 `status` 事件返回。完整用法见 [JSSDK 文档](https://github.com/vergil-lai/print-bridge-jssdk#readme)。

## 桌面版截图

<p>
  <img src="screenshots/1.png" alt="PrintBridge 默认打印机与纸张设置" width="49%">
  <img src="screenshots/5.png" alt="PrintBridge 打印任务记录" width="49%">
</p>

<details>
<summary>查看更多截图</summary>

<p>
  <img src="screenshots/2.png" alt="PrintBridge 远程任务配置" width="49%">
  <img src="screenshots/3.png" alt="PrintBridge 网站 Origin 白名单" width="49%">
</p>

<p>
  <img src="screenshots/4.png" alt="PrintBridge IP 白名单" width="49%">
  <img src="screenshots/6.png" alt="PrintBridge 加密导出配置" width="49%">
</p>

</details>

## 和传统 Web 打印控件的区别

PrintBridge 不是传统意义上的 Web 打印控件。[C-Lodop / Lodop](https://www.lodop.net/) 更擅长打印设计、套打、表格、条码和页面内容打印；PrintBridge 更关注开源本地打印代理、远程任务轮询、原始打印指令（Raw Commands）、CLI 运维和可私有化集成。

如果业务系统已经生成好 PDF、图片、Office 文件或 ESC/POS、TSPL、ZPL、EPL、PCL 等设备指令，PrintBridge 会更像一个稳定、可审计、可改造的本机打印桥接层。

## 🛡️ 多层安全边界

- **Origin + IP 双重白名单**：限制未经授权的网站和客户端访问本机服务。
- **配置加密导出**：将白名单、默认打印机等配置加密打包，便于批量部署多台终端。
- **资源访问限制**：阻止打印资源访问本机及私网地址，降低 SSRF 风险。

## 远程任务轮询

可在「远程」单独启用[设备心跳](docs/printbridge-technical.md#设备心跳)，向自己的任务接口或独立 API 上报工位和打印队列快照。默认关闭，监控无需开启任务拉取。

PrintBridge 可以作为工位、门店或仓库终端上的本地代理，定时从业务服务器拉取打印任务，并把执行状态回报给服务器。

这适合“系统产生任务，指定终端自动打印”的场景，例如生产标签、仓库面单、拣货单、收银小票等。

桌面端和 Headless 支持[系统作业追踪与只读设备状态查询](./docs/printbridge-technical.md#打印追踪与设备状态)。直连和远程详细回调默认关闭。

## 打印方案

在「打印方案」中绑定打印机、纸张、方向、色彩、缩放、单双面和 Windows 兼容模式，先打印测试页，再保存。方案标识由 1–64 个英文字母、数字、短横线或下划线组成，本机忽略大小写。导入时按标识更新，默认保留本机绑定。黄色警告表示需要检查设备或调整设置。

```js
const profiles = await client.getProfiles();
await client.print({ profile: 'product-label', type: 'pdf', fileUrl: 'https://example.com/label.pdf' });
```

WebSocket 通过 `pong.capabilities.printProfiles` 声明支持，`get_profiles` 返回 `profiles`。单任务及批量子任务均可传 `profile`。入队时固定本机设置，文件任务可覆盖份数，RAW 仅选机。无法使用方案时请求失败，禁止回退到默认打印机。

开启远程打印后，设备信息携带完整的 `profiles` 摘要，每项含 `id`、`name`、`available` 和可选的 `error_code`。空数组表示清空，缺少字段时保留上一次结果。即使关闭周期心跳，启动和变更时仍向任务接口上报。远程服务应仅对已确认支持的设备下发方案任务。

## 色彩模式

WebSocket 和远程任务均可在 PDF、图片、Office、`html`、`raw-html` 任务中设置 `color_mode`。省略或传 `"default"` 跟随打印机，`"monochrome"` 请求黑白输出，`"color"` 请求彩色输出。批量打印按每个任务独立设置。JSSDK 使用 `colorMode`。`raw` 不接受该字段。

仅修改当前任务的驱动或 CUPS 选项。macOS 和 Linux 优先使用驱动声明的选项，未列出色彩选项时再查询队列的 IPP 能力。若不支持或无法确认指定模式，任务会在送印前以 `COLOR_MODE_NOT_SUPPORTED` 失败。请检查入队后的任务状态，实际输出取决于驱动与设备。

## 单双面打印

PDF、图片、Office、`html` 和 `raw-html` 任务都可设置 `duplex`。单次打印和远程轮询都使用这个字段，批量打印时在 `jobs` 的每个任务中分别设置。`raw` 不接受此字段。

| `duplex` | 打印方式 |
| --- | --- |
| 省略或 `"default"` | 沿用打印机或队列默认设置 |
| `"simplex"` | 单面 |
| `"long-edge"` | 双面，沿长边翻转 |
| `"short-edge"` | 双面，沿短边翻转 |

设置仅对当前任务生效。双面打印需要打印机、驱动和所选纸张支持。请将需要正反面打印的页面放在同一个任务里，两个独立任务不会自动合并到同一张纸上。

**严格双面模式**适用于 `long-edge` 和 `short-edge`。如果驱动未声明支持指定的翻转方式、双面单元未启用或无法确认支持，Agent 会拒绝送印，不会自动改单面或换边。省略、`default` 和 `simplex` 不要求双面能力。

- WebSocket 入队前按任务纸张检查，未指定时使用 Agent 默认纸张。同一批次只复用打印机和纸张尺寸（含方向）都相同的结果。双面能力未知、查询异常或超时时，返回 `type: "error"` 和 `error_code: "DUPLEX_NOT_SUPPORTED"`。批量请求只要有一项未通过，整批都不入队。未指定打印方案的任务共用 2 秒双面检查超时，方案校验单独计时，与打印状态追踪分开限流。明确找不到打印机或纸张时，保留 `PRINTER_NOT_FOUND` 或 `PAPER_NOT_FOUND`。
- 送印前再次校验。如果此时才发现不支持，只将该任务置为 `failed`，在 `job_status` 或远程失败回执中返回相同的 `error_code`。

### 查询双面能力

WebSocket 请求 `get_printer_info` 后，读取 `printer_info` 消息的 `printer.duplex_modes`。JSSDK 对应字段为 `getPrinterInfo()` 返回的 `duplexModes`。打印机列表不返回该字段。

| `duplex_modes` | 含义 |
| --- | --- |
| `["long-edge", "short-edge"]` | 长边和短边翻转都已确认 |
| `["long-edge"]` 或 `["short-edge"]` | 只确认了列出的方向 |
| `[]` | 当前配置不支持双面 |
| `null` | 无法确认双面能力 |

- Windows 查询详情时分别用驱动默认配置的副本验证长边和短边，不保存设置或发起打印。任务指定纸张后，预检使用与送印相同的纸张和方向选择逻辑。
- macOS/Linux 检查 CUPS 队列和驱动选项，包括 `JCLDuplex`、`EFDuplex`、`EFDuplexing`、`KD03Duplex`。对于 IPP 队列，Agent 还会通过 libcups 查询已配置设备的 `sides-supported`，只返回双方均确认的方向。无法联系或确认设备时，不根据自动生成的 PPD 推断双面能力。
- 有效纸张已确定时，Agent 通过 IPP `Validate-Job` 验证纸张和翻转方式组合，不发送文档。非 IPP 设备由 CUPS 队列校验。不能确认或需要替换参数时拒绝双面任务。

打印机详情供界面选择翻转方式。送印时仍按任务纸张和当前驱动设置复查。`submitted` 仅表示系统已接收任务。

## 原始打印指令

PrintBridge 支持原始打印指令（Raw Commands）。业务系统可以自己生成 ESC/POS、TSPL、ZPL、EPL、PCL、PostScript 等设备指令，PrintBridge 只负责把 bytes 原样提交到系统打印队列。

这适合标签机、小票机和工业打印设备。PrintBridge 不解析这些设备语言，也不负责生成标签、小票或 RFID 指令。

## Office 文件打印

PrintBridge 支持 DOCX、XLSX 和 PPTX 文件。Office 任务必须提供 HTTP(S) `file_url`；本机 Agent 下载文件并转换为 PDF 后，再进入打印流程。

**0.3.x 兼容性变更** — `docx`、`xlsx` 和 `pptx` 默认使用 `renderer: "native"`。内置的 `office2pdf` 复用 HTML 的中文字体，无需安装 Office。复杂排版可能有差异。检测到 Excel 公式缺少缓存结果或转换器报告内容遗漏时，任务会在送印前失败。依赖公式重算或原有排版时，请为该任务指定 `renderer: "system"`。两种模式之间不会自动切换。

`system` 模式使用本机已安装的软件。

- Windows：DOCX、XLSX、PPTX 会按对应格式依次尝试 Microsoft Office、WPS Office、LibreOffice。仅当当前转换器未安装、COM 无法创建新的独立实例，或必要的自动化安全控制不可用时才回退；文档打开、转换、超时或 PDF 校验失败不会回退。
- macOS/Linux：需要安装 LibreOffice，并确保系统能够调用 `soffice` 或 `libreoffice`。
- WPS 转换必须能确认 PrintBridge 拥有一个新建进程；否则会尝试下一个转换器。若单组件 WPS 总是复用已有用户进程，可以尝试安装多组件模式。PrintBridge 不会关闭用户原有的 Office/WPS 进程。

系统模式缺少对应软件、转换失败或转换超过 120 秒时，该 Office 打印任务会失败。Windows 发生转换超时时，只会清理该任务启动的 Office 实例，不会关闭用户已经打开的 Word、Excel 或 PowerPoint。

## HTML 打印

`html` 使用 HTTP(S) `file_url` 打印网页。`raw-html` 使用非空内联 `html`，不能提供 `file_url`。两种格式都支持 `copies`、`duplex`、`color_mode` 和 `paper`。

```json
{
  "type": "print",
  "job_id": "JOB-HTML-001",
  "format": "html",
  "file_url": "https://example.com/invoice/1",
  "renderer": "browser",
  "wait_ms": 1000,
  "copies": 1,
  "duplex": "long-edge",
  "paper": { "width_mm": 210, "height_mm": 297 }
}
```

```json
{
  "type": "print",
  "job_id": "JOB-RAW-HTML-001",
  "format": "raw-html",
  "html": "<main><h1>出库单</h1></main>",
  "copies": 1,
  "paper": { "width_mm": 210, "height_mm": 297 }
}
```

**0.3.x 兼容性变更** — `html`（网页地址）和 `raw-html`（内联源码）均默认使用 `renderer: "native"`。依赖 JavaScript、外部资源或 Chromium 排版的任务请显式指定 `renderer: "browser"`。PDF、图片和 `raw` 不接受 `renderer`。

`native` 使用内置 turbo-html2pdf 引擎，不回退到浏览器。对于 `html`，Agent 按下载大小和超时限制获取 UTF-8 文档。请使用静态 HTML、内联 CSS、PNG/JPEG/SVG 的 data URL 或内联 SVG 图形。脚本和外部资源不受支持。CSS 和分页效果可能与 Chromium 不同。按任务纸张尺寸输出，页边距为零，优先于文档的 `@page`。标签需要贴边时请设置 `body { margin: 0 }`。

原生引擎按打印环境处理 `@media` 和 `<style media>` 中的 `print`、`screen`、`all`。含复杂媒体条件、SVG 文字或 SVG 内嵌 SVG 图片的模板请指定 `renderer: "browser"`，否则任务会在送印前失败。也可以把 SVG 文字转成路径。

原生引擎在解码前检查像素数，单图最多 1,600 万像素，每个任务累计最多 3,200 万像素。SVG 按栅格化尺寸计算。同一任务中重复使用相同的内联 SVG 或相同的图片 data URL 只计一次。

内置 Noto Sans SC 常规、粗体和 Noto Serif SC 常规。微软雅黑、黑体、苹方及 sans-serif 映射到 Noto Sans SC，宋体和 serif 映射到 Noto Serif SC。

JSSDK 对应字段为 `fileUrl`、`renderer` 和 `waitMs`。两种格式均接受 0 到 30000 毫秒的 `wait_ms`。`browser` 在页面加载后等待，默认 1000 毫秒。`native` 忽略该值。

两种引擎均检查网页地址和每次重定向。默认只允许公网地址。使用 `http://127.0.0.1:6688/label` 等受支持的本机回环地址时，协议、主机和端口必须与已获准连接的 WebSocket Origin 完全一致。浏览器加载页面资源时也会经过过滤代理。

| 平台    | 浏览器渲染器             |
| ------- | ------------------------ |
| Windows | Edge → Chrome → Chromium |
| macOS   | Chrome → Chromium        |
| Linux   | Chrome → Chromium        |

桌面端与 Linux headless 服务均可在无浏览器环境启动。只有 `renderer: "browser"` 任务需要安装 Chromium 系浏览器，缺少浏览器时任务状态为 `failed`，消息为 `HTML renderer unavailable`。

## 安装

在 [Releases](https://github.com/vergil-lai/print-bridge/releases) 下载最新版本。

| 产品     | 平台    | 架构                 | 安装包                      |
| -------- | ------- | -------------------- | --------------------------- |
| Desktop  | Windows | x86_64               | NSIS `.exe`、WiX `.msi`     |
| Desktop  | macOS   | Intel、Apple Silicon | 对应架构的 macOS 安装包     |
| Desktop  | Linux   | x86_64、ARM64        | `.deb`、`.rpm`、`.AppImage` |
| Headless | Linux   | x86_64、ARM64        | `.deb`、`.rpm`              |

### WinGet（Windows）

在 PowerShell 中运行以下命令，安装最新桌面版：

```powershell
winget install --id Vergil.PrintBridge --exact
```

### PowerShell（Windows）

在 PowerShell 中运行以下命令，下载、校验并安装最新的 x64 版本：

```powershell
irm https://printbridge.vergil.page/install.ps1 | iex
```

### Homebrew（macOS）

```bash
brew tap vergil-lai/tap
brew install --cask printbridge
```

<details>
<summary><strong>APT（Debian/Ubuntu）</strong></summary>

首次安装时添加 PrintBridge 软件源和签名公钥：

```bash
sudo install -d -m 0755 /etc/apt/keyrings

curl -fsSL \
  https://printbridge.vergil.page/apt/printbridge-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/printbridge.gpg >/dev/null

sudo tee /etc/apt/sources.list.d/printbridge.sources >/dev/null <<'EOF'
Types: deb
URIs: https://printbridge.vergil.page/apt
Suites: stable
Components: main
Signed-By: /etc/apt/keyrings/printbridge.gpg
EOF

sudo apt update
```

安装桌面版：

```bash
sudo apt install print-bridge
```

无桌面环境请选择 Headless 服务端版本：

```bash
sudo apt install print-bridge-server
```

仓库签名公钥指纹为 `7D9F6986BAD473CE95B1FDA55B1B363C885CD16D`。

</details>

<details>
<summary><strong>RPM/DNF（Fedora/RHEL/Rocky Linux/AlmaLinux）</strong></summary>

首次安装时添加 PrintBridge 软件源：

```bash
curl -fsSL https://printbridge.vergil.page/rpm/printbridge.repo \
  | sudo tee /etc/yum.repos.d/printbridge.repo >/dev/null

sudo dnf makecache
```

安装桌面版：

```bash
sudo dnf install print-bridge
```

无桌面环境请选择 Headless 服务端版本：

```bash
sudo dnf install print-bridge-server
```

首次刷新仓库时，DNF 会要求确认导入 PrintBridge GPG 公钥。公钥指纹同样为 `7D9F6986BAD473CE95B1FDA55B1B363C885CD16D`。

</details>

<details>
<summary><strong>更新方式</strong></summary>

通过 Homebrew 安装时：

```bash
brew upgrade --cask printbridge
```

通过 APT 仓库安装时，先刷新软件包索引，再根据已安装的版本选择一条升级命令：

```bash
sudo apt update

# Desktop
sudo apt install --only-upgrade print-bridge

# Headless
sudo apt install --only-upgrade print-bridge-server
```

通过 RPM 仓库安装时：

```bash
sudo dnf upgrade --refresh
```

通过 Releases 安装的 Desktop 版本可使用设置页中的内置更新功能。PrintBridge 不提供单独的 `print-bridge update` 命令。

</details>

Desktop 和 Headless 都安装同名的 `print-bridge` 命令，但属于互斥产品，不能在同一台机器上同时安装。Linux Headless 适合无桌面的服务器、树莓派、工控机和专用打印主机；安装 deb/rpm 后会自动创建 `printbridge` 系统用户并启用 systemd system service。

Desktop 的“设置”页会显示命令行工具状态：macOS 可授权创建 `/usr/local/bin/print-bridge`；Windows 可把包含独立 console CLI 的安装目录加入当前用户 `PATH`，操作后需要重新打开终端；Linux deb/rpm 已自动提供 `/usr/bin/print-bridge`，因此不显示管理按钮；AppImage 可创建 `~/.local/bin/print-bridge` 用户级链接，如果该目录不在 `PATH` 中，需由用户自行加入。

### Desktop 首次配置

首次运行后，在 PrintBridge 设置界面完成：

1. 选择默认打印机
2. 选择或填写默认纸张
3. 在“网站白名单”中加入业务系统的 Origin，例如 `https://example.com`
4. 保留默认 IP 白名单 `127.0.0.1`；如需让局域网设备连接，再添加明确的 IP 或网段，例如 `192.168.1.10`、`192.168.1.0/24`
5. 如果需要远程任务轮询，在“远程”选项卡填写任务 URL 并打开开关

### Headless 首次配置

Headless 没有设置界面，通过同一个 `print-bridge` CLI 完成配置和诊断。安装 deb/rpm 后先配置默认打印机、纸张、Origin 白名单和远程任务地址，再检查 systemd 服务状态：

```bash
print-bridge printer
print-bridge printer set-default "Printer Name"
print-bridge paper set 60 40
print-bridge origin add "https://example.com"
print-bridge remote set-url "https://example.com/print-task"
print-bridge remote enable
systemctl status print-bridge
```

Headless 的 `print-bridge serve` 由 systemd 自动启动，正常安装后无需手工运行，也没有 `serve install/uninstall` 命令。

## CLI 模式

PrintBridge 提供 `print-bridge` CLI，用于在不打开 GUI 的情况下完成基础运维和诊断：

```bash
print-bridge printer
print-bridge printer set-default "Printer Name"

print-bridge paper
print-bridge paper set 60 40

print-bridge origin add "https://example.com"
print-bridge ip add "192.168.1.0/24"

print-bridge remote enable
print-bridge remote set-url "https://example.com/print-task"
print-bridge remote generate-device-id

print-bridge task
print-bridge doctor
```

`config export/import` 支持加密配置迁移；导出时可用重复的 `--only` 选择字段。Desktop 额外支持 `autostart` 和 `app language`，Headless 固定使用英语并由 systemd 管理自启动。

GUI 安装包和 headless 安装包都提供同名的 `print-bridge` CLI，但不能同时安装。只有 Linux headless 包提供 `print-bridge serve`；安装 deb/rpm 后会自动创建 `printbridge` 系统用户并启用 systemd 服务，无需 `serve install/uninstall`。

项目采用 Cargo workspace：`crates/core` 保存纯模型，`crates/runtime` 保存队列和平台运行时，`crates/cli` 保存统一功能命令；`apps/desktop` 是 Vue + Tauri GUI，`apps/server` 是 Linux headless 产品。桌面功能通过本地 IPC 调用同一个 `CommandService`，网络只暴露 `/ws`。

CLI 直接读写与 GUI 相同的本机配置，并可查看本地任务历史。完整命令见 [技术说明](docs/printbridge-technical.md#cli-运维入口)。

## 接入方式

浏览器页面接入请使用 [`print-bridge-sdk`](https://github.com/vergil-lai/print-bridge-jssdk)。SDK 会连接本机代理 的 WebSocket 服务，并封装打印、批量打印、心跳和任务状态事件。

PrintBridge 也支持远程任务轮询模式：业务服务器维护待打印任务，本机代理定时拉取任务、提交到系统打印队列，并把 `accepted`、`success`、`failed` 状态上报回服务器。

## 工作方式

```text
Web 页面 / 远程业务服务器
  |
  | WebSocket 下发任务，或 HTTP 轮询远程任务
  v
PrintBridge
  |
  | 校验来源、按打印机调度、下载文件、按需转换格式
  v
系统打印队列
  |
  v
打印机驱动与打印机
```

WebSocket 里的 `submitted`，以及远程状态上报里的 `success`，表示任务已经成功提交到系统打印队列，不代表打印机已经完成出纸。

## 安全边界

PrintBridge 运行在用户本机，能够访问本机打印机。部署时请至少做到：

- 只把可信业务系统加入网站白名单；这里校验的是浏览器页面的 Origin
- 只把可信客户端 IP 或网段加入 IP 白名单；默认 `127.0.0.1` 不可删除
- 即使本地服务监听局域网地址，也不要把服务端口暴露到不可信网络
- 在业务系统侧控制谁能发起打印、能打印哪些文件
- 不要把敏感文件 URL 暴露给不可信页面

## 技术文档

具体协议、API、配置格式、开发命令和平台细节请看：

- [技术说明](docs/printbridge-technical.md)
- [远程任务服务器示例](examples/remote-task/README.md)
- [JS SDK](https://github.com/vergil-lai/print-bridge-jssdk)

## 支持与反馈

如果 PrintBridge 帮到了你，欢迎给项目一个 Star ⭐️。

如果你在使用中遇到问题或有改进建议，欢迎提交 [Issue](https://github.com/vergil-lai/print-bridge/issues)。

## License

[Apache License 2.0](./LICENSE)。

Windows 版本随包使用的 PDFium 适用其自身许可证。详见 [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)。

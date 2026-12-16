# Relay Downloader

**让中转服务器先取回大文件，再用多连接、可续传的方式下载到本机。**

适合模型权重、数据集、镜像和大型压缩包。服务端先从源站取件、校验并缓存；任务就绪后，Windows、macOS 或 Linux 客户端再分段拉取。它不是通用代理，也不会边取边转。

[**下载发布包**](https://github.com/danzhewuju/Relay-Downloader/releases) · [**部署服务端**](#部署服务端) · [**下载第一个文件**](#下载第一个文件) · [**实测截图**](#实测截图) · [**常见问题**](#常见问题)

```text
文件源站 ──① 服务器取件──▶ Relay 服务端（校验、缓存）──② 客户端分段下载──▶ 本机
```

- **两段进度分开看**：源站到服务器是「服务端取件」，服务器到本机是「本机下载」。
- **服务端在后台取件**，提交成功即可关闭终端。之后可以暂停、继续、取消取件，或删除已暂停的任务。
- **本机下载可续传**：中断后用同一任务和同一目标目录重试，不必从头下载已保存的分段。
- **支持单文件和多文件任务**：直接粘贴文件 URL，或提交 JSON 清单；下载完成后校验 SHA-256，不覆盖已有的不同文件。

## 部署服务端

**已有可用的 Relay 地址和账号？** 跳到[下载第一个文件](#下载第一个文件)。否则先在中转服务器上任选一种方式。服务端要完整缓存文件后才能发布任务，部署时请给数据目录预留足够磁盘空间。

| 你的环境 | 推荐方式 |
| --- | --- |
| 已有 Docker Compose，或希望把服务和数据独立管理 | [方式 A：Docker Compose](#方式-adocker-compose) |
| Linux VPS 使用 systemd，不想装 Docker | [方式 B：Linux 部署菜单](#方式-blinux-部署菜单) |
| 需要自定义账户权限或 systemd 单元 | [手动部署参考](doc/reference.md#手动部署服务端) |

### 方式 A：Docker Compose

需要 **Docker Compose v2.24+**。使用 Linux `amd64` / `arm64` 镜像；服务器无需安装 Rust，也无需克隆仓库。

**1. 准备部署文件**（在服务器上执行）

```bash
mkdir -p relay-downloader && cd relay-downloader
curl -fsSLO https://raw.githubusercontent.com/danzhewuju/Relay-Downloader/main/compose.yaml
curl -fsSLo .env https://raw.githubusercontent.com/danzhewuju/Relay-Downloader/main/.env.example
```

如果已经克隆仓库，用仓库里的 [compose.yaml](compose.yaml)，把 [.env.example](.env.example) 复制为 `.env` 即可。上线前编辑 `.env`，把 `RELAY_ALLOWED_SOURCE_HOSTS` 改成你实际使用的文件源站域名。多个域名用逗号分隔，只填主机名，不带 `https://` 或路径；如果源站重定向到另一个 CDN 域名，也要按需放行该域名。

**2. 启动并创建 Relay 账号**

```bash
docker compose up -d --wait
curl -fsS http://127.0.0.1:8080/healthz
docker compose exec relay-server relay-server user add demo
```

`demo` 是示例账号。按提示输入至少 8 个字符的密码，不用把密码写进 `.env`。`/healthz` 通过只说明服务可访问；账号和源站仍需分别验证。

**3. 让客户端连上服务器**

默认映射到宿主机 `127.0.0.1:8080`，外部电脑不能直接连接。公网用 [Caddy + HTTPS](#公网访问用-https)；临时使用也可以走 SSH 隧道。只有在可信内网、且防火墙已限制来源时，才建议修改 `.env` 的 `RELAY_BIND_IP` 允许直连。以后在**同一个 Compose 项目目录**执行管理命令：

```bash
docker compose exec relay-server relay-server user list
docker compose exec relay-server relay-server user passwd demo
docker compose logs -f relay-server
```

修改 `.env` 后执行 `docker compose up -d --wait` 应用配置；更新镜像时先执行 `docker compose pull`。

> 数据保存在 `relay-data` 命名卷中。更新镜像不需要删卷；不要执行 `docker compose down -v`，否则会删除数据库和缓存。

### 方式 B：Linux 部署菜单

从 [GitHub Releases](https://github.com/danzhewuju/Relay-Downloader/releases) 下载与服务器架构匹配的 `relay-server-linux-*.tar.gz`（`uname -m` 输出 `x86_64` 选 `x86_64`，输出 `aarch64` 选 `arm64`）。在**解压后的服务端目录**运行：

```bash
sudo bash scripts/deploy-linux.sh
```

1. 首次选择 **`1` 安装 / 更新**，设置监听端口（默认 `8080`）、数据根目录和客户端账号。
2. 按提示设置密码。脚本会安装并启动 `model-relay.service`。用 **`4` 服务状态**、**`5` 查看日志**确认启动情况。
3. 新增账号或重置密码时，用 **`3` 账号管理**，不用重新安装。默认数据根目录是 `/root/data/relay-runtime`，**数据库在其 `data/` 子目录**；`packages/` 用于浏览已发布文件。

> 菜单部署以 root 运行，默认监听 `0.0.0.0:8080`（明文 HTTP），并允许任意公网 HTTPS 源站。部署前先用防火墙限制访问；生产环境建议缩小源站域名范围，公网访问走 HTTPS。

### 公网访问用 HTTPS

在服务器上安装 Caddy，将域名（如 `relay.example.org`）的 DNS 指向服务器，并按 [Caddyfile 示例](deploy/Caddyfile) 配置反代目标 `127.0.0.1:8080`。Compose 可保持默认绑定；原生服务将 `RELAY_LISTEN` 改为 `127.0.0.1:8080` 后重启 Relay。对外开放 Caddy 的 `443/TCP`（使用默认自动证书验证或 HTTP 跳转时也按需开放 `80/TCP`），**不要把 Relay 的 8080 端口暴露到公网**。

Caddy 生效后，先访问 `https://relay.example.org/healthz`，客户端地址填写 `https://relay.example.org`，而不是 `/healthz` 或 `:8080`。明文 HTTP 不加密登录密码、会话令牌和文件内容，只适合可信内网或隧道。若已配置 SSH，临时可在本机运行 `ssh -N -L 127.0.0.1:18080:127.0.0.1:8080 user@server`，然后将客户端地址设为 `http://127.0.0.1:18080`；使用期间保持 SSH 窗口打开。

## 下载第一个文件

### 1. 安装并登录客户端

从 [GitHub Releases](https://github.com/danzhewuju/Relay-Downloader/releases) 下载 **`relay-client-*`**（不是 `relay-server-*`），解压后在该目录打开终端：

| 系统 | 下载包示例 | 启动命令 |
| --- | --- | --- |
| Windows x64 | `relay-client-windows-x86_64.zip` | `.\relay.exe`（PowerShell） |
| macOS Apple Silicon | `relay-client-macos-arm64.tar.gz` | `./relay` |
| Linux x86_64 | `relay-client-linux-x86_64.tar.gz` | `./relay` |

macOS Intel 和 Linux ARM64 也有对应发布包。客户端无需 Rust 或 Docker。

首次运行按提示填写**服务器地址 → Relay 用户名 → 本地下载目录**，再隐藏输入密码。用户名和密码是部署时创建的 Relay 账号，不是 Linux 登录账号。

### 2. 提交任务，看服务端取件

选择 **`1` 新建下载**，粘贴实际文件的 HTTPS 直链，或输入本地 JSON 清单路径。不要粘贴仓库首页、网页预览地址或网盘分享页。源站域名需已在服务器的允许列表内。

看到任务 ID 后，取件由服务端独立执行。可以直接关闭客户端，稍后用同一账号进入 **`3` 查看任务**，输入序号继续跟踪。

在取件进度页输入字母后按回车。**直接按回车只返回菜单，服务端会继续取件。**

| 进度页或任务详情 | 效果 |
|---|---|
| `p` 暂停 | 停止取件，保留已完成文件和可用断点。服务端重启后仍保持暂停 |
| `r` 继续 | 已暂停任务重新排队，沿用原任务 ID |
| `c` 取消 | 确认后停止任务并清理断点、释放缓存引用。保留「已取消」记录，不能继续 |
| `d` 删除 | 确认后删除已暂停、已取消或失败的任务及其断点，移出列表。保留本地副本 |

源站支持 Range、文件长度已知且能验证版本时，会从断点续传。源站不支持、文件版本变化或断点损坏时，只从头取回当前文件。使用这些操作前请同时更新服务端和客户端。

### 3. 取件完成后，下载到本机

任务显示「可下载」时，进入详情按 `1` 下载整个任务。只想下载单个文件时，选择 **`2` 浏览远端文件**，按 `s` 筛选。下载前可按回车使用默认目录，或输入仅本次生效的目录。中断后重新选择同一目录即可续传。

### 菜单与命令行对照

直接运行 `relay` 进入菜单，按 `?` 查看速查表。菜单的**序号**按当前页从 1 开始，刷新后可能变化。终端命令使用**任务 ID**（如 `j_4`）或**文件 ID**（如 `f_8`）。

| 想做什么 | 菜单操作 | 终端命令示例 |
|---|---|---|
| 提交到服务器 | `1` 新建下载 | `relay pull <URL>` |
| 找任务、跟踪进度 | `3` 查看任务，输入序号 | `relay jobs`、`relay status j_4 --watch` |
| 暂停、继续取件 | 任务列表输入 `p 2`、`r 2` | `relay pause j_4`、`relay resume j_4` |
| 取消取件 | 任务列表输入 `c 2` 并确认 | `relay cancel j_4` |
| 删除已暂停、已取消或失败的任务 | 任务列表输入 `d 2` 并确认 | `relay rm j_4` |
| 找远端文件 | `2` 浏览远端文件，按 `s` 筛选 | `relay ls gguf` |
| 下载到本机 | 在对应列表输入 `g 2` 下载本页第 2 条 | `relay get j_4` 或 `relay get f_8` |
| 删除远端文件 | 在文件列表输入 `d 2` 并确认 | `relay rm f_8` |
| 切换账号或下载设置 | `4` 设置 | `relay config` |
| 注销当前会话 | `5` 注销并退出 | `relay logout` |

两个列表都支持 `n` 下一页、`p` 上一页、`h` 首页、`r` 刷新本页、`0` 返回。主菜单按 `0` 退出，会保留已保存的登录会话。

单独输入 `p` 或 `r` 仍然翻页或刷新。要操作任务，请在字母后加本页序号。已经可下载的任务按文件 ID 删除，最后一个远端文件删除后，任务自动移出列表。本地副本会保留。

## 实测截图

**① 服务端取件｜文件源站 → 中转服务器**

在任务详情里看已取字节和取件速度；总大小已知且有有效测速时可看预计剩余时间。此时文件还没有下载到本机。

![任务列表与详情：服务器正在从源站取回文件，显示已取字节、百分比、速度和预计剩余时间](doc/screenshots/server-fetch.png)

**② 本机下载｜中转服务器 → 本机**

取件完成后确认目标目录。此时进度条显示的是本机收到的字节和下载速度。

![客户端确认本地目录后开始分段下载，进度条显示本机下载百分比、速度和剩余时间](doc/screenshots/client-download.png)

> 两张图展示的是同一个文件的不同阶段，速度不能直接对比。任务列表功能需要客户端和服务端都支持对应版本。

## 命令行用法

下面以 Windows PowerShell 为例。macOS / Linux 将 `.\relay.exe` 换成 `./relay`；如果已加入 `PATH`，直接用 `relay`。示例 URL 必须替换为真实文件直链。

```powershell
.\relay.exe login
.\relay.exe pull "https://files.example.org/releases/model.gguf"
.\relay.exe jobs         # 列出任务，查找任务 ID
.\relay.exe status j_1 --watch   # 用 pull 返回的实际任务 ID，按 Ctrl+C 停止跟踪
.\relay.exe get j_1      # 就绪后下载；同目录重试可续传
.\relay.exe ls           # 浏览当前账号已发布的远端文件
```

多文件任务使用 JSON 清单。`path` 是保存到本机时使用的相对路径，`url` 是文件直链；也可附上源站提供的 `sha256`。分卷模型需要把每个分卷都加入清单。

```json
{
  "files": [
    {"path": "weights/model-00001.gguf", "url": "https://files.example.org/model-00001.gguf"},
    {"path": "weights/model-00002.gguf", "url": "https://files.example.org/model-00002.gguf"}
  ]
}
```

把示例域名和文件名换成实际地址，保存为 `manifest.json`，运行 `relay pull --manifest manifest.json --wait`。`--wait` 会等待服务器取件完成后退出，适合脚本。下载到本机时再运行 `relay get <任务 ID>`。更多选项见[完整命令参考](doc/reference.md#命令参考)。

## 常见问题

### 如何提高服务端取件速度

在服务端设置 `RELAY_SOURCE_CONNECTIONS=4`，控制源站到 Relay 的单文件并发连接数。默认值为 `4`，千兆线路可用同一文件对比 `4` 和 `8`，遇到限流可调低，设为 `1` 关闭分段取件。客户端的 `-j` 只控制从 Relay 下载到本机的并发数。

使用包含此功能的服务端版本。Docker Compose 在 `.env` 里修改后执行 `docker compose up -d --wait`。Linux 菜单部署在 `/etc/model-relay/server.env` 里修改后执行 `sudo systemctl restart model-relay`。启动日志的 `source_connections` 显示配置上限，取件日志出现 `源站 Range 并发取件` 表示已启用分段。

分段要求文件大小已知且至少 8 MiB，源站支持字节范围请求，并且有强 ETag 或清单提供的 `sha256`。其他情况会使用单连接。详见[服务端环境变量](doc/reference.md#服务端环境变量)。

### 新建账号后仍提示「用户名或密码不正确」

先用 `relay config --show` 核对**服务器地址和用户名**，或运行 `relay --username demo login` 显式指定账号。服务端对账号不存在和密码不匹配返回同一条提示。

- **Docker Compose**：在原部署目录运行 `docker compose exec relay-server relay-server user list`，确认账号在服务使用的容器里。
- **Linux 原生部署**：查看启动日志，找 `relay-server started` 那一行的 `data_dir`。账号管理命令必须使用这个值，而不是 systemd 的 `WorkingDirectory`，也不是它的父目录。

```bash
sudo journalctl -u model-relay -b --no-pager -g 'relay-server started' -n 1
# 以下用菜单安装的默认路径举例；以启动日志中的 data_dir 为准
sudo relay-server --data-dir /root/data/relay-runtime/data user list
```

如果在错误目录里创建了账号，`user list` 也可能正常显示它，但运行中的服务仍然不知道这个账号。确认数据库后再在同一实例执行 `user add` 或 `user passwd`；不必重启服务，改密会撤销该账号的旧会话。

### 服务正常，但任务提示源站未授权

检查 `RELAY_ALLOWED_SOURCE_HOSTS` 是否包含实际直链及其重定向目标的域名。Docker Compose 修改 `.env` 后重新执行 `docker compose up -d --wait`；systemd 修改环境文件后重启服务。不要为了绕过校验而在公网启用 `RELAY_ALLOW_PRIVATE_SOURCES`。

### 下载中断、会话过期或想换下载目录

会话过期先重新登录，再用原任务和原目录续传。换目标目录通常会重新下载，因为断点文件与目标文件放在一起。`relay get j_1 -j 8 -o 'D:\Downloads'` 可覆盖本次的并发数和目标目录。

## 技术参考

- [完整命令与客户端配置](doc/reference.md#命令参考)
- [服务端环境变量](doc/reference.md#服务端环境变量) · [可选的包目录](doc/reference.md#包目录可选服务端) · [手动部署](doc/reference.md#手动部署服务端)
- [API 摘要](doc/reference.md#api-摘要) · [可靠性与调度](doc/reference.md#可靠性与调度) · [安全设计](doc/reference.md#安全设计)
- [测试与验收](doc/reference.md#测试与验收) · [发布包与构建](doc/reference.md#发布包与构建)

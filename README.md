# Relay Downloader

缓存式**下载文件中转**工具：中转服务器先从上游文件源站把文件完整取回并校验，客户端再通过多个 HTTP Range 请求把缓存拉回本地。适用于任何需要“先中转缓存、再分发下载”的文件场景，不是通用代理，也不是边下边转。

服务端与客户端之间可以使用 **HTTPS**，也可以为了部署方便直接使用 **HTTP 端口**（明文，适合内网/可信网络；公网建议加 TLS）。

本仓库是一个 Rust workspace，三个 crate：

| crate | 产物 | 职责 |
|---|---|---|
| `relay-protocol` | 库 | API 数据类型、清单校验、路径规则、Range 计算、分段位图 |
| `relay-server` | `relay-server` | 登录/会话、任务队列、上游取件与校验、SQLite、鉴权 Range 文件接口、缓存回收 |
| `relay-cli` | `relay` | 首次引导、交互菜单、短命令、多连接分段下载、断点续传、整文件校验 |

```
本地客户端 relay ──HTTPS/443 或 HTTP/端口──► Caddy（可选）──► relay-server ──HTTPS──► 上游文件源站
                                                           │
                                                           ├─ SQLite（账号/会话/任务/文件/对象引用）
                                                           ├─ blobs/（按 SHA-256 去重的缓存对象）
                                                           └─ packages/（可选：按账号/任务/原始路径的可管理副本）
```

## 已实现与边界

已实现首版验收的核心能力：

- 用户名密码登录、Argon2id + 独立盐、随机会话令牌（库中只存摘要）、退出/改密撤销会话、登录限速
- 多文件清单提交（`Idempotency-Key` 幂等、账号隔离、同键异内容 409）、后台取件、摘要与长度校验、按 SHA-256 复用缓存对象
- 就绪后发布不可变清单；`partial` 整任务 409、`removed` 410；文件级逻辑删除、墓碑重复删除 204、跨账号 404
- 授权 Range 文件接口（200/206/416、强 ETag、`Accept-Ranges: bytes`、不压缩、流式读，不整文件入内存）
- 客户端首次引导、菜单、`login/logout/pull/ls/get/rm/status/config`；分段并发、位图断点、同目录临时文件、单写入器、整文件 SHA-256 校验、原子重命名发布、目标冲突不覆盖、同目标单进程锁
- 服务端重启后未完成任务重新排队、已校验文件复用、缺失缓存对象不再可下载
- 缓存配额、磁盘余量、任务/文件数/会话期限限制；上游域名允许列表、DNS 公网地址校验、重定向逐跳复核、连接绑定已验证地址

**未包含**：透明 HTTP/CONNECT 代理、边下边转、P2P、GUI、特定平台仓库适配、上游单文件断点续传。`pull` 只接受单 URL 或显式 JSON 清单；平台仓库需要先解析成固定版本的清单。

## Docker 部署（服务器推荐）

服务器只需 Docker 和 **Docker Compose v2.24+**，不用安装 Rust，也不用克隆仓库。官方镜像支持 Linux `amd64` / `arm64`（Windows/macOS Docker Desktop 请使用 Linux 容器）。客户端仍从 [GitHub Releases](https://github.com/danzhewuju/Relay-Downloader/releases) 下载原生 `relay`。

```bash
mkdir relay-downloader && cd relay-downloader
curl -fsSLO https://raw.githubusercontent.com/danzhewuju/Relay-Downloader/main/compose.yaml
curl -fsSL https://raw.githubusercontent.com/danzhewuju/Relay-Downloader/main/.env.example -o .env
# 编辑 .env，把 RELAY_ALLOWED_SOURCE_HOSTS 改成实际的下载源站域名（多个域名用逗号分隔）
docker compose up -d --wait
# 按提示设置初始密码（至少 8 个字符），无需把账号密码写进 .env
docker compose exec relay-server relay-server user add demo
```

已有仓库时，直接使用 [compose.yaml](compose.yaml)，把 [.env.example](.env.example) 复制为 `.env` 即可。未配置源站允许列表时，服务可以启动，但会拒绝下载任务。

| `.env` 配置 | 默认 | 用途 |
|---|---|---|
| `RELAY_IMAGE` | `ghcr.io/danzhewuju/relay-downloader:latest` | 可换成指定版本的完整镜像引用 |
| `RELAY_BIND_IP` | `127.0.0.1` | 默认只对宿主机开放。可信内网直连时可改为 `0.0.0.0` |
| `RELAY_PORT` | `8080` | 宿主机端口；容器仍监听 `8080` |
| `RELAY_ALLOWED_SOURCE_HOSTS` | 空（全部拒绝） | 下载源站允许列表，例如 `files.example.org,*.cdn.example.org` |
| `RELAY_PACKAGE_DIR` | 未启用 | 设为 `/data/packages`，把可浏览的文件树与缓存一同持久化 |

配额、源站令牌等可直接写进 `.env`，见[服务端环境变量](#服务端环境变量)；Compose 固定 `RELAY_LISTEN` 和 `RELAY_DATA_DIR`，无需配置这两项。公网部署请保持回环绑定，由宿主机上的 Caddy 反代到 `127.0.0.1:8080`（改了宿主机端口时同步修改[反代配置](deploy/Caddyfile)）；HTTP 明文只用于可信网络。

```bash
# 查看运行情况、重置密码
curl -fsS http://127.0.0.1:8080/healthz
docker compose logs -f relay-server
 docker compose exec relay-server relay-server user passwd demo

# 应用 .env 配置，或拉取当前配置对应的新镜像并升级
docker compose up -d --wait
docker compose pull && docker compose up -d --wait
```

SQLite、缓存及 `/data/packages` 都放在 `relay-data` 命名卷中。请在同一目录管理服务，不要用 `docker compose down -v`（会删除数据卷）。想从源码测试镜像时，可运行 `docker build -t relay-downloader:local .`，再在 `.env` 里设 `RELAY_IMAGE=relay-downloader:local` 并启动 Compose。

## 原生二进制部署与客户端使用

### 1. 下载或从源码构建

从 [GitHub Releases](https://github.com/danzhewuju/Relay-Downloader/releases) 下载对应系统和架构的 `relay-client-*`（本地客户端）或 `relay-server-*`（中转服务器），解压即可使用，无需安装 Rust。文件名和架构见[发布打包](#发布打包)。

如需从源码构建，使用当前稳定版 Rust：

```bash
cargo build --locked --release
# 产物：target/release/relay-server、target/release/relay（Windows 带 .exe）
```

### 2. 部署服务器

**Linux 部署菜单**：在解压后的 Linux 服务端包目录，用 root 执行（非 root 用户可在命令前加 `sudo`）：

```bash
bash scripts/deploy-linux.sh
```

首次选 **安装 / 更新**，按提示填写端口（默认 `8080`）、数据根目录（默认 `/root/data/relay-runtime`）和客户端账号。脚本用当前 root 用户运行服务，不新建 Linux 系统用户，也不需要修改 `fstab`；客户端账号仍由 Relay 单独管理。默认允许任意公网 HTTPS 源站，仍禁止私网源站和 HTTP 源站。服务以明文 HTTP 监听，启动前请用防火墙限制来源；公网长期使用建议 HTTPS 或 VPN。

已有标准 root 部署时，直接打开菜单即可管理现有账号和服务。选择更新会沿用现有配置与数据库；**只管理服务时不用重新安装**。菜单支持查看客户端用法、账号列表/添加/改密/删除、看日志、启停、改端口；手动回收缓存前先停止服务。

也可以按下面的手动步骤部署。从 Release 下载时，在解压后的服务端目录执行，把命令中的 `target/release/relay-server` 换成 `./relay-server`。在 macOS 或 Windows 上可直接运行 `./relay-server serve` 或 `.\relay-server.exe serve`，通过命令行参数或下文的环境变量配置，不使用 systemd。

```bash
sudo useradd --system --home /var/lib/model-relay relay
sudo install -d -o relay -g relay /var/lib/model-relay
sudo install -d -o relay -g relay /var/lib/model-relay/data
sudo install -d -o relay -g relay /var/lib/model-relay/packages
sudo install -m755 target/release/relay-server /usr/local/bin/relay-server

# 交互创建账号（不开放自助注册）
sudo -u relay relay-server --data-dir /var/lib/model-relay/data user add demo

sudo install -d /etc/model-relay
sudo install -m640 -o root -g root deploy/server.env.example /etc/model-relay/server.env
sudo editor /etc/model-relay/server.env   # 至少填写 RELAY_ALLOWED_SOURCE_HOSTS
sudo install -m644 deploy/model-relay.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now model-relay
```

**方式 A：直接 HTTP（更简单，明文）**

在 `/etc/model-relay/server.env` 中设置：

```bash
RELAY_LISTEN=0.0.0.0:8080
RELAY_PACKAGE_DIR=/var/lib/model-relay/packages
# 其余见 deploy/server.env.example
```

重启服务、在防火墙放行对应端口，客户端配置 `server = "http://<服务器IP>:8080"` 即可，不需要 Caddy。明文模式会传输会话令牌和文件内容，只建议在可信网络使用。

**方式 B：Caddy + HTTPS（推荐公网）**

保持 `RELAY_LISTEN=127.0.0.1:8080`，然后：

```bash
sudo install -m644 deploy/Caddyfile /etc/caddy/Caddyfile  # 改域名
sudo systemctl reload caddy
```

只把 **443/TCP** 暴露到公网。Caddyfile 已排除 `/v1/files/*` 的压缩，下载字节不会被改写。

`RELAY_PACKAGE_DIR` 可选：设置后服务端会把发布完成的文件按 `<账号>/<任务>/<原始相对路径>` 落到普通目录，方便管理；不设置则只保留内部的 `blobs/` 缓存。详见下文“包目录”。

管理命令：

```bash
relay-server user add demo              # 交互输入初始密码（至少 8 字符）
relay-server user passwd demo           # 重置密码并撤销该账号全部会话
relay-server user list
relay-server user delete demo
relay-server gc                         # 立即回收无引用缓存对象
```

### 3. 客户端

直接运行 `relay` 进入首次引导：服务器地址（`https://…` 或 `http://IP:端口`）→ 用户名 → 隐藏输入密码 → 默认下载目录；并发与分段使用默认值（16 路、4 MB）。之后再次运行 `relay` 就是菜单：新建下载 / 浏览远端文件 / 查看任务 / 设置 / 退出。

选择「查看任务」，会按最新在前列出当前账号的任务，可按序号查看详情，不用记任务 ID。选中进行中的任务会自动刷新**服务端取件**速度；总大小已知时还显示百分比，测速有效时显示预计剩余时间。按回车返回列表不会取消服务端任务。任务就绪后可选择下载到本机，此时进度条显示的是**本机下载**速度和预计剩余时间。任务列表需要同时升级客户端与服务端。

偏好命令行时：

```powershell
relay login
relay pull "https://files.example.org/releases/v1/archive.tar.zst"
relay status j_17
relay get j_17                 # 同目录再次执行即续传
relay get f_42 -j 8 -o 'D:\Temp'
relay ls archive
relay rm f_42 f_43             # 默认询问，默认否
relay config
relay logout
```

使用 HTTP 部署时，把服务器地址写成 `http://<IP>:8080` 即可；首次连接会提示明文传输风险。

多文件清单（每个文件必须有 `path` 与 `url`，可附 `sha256`；版本化仓库请用固定版本链接）：

```json
{
  "files": [
    {"path": "metadata.json", "url": "https://files.example.org/revisions/abc123/metadata.json"},
    {"path": "data/archive-00001.bin", "url": "https://files.example.org/revisions/abc123/data/archive-00001.bin"}
  ]
}
```

```bash
relay pull --manifest download-source.json
relay pull --manifest download-source.json --wait   # 等待服务端取件完成，可继续选择现在下载
```

## 命令参考

| 命令 | 说明 |
|---|---|
| `relay` | 交互菜单；首次运行引导配置 |
| `relay login` / `relay logout` | 登录并保存会话 / 撤销服务端会话并删除本地凭据 |
| `relay pull <url>` | 提交单文件任务，返回 `j_…` |
| `relay pull --manifest <file> [--wait]` | 提交多文件任务；`--wait` 等待服务端取件 |
| `relay status j_17` | 服务端取件进度与逐文件状态 |
| `relay ls [关键词] [--limit N] [--all]` | 列出当前账号已发布且未删除的远端文件 |
| `relay get j_17` | 下载整个就绪任务（`partial` 时提示并可选下载剩余文件） |
| `relay get f_42` | 仅下载一个文件 |
| `relay get … -j 8 -o D:\Temp --single-stream --force-lock` | 本次覆盖并发/目录；单流降级；接管遗留锁 |
| `relay rm f_42 [--yes]` | 预览后删除远端文件记录，不删除本地副本 |
| `relay config [--show]` | 显示配置文件路径并在交互模式修改 |

`-j/--jobs`、`-o/--out` 只影响本次运行。`--single-stream` 用于中间层忽略 Range（返回 200）时明确改为单流；默认情况下分段任务遇到 200 会停止并给出提示，绝不会把整个响应写到错误偏移。

退出码：`0` 成功；`1` 有任何文件未完成或操作失败。

## 配置

| 系统 | 默认位置 | 会话保存位置 |
|---|---|---|
| Windows | `%APPDATA%\ModelRelay\config.toml` | Windows 凭据管理器 |
| macOS | `~/Library/Application Support/ModelRelay/config.toml` | 钥匙串（`security`） |
| Linux | `$XDG_CONFIG_HOME/model-relay/config.toml`，否则 `~/.config/model-relay/config.toml` | Secret Service（`secret-tool`）；不可用时仅进程内存 |

```toml
server = "https://relay.example.org"   # 也可以写 http://IP:8080
username = "demo"
download_dir = 'D:\Downloads'
jobs = 16
chunk_mb = 4
```

优先级：**本次命令行参数 > 用户配置 > 内置默认值**。会话令牌不写入 TOML；没有可用凭据库时不会退化为明文文件，而只在当前交互进程内存中保留。`--config <路径>` 可临时指定配置文件。

### 服务端环境变量

| 变量 | 默认 | 说明 |
|---|---|---|
| `RELAY_LISTEN` | `127.0.0.1:8080` | 监听地址，由 Caddy 反代 |
| `RELAY_DATA_DIR` | `./relay-data` | SQLite 与 `blobs/`、`tmp/` 根目录 |
| `RELAY_ALLOWED_SOURCE_HOSTS` | 空（全部拒绝） | 逗号分隔；支持 `*`、`*.example.com` |
| `RELAY_ALLOW_PRIVATE_SOURCES` | `false` | **仅本地验收**：允许 http 与私网地址 |
| `RELAY_ALLOW_HTTP_SOURCES` | `false` | 允许允许列表内的明文 http 源站；完整性依赖清单 `sha256` |
| `RELAY_MAX_JOB_BYTES` | 200 GiB | 单任务字节上限 |
| `RELAY_MAX_CACHE_BYTES` | 1 TiB | 缓存对象总大小上限 |
| `RELAY_MAX_JOBS_IN_FLIGHT` | `2` | 同时取件的任务数 |
| `RELAY_MAX_FILES_PER_JOB` | `5000` | 单清单文件数上限 |
| `RELAY_MAX_ACTIVE_DOWNLOADS` | `64` | 同时流式读取文件的响应数上限 |
| `RELAY_SESSION_TTL_SECONDS` | 30 天 | 会话有效期 |
| `RELAY_MIN_FREE_BYTES` | 1 GiB | 取件时保留的磁盘余量 |
| `RELAY_PACKAGE_DIR` | 空（关闭） | 可选的包目录：按账号/任务/原始路径存放已发布文件 |
| `RELAY_SOURCE_TOKENS` | 空 | `host=token,...`，只随同源请求发送，不跨重定向转发 |

### 包目录（可选，服务端）

设置 `RELAY_PACKAGE_DIR`（或启动参数 `--package-dir`）后，任务发布为 `ready` 时会在普通目录里再呈现一份可管理的文件树：

```
<RELAY_PACKAGE_DIR>/<用户ID>_<用户名>/j_<任务ID>/<清单中的相对路径>
# 例如 /var/lib/model-relay/packages/1_demo/j_17/data/archive-00001.bin
```

- 包目录与内部 `blobs/` 位于同一文件系统时使用**硬链接**，不会重复占用空间；跨文件系统时自动退化为复制（会额外占用空间，日志会提示）。
- 硬链接与缓存共享同一份字节，**不要直接编辑包目录里的文件**（修改会影响缓存校验）；读取、备份、移动（同文件系统内）没问题。
- 删除远端文件记录时同步移除包目录中的对应文件；任务内文件全部删除后清理该任务目录；管理员删除账号时清理该账号目录。
- 服务启动时会为已有的 `ready` 任务补齐包目录；关闭该配置不会删除已经生成的包目录，但之后不再新增或更新。
- 若把包目录放到 `/var/lib/model-relay` 之外，需要同步把该路径加入 systemd 单元的 `ReadWritePaths`。
- 包目录按账号和任务隔离；相对路径经过清单安全校验，用户名只用于目录展示且带用户 ID 前缀，不能借此逃逸根目录。
- 客户端本地下载目录仍由 `download_dir` / `-o` 控制，与服务端包目录互不影响。

## API 摘要

除 `POST /v1/auth/login` 与 `GET /healthz` 外均需 `Authorization: Bearer <token>`。ID 不是访问凭据：访问他人或不存在资源统一 404。

| 接口 | 行为 |
|---|---|
| `POST /v1/auth/login` | 用户名密码 → 令牌与到期时间；错号错密同样提示，按来源+账号限速 |
| `POST /v1/auth/logout` | 撤销当前会话，`204` |
| `GET /v1/files?cursor=&limit=&q=` | 按缓存时间与文件 ID 稳定倒序、游标分页；只列已发布且未删除文件 |
| `DELETE /v1/files/{id}` | 删除一条文件记录；重复删除 204；未知/他人 404；所属任务转 `partial` 或 `removed` |
| `POST /v1/jobs` | 清单 → `202 {job_id,status}`；`Idempotency-Key` 按账号隔离 |
| `GET /v1/jobs?cursor=&limit=` | 只列当前账号的任务，提交顺序倒序；返回状态、首个文件路径、文件数、字节进度和 `next_cursor`；默认 50 条，每页最多 100 条 |
| `GET /v1/jobs/{id}` | 状态、已取字节、逐文件进度与可读错误；未知总长用 `null` |
| `GET /v1/jobs/{id}/manifest` | 仅 `ready`；`partial` 409、`removed` 410、失败 409 |
| `GET /v1/files/{id}/meta` | 所属清单、相对路径、长度、SHA-256（`partial` 时仍有效） |
| `HEAD /v1/files/{id}` | `Content-Length`、`Accept-Ranges`、强 `ETag`（引号包 SHA-256） |
| `GET /v1/files/{id}` | 无 Range 200；单区间 206 精确 `Content-Range`；不可满足 416 `bytes */N` |

错误体统一为 `{"error":{"code":"…","message":"…"}}`。登录成功响应中的令牌只在创建时返回一次，数据库保存其 SHA-256 摘要。

## 可靠性与调度

**服务端取件**：任务状态 `queued → fetching → verifying → ready`，不可恢复错误或重试耗尽进入 `failed` 并保留原因。每个文件写临时对象并流式计算 SHA-256；源站声明摘要时比对，已知长度时核对字节数；`fsync` 后原子改名进缓存，再以数据库事务发布就绪清单。按最终摘要复用磁盘对象，不按 URL 推测内容不变。服务重启时未完成任务重新排队，已校验文件保留，正在取的那个文件从头取。

**本地下载**：默认每个任务 16 路并发、每段 4 MB（十进制），文件顺序处理，因此同一清单内共享这 16 路上限。所有 worker 通过有界队列把 `(偏移, 字节)` 交给唯一写入器；临时文件 `.relay-part`、位图 `.relay-part.state`、锁 `.relay-part.lock` 与目标同目录。检查点先 `fsync` 临时文件再原子替换位图；崩溃最多重下上个检查点后的分段。启动时核对清单 ID、摘要、长度、段大小与文件大小，不匹配则隔离旧进度从零开始。全部分段到齐后顺序读取临时文件校验 SHA-256，一致才在同一卷内重命名发布；目标已存在时按摘要判断跳过或报告冲突，绝不覆盖不同内容。

**服务端**：SQLite 使用 WAL；HTTP 处理器只提交任务，后台按信号量取件；文件响应按偏移流式读取。逻辑删除立即隐藏并释放对象引用，磁盘回收有 5 分钟宽限且跳过仍被读取的对象，失败由周期任务重试，不会复活逻辑记录。

**并发说明**：客户端下载强制 HTTP/1.1 连接池（`pool_max_idle_per_host = jobs`），每个并发分段请求独占一条活动连接，避免 HTTP/2 多路复用掩盖“单连接慢、多连接才快”的线路问题。服务端取件不走同一限制。

## 安全设计

- 传输：`relay-server` 本身同时支持 HTTP 与 HTTPS（HTTPS 可由 Caddy 等在前面终结）。HTTP 模式会明文传输会话令牌与文件内容，客户端首次连接会给出警告，只应在可信网络使用；公网建议保持 HTTPS。
- 密码 Argon2id + 每账号独立随机盐；登录失败按来源+账号滑动窗口限速；未知账号也执行一次真实哈希，避免账号枚举时序差异。
- 会话令牌 256 位随机、库中只存 SHA-256 摘要、可过期/可撤销；改密撤销全部会话。日志不记录登录体、密码、令牌。
- 源站策略：默认拒绝所有源；默认只接受 HTTPS，`RELAY_ALLOW_HTTP_SOURCES=true` 可放行允许列表内的明文 http（完整性依赖清单中的 `sha256`）；允许列表、DNS 公网地址绑定、逐跳重定向校验、禁止回环/私网/链路本地/云元数据/NAT64/6to4 地址等规则不变。日志中的源站 URL 去掉查询串（签名参数）。
- 路径：只接受规范化相对路径，拒绝 `..`、绝对路径、盘符、Windows 保留名、非法字符、大小写折叠重名与文件/目录冲突；客户端写入前再校验并检查符号链接/目录联接逃逸；内部缓存使用对象名，可选包目录在再次校验相对路径并确认根目录包含关系后，才按原始路径创建硬链接或副本。
- 配额：任务/文件数/缓存总量/取件并发/磁盘余量；超限拒绝新任务或中止取件并给出原因。

> `RELAY_ALLOW_PRIVATE_SOURCES=1` 与 `http://127.0.0.1` 仅用于本地验收，生产环境不要启用；`RELAY_ALLOW_HTTP_SOURCES` 只建议在可信网络或已确认源站可信时开启。

## 测试与验收

```bash
cargo test                 # 协议/服务端/客户端单元与集成测试
```

Windows 本地端到端（需要 Python 与 PowerShell 7，使用临时目录和本地源站）：

```powershell
pwsh -File scripts/e2e-local.ps1
```

脚本覆盖：创建账号 → API 登录并写入系统凭据 → `ls` 空列表 → `pull --manifest`（含中文路径）→ `status` → `get` 并校验三份文件 SHA-256 → 校验服务端包目录 → 单文件 `get` → `ls` 过滤 → `rm --yes`（包目录同步移除、本地副本保留）→ `logout` → 匿名访问被拒。

**用 aria2 做独立兼容性检查**：

```bash
TOKEN=$(curl -s -X POST https://relay.example.org/v1/auth/login \
  -H 'content-type: application/json' \
  -d '{"username":"demo","password":"***"}' | jq -r .token)
relay ls    # 找到大于 4 GiB 文件的 f_…
aria2c -x16 -s16 -k1M --header="Authorization: Bearer $TOKEN" \
  "https://relay.example.org/v1/files/f_42" -o archive.bin
sha256sum archive.bin   # 与 relay ls / 清单中的 SHA-256 对照
```

## 实现说明与已知边界

- SQLite 驱动使用 `rusqlite`（同步、每次操作独立连接、WAL）而非 `sqlx`；对外行为与数据结构不变，单实例部署下更简单。
- 管理员命令与 `serve` 共用一个二进制（`relay-server user add` 等），未另做独立管理工具。
- macOS 使用系统 `security` 命令访问钥匙串，Linux 使用 `secret-tool`；两者都是平台自带工具，找不到时退化为仅进程内存会话。
- 源站令牌通过 `RELAY_SOURCE_TOKENS` 配置，仅同源发送；没有面向多租户的源站令牌管理界面。
- 包目录是普通文件树，硬链接与内部缓存共享字节；同一文件系统下不额外占用空间，跨文件系统回退为复制。若包目录中的文件被直接修改，会影响缓存校验，管理时应只读或移动，不要编辑。
- 客户端下载中若会话过期，会报错并保留断点；重新 `relay login` 后重跑同一条 `get` 即续传，不会在下载线程里弹密码。
- 多文件清单按文件顺序下载；`jobs` 是同一时刻的活动 Range 请求上限，因此总并发不会超过设定值，但不会同时推进多个文件。
- 目标卷上的大小写折叠冲突会被拒绝并指出条目；Unicode NFC/NFD 归一化冲突首版只做大小写检查，极少数非 NFC 文件名可能在 macOS 上冲突，发布前建议统一文件名。

## 发布打包

一个 GitHub Release 同时包含 **Client**（`relay`）和 **Server**（`relay-server`），每个系统和架构各有两个独立压缩包：

| 系统 | 架构 | 下载文件示例（Client / Server） |
|---|---|---|
| Linux（glibc，在 Ubuntu 22.04 构建） | x86_64、arm64 | `relay-client-linux-x86_64.tar.gz` / `relay-server-linux-x86_64.tar.gz` |
| macOS | Apple Silicon（arm64）、Intel（x86_64） | `relay-client-macos-arm64.tar.gz` / `relay-server-macos-arm64.tar.gz` |
| Windows | x86_64（x64） | `relay-client-windows-x86_64.zip` / `relay-server-windows-x86_64.zip` |

所有包均含许可证；Linux 服务端包还包含[部署菜单脚本](scripts/deploy-linux.sh)和 systemd、Caddy、环境变量配置示例。附件 `SHA256SUMS.txt` 列出所有压缩包的 SHA-256。客户端不需要 Rust、WSL、Docker 或额外脚本。

**维护者发布步骤**：把包含[发布工作流](.github/workflows/release.yml)的完整代码合入默认分支，然后发布 GitHub Release（草稿或只推送 Git 标签不会触发）。请使用 `vX.Y.Z` / `vX.Y.Z-rc.N` 这类兼容 Docker 的标签，并指向包含工作流及完整源码的提交。各平台测试和编译通过后，原有的 10 个压缩包和校验清单仍会附到 Release；同时构建并测试服务器镜像，将 Linux `amd64` / `arm64` 发布到 `ghcr.io/danzhewuju/relay-downloader:<Release 标签>`。只有 GitHub 标为最新的正式 Release 才更新 `latest`；预发布只有自己的版本标签。

镜像从包含 Docker 配置的首个成功 Release 起可用。首次发布后，请在 GitHub Packages 中确认容器包为 **Public**，这样部署端无需登录即可拉取；若保留为 Private，部署端须先用具备 `read:packages` 权限的令牌执行 `docker login ghcr.io`。无需单独配置 CI 推送密钥，工作流使用 GitHub 自带的 `GITHUB_TOKEN`。发布页面可能先于附件或镜像出现，可在 Actions 查看进度。手动运行 **Build release** 会构建压缩包和镜像、运行 Compose 冒烟测试，但不上传 Release 附件或推送镜像。

## 目录结构

```
crates/relay-protocol/   共享类型、路径/清单校验、Range 与分段规划
crates/relay-server/     服务端（lib + bin）、SQLite、取件、GC、集成测试
crates/relay-cli/        客户端（lib + bin）、配置、凭据、API、下载引擎、测试
deploy/                  Caddyfile、systemd unit、环境变量示例
scripts/deploy-linux.sh  Linux 交互式部署与运维菜单
scripts/e2e-local.ps1    本地端到端验收
```

本地设计文档保留在 `doc/model-relay-design.md`，已加入 `.gitignore`，不会提交到版本库。

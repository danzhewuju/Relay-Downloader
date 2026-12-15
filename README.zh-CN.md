<h1 align="center">Relay Downloader</h1>

<p align="center"><strong>让服务器先取回大文件，等你方便时再下载到本机。</strong></p>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong> · <a href="README.ja.md">日本語</a> · <a href="README.es.md">Español</a>
</p>

<p align="center">
  <a href="https://github.com/danzhewuju/Relay-Downloader/releases"><strong>下载发布包</strong></a> · <a href="#首次下载">快速上手</a> · <a href="#部署服务端">部署服务端</a> · <a href="LICENSE">MIT 许可证</a>
</p>

![客户端下载 20.1 GiB 的模型文件，显示本机下载进度、速度和剩余时间](doc/screenshots/client-download.png)

把 HTTPS 文件直链或 JSON 文件清单交给自己的 Relay 服务器，合上电脑也不影响取件。等服务器缓存好整个任务后，客户端再通过多连接分段下载，逐个文件校验 SHA-256。

## 首次下载

准备好 Relay 服务器地址和账号。如果还没有，请先[部署服务端](#部署服务端)。

按系统和处理器选择客户端，解压后在该目录打开终端，运行对应命令。

| 系统 | 下载客户端 | 启动命令 |
| :--- | :--- | :--- |
| Windows | [x64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-windows-x86_64.zip) | `.\relay.exe` |
| macOS | [Apple 芯片](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-macos-arm64.tar.gz) · [Intel](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-macos-x86_64.tar.gz) | `./relay` |
| Linux | [x64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-linux-x86_64.tar.gz) · [ARM64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-linux-arm64.tar.gz) | `./relay` |

首次运行时，按提示输入服务器地址、Relay 用户名、本地下载目录和密码。

1. **提交任务**：选 `1` 新建下载，粘贴文件直链，不要用网页预览地址。
2. **查看进度**：选 `3` 查看任务，输入序号打开详情。退出客户端后，服务端仍会继续取件。
3. **下载到本机**：任务显示「可下载」时，在详情页按 `1` 并确认目录。中断后选择同一任务和目录即可续传。

### 命令行

将 `relay` 加入 `PATH` 后，把下面的示例地址换成实际文件直链，`j_1` 换成 `pull` 返回的任务 ID。

```sh
relay login
relay pull "https://files.example.org/model.gguf" --wait
relay get j_1
```

**`pull --wait` 只等待服务端取件完成。** 执行 `get` 才会保存到本机。只需要其中一个文件时，先用 `relay ls` 查文件 ID，再用实际 ID 执行 `relay get f_8`。

## 部署服务端

在 Linux（x64 或 ARM64）服务器上准备 Docker Compose **2.24+**，并预留足够缓存整个任务的磁盘空间。

```sh
git clone https://github.com/danzhewuju/Relay-Downloader.git
cd Relay-Downloader
cp .env.example .env
```

编辑 `.env`，将 `RELAY_ALLOWED_SOURCE_HOSTS` 设为实际源站和重定向目标的域名。多个域名用逗号分隔，例如 `files.example.org,cdn.example.org`。然后启动服务，为示例账号 `demo` 设置密码：

```sh
docker compose up -d --wait
docker compose exec relay-server relay-server user add demo
```

在服务器本机可连接 `http://127.0.0.1:8080`。远程连接请用 [Caddy + HTTPS](deploy/Caddyfile) 或 SSH 隧道，**不要把 8080 端口暴露到公网**。

---

[服务端取件截图](doc/screenshots/server-fetch.png) · [部署与排障指南](doc/guide.zh-CN.md) · [技术参考](doc/reference.md)

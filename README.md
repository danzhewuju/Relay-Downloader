<h1 align="center">Relay Downloader</h1>

<p align="center"><strong>Let your server fetch large files. Download them when you’re ready.</strong></p>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.ja.md">日本語</a> · <a href="README.es.md">Español</a>
</p>

<p align="center">
  <a href="https://github.com/danzhewuju/Relay-Downloader/releases"><strong>Download</strong></a> · <a href="#first-download">Quick start</a> · <a href="#server-setup">Server setup</a> · <a href="LICENSE">MIT License</a>
</p>

![Relay downloading a 20.1 GiB model file to a local drive, with speed and time remaining](doc/screenshots/client-download.png)

Send a direct HTTPS link or a JSON list of files to your own Relay server. You can close your laptop while the server fetches and caches the entire job. Once it’s ready, the client downloads in parallel chunks and verifies each file with SHA-256.

## First download

You’ll need a Relay server URL and account. If you don’t have one, [set up a server](#server-setup) first.

Download the client for your computer, extract the archive and run the command from that folder.

| Platform | Client download | Run |
| :--- | :--- | :--- |
| Windows | [x64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-windows-x86_64.zip) | `.\relay.exe` |
| macOS | [Apple silicon](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-macos-arm64.tar.gz) · [Intel](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-macos-x86_64.tar.gz) | `./relay` |
| Linux | [x64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-linux-x86_64.tar.gz) · [ARM64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-linux-arm64.tar.gz) | `./relay` |

The menu is in Chinese. Enter the server URL, Relay username, download folder and password when prompted.

1. **Submit** — Choose `1` (新建下载) and paste a direct file URL, not a preview page.
2. **Check progress** — Choose `3` (查看任务) and open your job. The server keeps working if you leave.
3. **Download** — When the job shows `可下载` (ready), press `1` and confirm the folder. To resume, select the same job and folder again.

### Command line

With `relay` on your `PATH`, replace the example URL with your own and `j_1` with the job ID printed by `pull`.

```sh
relay login
relay pull "https://files.example.org/model.gguf" --wait
relay get j_1
```

**`pull --wait` waits for the server only.** `get` saves the files to your computer. For a single file from a larger job, run `relay ls` and then `relay get f_8` with the file ID you found.

## Server setup

On Linux (x64 or ARM64), use Docker Compose **2.24+** and reserve enough disk space for the entire job.

```sh
git clone https://github.com/danzhewuju/Relay-Downloader.git
cd Relay-Downloader
cp .env.example .env
```

In `.env`, set `RELAY_ALLOWED_SOURCE_HOSTS` to the source hostnames, including any redirect destinations. Separate them with commas, e.g. `files.example.org,cdn.example.org`. Then start Relay and choose a password for the example account `demo`:

```sh
docker compose up -d --wait
docker compose exec relay-server relay-server user add demo
```

Connect locally at `http://127.0.0.1:8080`. For remote access, use [Caddy with HTTPS](deploy/Caddyfile) or an SSH tunnel. **Do not expose port 8080 to the internet.**

---

[Server progress screenshot](doc/screenshots/server-fetch.png) · [Deployment & troubleshooting (中文)](doc/guide.zh-CN.md) · [Technical reference (中文)](doc/reference.md)

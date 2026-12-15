<h1 align="center">Relay Downloader</h1>

<p align="center"><strong>大きなファイルはサーバーが先に取得。手元の PC には好きなときにダウンロード。</strong></p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <strong>日本語</strong> · <a href="README.es.md">Español</a>
</p>

<p align="center">
  <a href="https://github.com/danzhewuju/Relay-Downloader/releases"><strong>ダウンロード</strong></a> · <a href="#初めてのダウンロード">使い方</a> · <a href="#サーバーのセットアップ">サーバーの設定</a> · <a href="LICENSE">MIT ライセンス</a>
</p>

![20.1 GiB のモデルファイルを PC にダウンロード中。進捗、転送速度、残り時間を表示](doc/screenshots/client-download.png)

ファイルの HTTPS 直リンクか、ファイル一覧を記載した JSON を自分の Relay サーバーに送ります。PC を閉じても、サーバーは取得を続けます。ジョブ全体のキャッシュが完了すると、クライアントで分割並列ダウンロードができ、ファイルごとに SHA-256 が検証されます。

## 初めてのダウンロード

Relay サーバーの URL とアカウントが必要です。まだない場合は、先に[サーバーをセットアップ](#サーバーのセットアップ)してください。

お使いの環境に合うクライアントをダウンロードし、展開先のフォルダーで次のコマンドを実行します。

| OS | クライアント | 起動コマンド |
| :--- | :--- | :--- |
| Windows | [x64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-windows-x86_64.zip) | `.\relay.exe` |
| macOS | [Apple シリコン](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-macos-arm64.tar.gz) · [Intel](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-macos-x86_64.tar.gz) | `./relay` |
| Linux | [x64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-linux-x86_64.tar.gz) · [ARM64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-linux-arm64.tar.gz) | `./relay` |

メニューは中国語です。初回はサーバーの URL、Relay のユーザー名、保存先フォルダー、パスワードの順に入力します。

1. **登録する** — `1`（新建下载）を選び、プレビュー画面ではなくファイルの直リンクを貼り付けます。
2. **進捗を確認する** — `3`（查看任务）からジョブを開きます。クライアントを終了しても取得は続きます。
3. **PC に保存する** — `可下载`（ダウンロード可能）と表示されたら、詳細画面で `1` を押して保存先を確認します。中断した場合は同じジョブと保存先を選ぶと再開できます。

### コマンドライン

`relay` に `PATH` が通っている場合の例です。URL は実際の直リンクに、`j_1` は `pull` が返したジョブ ID に置き換えてください。

```sh
relay login
relay pull "https://files.example.org/model.gguf" --wait
relay get j_1
```

**`pull --wait` はサーバーでの取得完了を待つだけです。** PC への保存には `get` を使います。個別のファイルを取得するには、`relay ls` でファイル ID を調べ、`relay get f_8` の `f_8` をその ID に置き換えます。

## サーバーのセットアップ

Linux（x64 または ARM64）で Docker Compose **2.24 以上**を用意し、ジョブ全体を保存できるディスク容量を確保します。

```sh
git clone https://github.com/danzhewuju/Relay-Downloader.git
cd Relay-Downloader
cp .env.example .env
```

`.env` の `RELAY_ALLOWED_SOURCE_HOSTS` に、配信元とリダイレクト先のホスト名をカンマ区切りで指定します（例：`files.example.org,cdn.example.org`）。次にサーバーを起動し、サンプルアカウント `demo` のパスワードを設定します。

```sh
docker compose up -d --wait
docker compose exec relay-server relay-server user add demo
```

サーバー上では `http://127.0.0.1:8080` に接続できます。外部からは [Caddy 経由の HTTPS](deploy/Caddyfile) または SSH トンネルを使い、**ポート 8080 をインターネットに公開しないでください。**

---

[サーバーの取得画面](doc/screenshots/server-fetch.png) · [導入とトラブルシューティング（中国語）](doc/guide.zh-CN.md) · [技術リファレンス（中国語）](doc/reference.md)

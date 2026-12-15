<h1 align="center">Relay Downloader</h1>

<p align="center"><strong>Tu servidor se encarga de los archivos grandes. Descárgalos a tu equipo cuando quieras.</strong></p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.ja.md">日本語</a> · <strong>Español</strong>
</p>

<p align="center">
  <a href="https://github.com/danzhewuju/Relay-Downloader/releases"><strong>Descargas</strong></a> · <a href="#primera-descarga">Inicio rápido</a> · <a href="#configurar-el-servidor">Configurar el servidor</a> · <a href="LICENSE">Licencia MIT</a>
</p>

![Descarga de un modelo de 20,1 GiB al equipo local con la velocidad y el tiempo restante](doc/screenshots/client-download.png)

Envía un enlace HTTPS directo o una lista de archivos en formato JSON a tu propio servidor Relay. Puedes apagar el equipo mientras el servidor obtiene los archivos. Cuando todos estén en caché, el cliente los descargará por partes en paralelo y comprobará el SHA-256 de cada archivo.

## Primera descarga

Necesitas la URL de un servidor Relay y una cuenta. Si aún no las tienes, [configura el servidor](#configurar-el-servidor) primero.

Descarga el cliente para tu equipo, descomprime el archivo y ejecuta el comando desde esa carpeta.

| Sistema | Descargar cliente | Comando |
| :--- | :--- | :--- |
| Windows | [x64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-windows-x86_64.zip) | `.\relay.exe` |
| macOS | [Chip de Apple](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-macos-arm64.tar.gz) · [Intel](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-macos-x86_64.tar.gz) | `./relay` |
| Linux | [x64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-linux-x86_64.tar.gz) · [ARM64](https://github.com/danzhewuju/Relay-Downloader/releases/latest/download/relay-client-linux-arm64.tar.gz) | `./relay` |

El menú está en chino. Introduce la URL del servidor, tu nombre de usuario de Relay, la carpeta de destino y la contraseña, en ese orden.

1. **Enviar** — Elige `1` (新建下载) y pega el enlace directo al archivo, no el de la página de vista previa.
2. **Ver el progreso** — Elige `3` (查看任务) y abre la tarea. El servidor sigue trabajando aunque cierres el cliente.
3. **Descargar** — Cuando aparezca `可下载` (listo para descargar), pulsa `1` en los detalles de la tarea y confirma la carpeta. Para reanudar la descarga, elige la misma tarea y la misma carpeta.

### Línea de comandos

Si `relay` está en tu `PATH`, sustituye la URL de ejemplo por el enlace directo y `j_1` por el ID de tarea que devuelve `pull`.

```sh
relay login
relay pull "https://files.example.org/model.gguf" --wait
relay get j_1
```

**`pull --wait` solo espera a que el servidor termine.** Usa `get` para guardar los archivos en tu equipo. Si solo necesitas uno, busca su ID con `relay ls` y sustituye `f_8` por ese ID en `relay get f_8`.

## Configurar el servidor

En Linux (x64 o ARM64), usa Docker Compose **2.24 o posterior** y reserva espacio en disco para todos los archivos de la tarea.

```sh
git clone https://github.com/danzhewuju/Relay-Downloader.git
cd Relay-Downloader
cp .env.example .env
```

En `.env`, asigna a `RELAY_ALLOWED_SOURCE_HOSTS` los nombres de los servidores de origen y de destino de las redirecciones, separados por comas. Por ejemplo: `files.example.org,cdn.example.org`. Inicia Relay y elige una contraseña para la cuenta de ejemplo `demo`:

```sh
docker compose up -d --wait
docker compose exec relay-server relay-server user add demo
```

En el propio servidor puedes conectarte a `http://127.0.0.1:8080`. Para el acceso remoto, usa [Caddy con HTTPS](deploy/Caddyfile) o un túnel SSH. **No expongas el puerto 8080 a internet.**

---

[Captura del progreso en el servidor](doc/screenshots/server-fetch.png) · [Guía de instalación y solución de problemas (en chino)](doc/guide.zh-CN.md) · [Referencia técnica (en chino)](doc/reference.md)

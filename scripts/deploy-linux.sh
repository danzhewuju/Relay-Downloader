#!/usr/bin/env bash
# Install and manage Relay Downloader on Linux with systemd.
set -u -o pipefail
umask u=rwx,g=,o=

service=model-relay.service
config=/etc/model-relay/server.env
unit=/etc/systemd/system/$service
binary=/usr/local/bin/relay-server
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd) || exit 1

warn() { printf '提示：%s\n' "$*" >&2; }
usage() { printf '%s\n' '用法：bash scripts/deploy-linux.sh（在 Linux 上以 root 运行）'; }

ask() {
    local answer
    read -r -p "$1${2:+ [$2]}：" answer || return 1
    printf '%s' "${answer:-${2:-}}"
}

# Read data, never source a systemd EnvironmentFile as shell code.
read_setting() {
    local line value=''
    if [[ -f $config ]]; then
        while IFS= read -r line || [[ -n $line ]]; do
            line=${line%$'\r'}
            if [[ $line == "$1="* ]]; then value=${line#*=}; fi
        done < "$config"
    fi
    case $value in
        \"*\") value=${value:1:-1} ;;
        \'*\') value=${value:1:-1} ;;
    esac
    printf '%s' "$value"
}

load_config() {
    listen=$(read_setting RELAY_LISTEN)
    data=$(read_setting RELAY_DATA_DIR)
    packages=$(read_setting RELAY_PACKAGE_DIR)
}

installed() {
    [[ $(systemctl show "$service" -p LoadState --value) == loaded ]]
}

# Refuse custom service/user setups rather than modifying a different database.
standard_root_service() {
    local user execstart envfiles
    user=$(systemctl show "$service" -p User --value) || return 1
    execstart=$(systemctl show "$service" -p ExecStart --value) || return 1
    envfiles=$(systemctl show "$service" -p EnvironmentFiles --value) || return 1
    if [[ $user != '' && $user != root && $user != 0 ]] ||
       [[ $execstart != *"argv[]=$binary serve ;"* ]] ||
       [[ $envfiles != "$config (ignore_errors=no)" && $envfiles != "$config (ignore_errors=yes)" ]]; then
        warn '此服务不是标准 root 部署。不会改动现有服务或账号；可继续使用状态和日志菜单。'
        return 1
    fi
}

relay_admin() {
    local args=(--data-dir "$data")
    [[ -z $packages ]] || args+=(--package-dir "$packages")
    "$binary" "${args[@]}" "$@"
}

check_admin() {
    installed && standard_root_service && [[ -x $binary && $data == /* && -f $data/relay.sqlite3 ]] && return 0
    warn '无法确认现有数据库；请先安装服务，或检查服务配置和数据路径。'
    return 1
}

valid_port() {
    [[ $1 =~ ^[1-9][0-9]{3,4}$ ]] && (( $1 >= 1024 && $1 <= 65535 ))
}

update_binary() {
    local src=$1 staged
    [[ ! $src -ef $binary ]] || return 0
    staged=$(mktemp -- "${binary}.new.XXXXXX") || return 1
    if ! install -m 755 -- "$src" "$staged" || ! mv -fT -- "$staged" "$binary"; then
        rm -f -- "$staged"
        return 1
    fi
}

source_binary() {
    local candidate
    for candidate in "$script_dir/../relay-server" "$script_dir/relay-server" "$binary"; do
        if [[ -x $candidate && -f $candidate ]]; then
            printf '%s' "$candidate"
            return 0
        fi
    done
    warn '找不到 relay-server。请从解压后的 Linux 服务端包运行。'
    return 1
}

status() { systemctl --no-pager -l status "$service"; }
logs() { journalctl -u "$service" -n 50 --no-pager -l; }

client_help() {
    load_config
    if [[ -z $listen ]]; then warn '请先部署服务。'; return 1; fi
    printf '\n监听地址：%s\n数据目录：%s\n配置：%s\n' "$listen" "$data" "$config"
    if [[ $listen == 0.0.0.0:* ]]; then
        printf 'Windows：解压客户端包并运行 .\\relay.exe，地址填 http://服务器IP:%s。\n' "${listen##*:}"
    else
        printf 'Windows：运行 .\\relay.exe，填写客户端能访问的服务地址。若使用反代，填写反代地址。\n'
    fi
    printf '%s\n' '用「账号管理」里创建的 Relay 账号登录（不是 Linux root 密码）。' \
        '连接后选「新建下载」，粘贴公网 HTTPS 文件直链。' \
        'HTTP 不加密。防火墙请只放行可信客户端；长期公网使用建议 HTTPS 或 VPN。'
}

start_or_restart() {
    if ! systemctl "$1" "$service"; then logs; return 1; fi
    status
}

install_or_update() {
    local src port root username
    src=$(source_binary) || return 1
    "$src" --version || return 1
    if installed; then
        standard_root_service || return 1
        printf '沿用当前配置和数据：%s\n' "$data"
        [[ $(ask '确认更新并重启？输入 y 确认' n) == y ]] || return 0
        update_binary "$src" || return 1
        start_or_restart restart
        return
    fi
    if [[ -e $config || -e $unit || -d $unit.d ]] || [[ $(systemctl show "$service" -p LoadState --value) != not-found ]]; then
        warn '检测到旧配置或服务残留；为避免覆盖，请先恢复原有服务。'
        return 1
    fi
    port=$(ask '监听端口' 8080) || return 1
    valid_port "$port" || { warn '端口须为 1024–65535。'; return 1; }
    root=$(ask '数据根目录' /root/data/relay-runtime) || return 1
    # Paths are written to both a systemd unit and an environment file.
    [[ $root =~ ^/[a-zA-Z0-9_./-]+$ ]] || { warn '请输入绝对路径（不含空格或特殊字符）。'; return 1; }
    root=$(realpath -m -- "$root") || return 1
    [[ $root =~ ^/[a-zA-Z0-9_./-]+$ && $root != / ]] || { warn '数据目录无效。'; return 1; }
    data=$root/data
    packages=$root/packages
    if [[ -e $data || -L $data || -e $packages || -L $packages ]]; then
        warn '数据子目录已存在。新安装不会接管这些目录，请选择空的专用目录。'
        return 1
    fi
    username=$(ask '客户端账号' admin) || return 1
    warn "服务将监听 0.0.0.0:$port（明文 HTTP）。请先确认防火墙已限制来源。"
    [[ $(ask '确认部署？输入 y 确认' n) == y ]] || return 0
    mkdir -p -- "$root" && mkdir -- "$data" "$packages" || return 1
    # Password is read privately by relay-server, never by the script.
    while ! "$src" --data-dir "$data" user add -- "$username"; do
        username=$(ask '未创建账号，重新输入账号（直接回车取消）' '') || return 1
        [[ -n $username ]] || return 1
    done
    update_binary "$src" || return 1
    install -d -m 750 -- "${config%/*}" || return 1
    cat > "$config" <<EOF || return 1
RELAY_LISTEN=0.0.0.0:$port
RELAY_DATA_DIR=$data
RELAY_PACKAGE_DIR=$packages
RELAY_ALLOWED_SOURCE_HOSTS=*
RELAY_ALLOW_PRIVATE_SOURCES=false
RELAY_ALLOW_HTTP_SOURCES=false
RELAY_SOURCE_CONNECTIONS=4
EOF
    cat > "$unit" <<EOF || return 1
[Unit]
Description=Relay Downloader server
After=network-online.target
Wants=network-online.target
RequiresMountsFor=$root

[Service]
User=root
Group=root
WorkingDirectory=$root
EnvironmentFile=$config
ExecStart=$binary serve
Restart=on-failure
RestartSec=3
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=false
ReadWritePaths=$data $packages
CapabilityBoundingSet=
UMask=0077

[Install]
WantedBy=multi-user.target
EOF
    chmod 644 -- "$unit" && systemctl daemon-reload && systemctl enable "$service" || return 1
    start_or_restart start && client_help
}

change_port() {
    local port new_config
    check_admin || return 1
    [[ $listen =~ ^[0-9.]+:[0-9]+$ ]] || { warn '此菜单仅支持修改 IPv4 监听端口。'; return 1; }
    port=$(ask '新端口（确认防火墙规则后填写）' "${listen##*:}") || return 1
    valid_port "$port" || { warn '端口须为 1024–65535。'; return 1; }
    [[ $port != "${listen##*:}" ]] || return 0
    new_config=$(mktemp -- "${config}.new.XXXXXX") || return 1
    if ! awk -v "listen=${listen%:*}:$port" '
        /^RELAY_LISTEN=/ { print "RELAY_LISTEN=" listen; next } { print }
    ' "$config" > "$new_config" || ! mv -fT -- "$new_config" "$config"; then
        rm -f -- "$new_config"
        warn '写入配置失败。'
        return 1
    fi
    start_or_restart restart
}

accounts() {
    local choice action username confirm
    check_admin || return 1
    while true; do
        printf '\n账号管理：1) 列表  2) 添加  3) 改密  4) 删除  0) 返回\n'
        choice=$(ask '请选择' 0) || return 0
        case $choice in
            1) relay_admin user list; continue ;;
            2) action=add ;;
            3) action=passwd ;;
            4) action=delete ;;
            0) return 0 ;;
            *) continue ;;
        esac
        username=$(ask '客户端用户名' '') || return 0
        [[ -n $username ]] || continue
        if [[ $action == delete ]]; then
            confirm=$(ask "删除 $username 及其服务端任务？输入 y 确认" n) || return 0
            [[ $confirm == y ]] || continue
        fi
        relay_admin user "$action" -- "$username"
    done
}

collect_cache() {
    check_admin || return 1
    if [[ $(systemctl show "$service" -p ActiveState --value) != inactive ]]; then
        warn '运行时会自动回收缓存。若要手动回收，请先通过菜单停止服务。'
        return 1
    fi
    relay_admin gc
}

main() {
    case ${1:-} in
        -h|--help) usage; return 0 ;;
        '') ;;
        *) usage; return 2 ;;
    esac
    if [[ $EUID != 0 || ! -d /run/systemd/system ]]; then
        warn '请在使用 systemd 的 Linux 上，以当前 root 用户运行。'
        return 1
    fi
    local choice
    while true; do
        load_config
        printf '\nRelay Downloader · Linux 运维菜单\n'
        printf '%s\n' '  1) 安装 / 更新' '  2) 客户端用法' '  3) 账号管理' \
            '  4) 服务状态' '  5) 查看日志' '  6) 启动' '  7) 停止' \
            '  8) 重启' '  9) 修改端口' ' 10) 手动回收缓存' '  0) 退出'
        choice=$(ask '请选择' 0) || return 0
        case $choice in
            1) install_or_update ;;
            2) client_help ;;
            3) accounts ;;
            4) status ;;
            5) logs ;;
            6) start_or_restart start ;;
            7) systemctl stop "$service" ;;
            8) start_or_restart restart ;;
            9) change_port ;;
            10) collect_cache ;;
            0) return 0 ;;
            *) warn '无效选项。' ;;
        esac
    done
}

main "$@"

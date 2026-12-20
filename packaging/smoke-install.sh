#!/usr/bin/env bash
set -euo pipefail

if [[ -d "$1" ]]; then
    shopt -s nullglob
    packages=("$1"/*.deb "$1"/*.rpm "$1"/*.pkg.tar.zst)
    if [[ ${#packages[@]} -ne 1 ]]; then
        echo "expected exactly one package in $1" >&2
        exit 2
    fi
    set -- "${packages[0]}"
fi
pkg="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"

case "$pkg" in
    *.deb)
        export DEBIAN_FRONTEND=noninteractive
        apt-get update
        apt-get install -y --no-install-recommends "$pkg" python3
        ;;
    *.rpm)
        dnf install -y --setopt=install_weak_deps=False "$pkg" python3
        ;;
    *.pkg.tar.zst)
        pacman -Syu --noconfirm --needed python
        pacman -U --noconfirm "$pkg"
        ;;
    *)
        echo "unknown package type: $pkg" >&2
        exit 2
        ;;
esac

if ldd /usr/bin/agent-terminal | grep "not found"; then
    echo "unresolved libraries" >&2
    exit 1
fi
agent-terminal --help
python3 tests/qa/delegation_smoke.py /usr/bin/agent-terminal
test -f /usr/share/applications/ca.nuvek.AgentTerminal.desktop
test -f /usr/share/icons/hicolor/scalable/apps/ca.nuvek.AgentTerminal.svg

user_home="$(mktemp -d)"
data=("$user_home/.config/agent-terminal" "$user_home/.local/state/agent-terminal" "$user_home/.cache/agent-terminal")
mkdir -p "${data[@]}" "$user_home/.config/smoke-neighbour"
echo '{}' > "$user_home/.config/agent-terminal/config.json"
env -u SUDO_USER -u SUDO_UID -u SUDO_GID -u SUDO_COMMAND -u PKEXEC_UID \
    -u XDG_CONFIG_HOME -u XDG_STATE_HOME -u XDG_CACHE_HOME -u XDG_DATA_HOME -u XDG_RUNTIME_DIR \
    HOME="$user_home" agent-terminal --uninstall --yes
for dir in "${data[@]}"; do
    if [[ -e "$dir" ]]; then
        echo "uninstall left $dir" >&2
        exit 1
    fi
done
test -d "$user_home/.config/smoke-neighbour"
if [[ -e /usr/bin/agent-terminal ]]; then
    echo "uninstall left the package installed" >&2
    exit 1
fi
echo "smoke test passed: $(basename "$pkg")"

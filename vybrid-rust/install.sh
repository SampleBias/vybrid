#!/usr/bin/env bash
set -euo pipefail

project_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
install_root="$HOME/.local"
bin_dir="$install_root/bin"

cargo install --locked --force --path "$project_dir" --root "$install_root"
mkdir -p "$HOME/.vybrid/messages" "$HOME/.vybrid/progress"

case ":$PATH:" in
    *":$bin_dir:"*) ;;
    *)
        path_line='export PATH="$HOME/.local/bin:$PATH"'
        case "${SHELL:-/bin/bash}" in
            */zsh) shell_config="$HOME/.zshrc" ;;
            */fish)
                shell_config="${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"
                path_line='fish_add_path "$HOME/.local/bin"'
                ;;
            *) shell_config="$HOME/.bashrc" ;;
        esac
        mkdir -p "$(dirname -- "$shell_config")"
        if ! grep -Fqx -- "$path_line" "$shell_config" 2>/dev/null; then
            printf '\n%s\n' "$path_line" >> "$shell_config"
        fi
        printf 'Open a new terminal or run: source %q\n' "$shell_config"
        ;;
esac

"$bin_dir/vybrid" --version
printf 'Installed at %s. Launch Vybrid with vybrid from any directory.\n' "$bin_dir/vybrid"

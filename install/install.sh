#!/bin/sh

install_caix() (
    set -eu
    umask 077
    export LC_ALL=C
    version='CAIX_VERSION_PLACEHOLDER'

    printf '%s\n' 'No account, no email. Works with Claude Code, Codex and the Antigravity CLI.'

    die() { printf 'caix: %s\n' "$*" >&2; exit 1; }

    [ "$#" -le 1 ] || die 'Pass at most one invitation token.'
    invite=${1-}
    if [ -n "$invite" ]; then
        case $invite in *[!0-9a-f]*) die 'Invalid invitation token.' ;; esac
        [ "${#invite}" -eq 64 ] || die 'Invalid invitation token.'
    fi

    case $(uname -s) in
        Darwin) os=macos ;;
        Linux) os=linux ;;
        *) die 'This installer supports macOS and Linux.' ;;
    esac
    case $(uname -m) in
        aarch64|arm64) arch=aarch64 ;;
        x86_64|amd64) arch=x86_64 ;;
        *) die 'Unsupported CPU architecture.' ;;
    esac

    case $os-$arch in
    # CAIX_ARTIFACTS_PLACEHOLDER
        *) die 'This release has no binary for this platform.' ;;
    esac
    command -v curl >/dev/null || die 'curl is required to download the release.'

    bin_dir=$HOME/.local/bin
    mkdir -p "$bin_dir"
    work=$(mktemp -d "$bin_dir/.caix-install.XXXXXXXX")
    trap 'rm -rf "$work"' EXIT
    trap 'exit 1' HUP INT TERM

    fetch() {
        curl -q --fail --silent --show-error --proto '=https' --connect-timeout 10 \
            --max-time 90 --max-filesize "$2" --output "$3" "$1"
    }

    binary=$bin_dir/caix
    fetch "$url" "$size" "$work/caix"
    [ "$(wc -c < "$work/caix" | tr -d '[:space:]')" = "$size" ] || die 'Binary size mismatch.'
    case $os in
        macos) digest=$(shasum -a 256 < "$work/caix") ;;
        linux) digest=$(sha256sum < "$work/caix") ;;
    esac
    [ "${digest%% *}" = "$hash" ] || die 'Binary SHA-256 mismatch.'
    chmod 0755 "$work/caix"
    [ "$("$work/caix" --version)" = "caix $version" ] || die 'Binary version differs from the installer release.'
    "$work/caix" install-staged "$binary"

    "$binary" selftest
    state=$("$binary" install-state)
    case $state in
        enrolled)
            if [ -z "$invite" ]; then
                printf '%s\n' 'CAIX is already enrolled. Your existing collection jobs continue to run.'
                exit 0
            fi
            ;;
        local-only)
            "$binary" report
            "$binary" preview --summary
            if [ -z "$invite" ]; then
                printf '%s\n' 'Installed for local use. Joining the pilot needs an invite. Request one at https://allowanceindex.tech/join/'
            else
                answer=
                # The script arrives on stdin for curl | sh. Ask through the user's terminal.
                if [ -t 1 ] && [ -t 2 ] &&
                    [ -z "${AI_AGENT:-}${CODEX_THREAD_ID:-}${CLAUDECODE:-}${CI:-}" ] &&
                    ( : </dev/tty ) 2>/dev/null; then
                    printf '%s ' 'Join the Allowance Index panel and share these numbers? [y/N]'
                    IFS= read -r answer </dev/tty || answer=
                fi
                case $answer in
                    y|Y) "$binary" join --yes --invite "$invite"; exit 0 ;;
                esac
                "$binary" store-invite --invite "$invite"
                printf '%s\n' 'Installed for local use. To join later, run "$HOME/.local/bin/caix" join.'
            fi
            printf '%s\n' 'To remove CAIX, run "$HOME/.local/bin/caix" uninstall, then delete that executable.'
            exit 0
            ;;
        *) die 'Could not determine the CAIX enrollment state.' ;;
    esac
    if command -v claude >/dev/null 2>&1 || [ -x "$HOME/.local/bin/claude" ]; then
        "$binary" connect-claude || printf '%s\n' 'CAIX could not connect the Claude Code status line.' >&2
    fi
    if [ -d "$HOME/.gemini/antigravity-cli" ]; then
        "$binary" connect-antigravity || printf '%s\n' 'CAIX could not connect the Antigravity status line.' >&2
    fi
    "$binary" install-agent
    "$binary" tick --report
)

install_caix "$@"

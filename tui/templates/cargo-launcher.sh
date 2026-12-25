#!/bin/sh
# cargo for this repo's orchestra worktrees; written by orchestra, first on the
# PATH of sessions there. Worktrees share one build folder. Cargo names a
# workspace's outputs by their path inside the workspace, so without a key one
# worktree would be given another's. This sets the key of the workspace that is
# built, whatever session or folder it is built from, and runs the real cargo.
me="$(cd "$(dirname "$0")/.." && pwd -P)" # <repo>/.orchestra
real=""
old_ifs="$IFS"; IFS=:
for d in $PATH; do
    case "$d" in */.orchestra/bin) continue ;; esac
    if [ -x "$d/cargo" ] && [ ! -d "$d/cargo" ]; then real="$d/cargo"; break; fi
done
IFS="$old_ifs"
[ -n "$real" ] || { echo "cargo: not found" >&2; exit 127; }

# What an outer cargo may have left, for another workspace.
unset CARGO_PROFILE_DEV_CODEGEN_UNITS CARGO_PROFILE_DEV_BUILD_OVERRIDE_CODEGEN_UNITS CARGO_PROFILE_RELEASE_CODEGEN_UNITS CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_CODEGEN_UNITS
case "${OUT_DIR:-}" in */.orchestra/cargo-cache/*) unset OUT_DIR ;; esac
case "${RUSTC_WORKSPACE_WRAPPER:-}" in */.orchestra/*/rustc-wrapper) unset RUSTC_WORKSPACE_WRAPPER ;; esac
case "${RUSTC_WRAPPER:-}" in
*/.orchestra/rustc-wrapper)
    RUSTC_WRAPPER="${ORCHESTRA_RUSTC_WRAPPER:-}"
    [ -n "$RUSTC_WRAPPER" ] || unset RUSTC_WRAPPER ;;
esac
unset ORCHESTRA_RUSTC_WRAPPER ORCHESTRA_CARGO_WORKSPACE

# Which workspace is built: --manifest-path or -m, `install --path`, or -C
# before the subcommand. As in cargo, a value never starts with a dash.
case "${1:-}" in +*) toolchain="$1" ;; *) toolchain="" ;; esac
manifest=""; path=""; dir="."; cmd=""; clippy=""
opt="" # the option that takes the next word
for a in "$@"; do
    [ "$a" != "--" ] || break
    case "$a" in
    --*=*) name="${a%%=*}"; value="${a#*=}"; opt="" ;;
    --*)
        case "$a" in
        --bin | --example | --package | --features | --jobs | --profile | --target | --target-dir | --manifest-path | \
            --message-format | --color | --config | --lockfile-path | --artifact-dir | --path) opt="$a" ;;
        *) opt="" ;;
        esac
        continue ;;
    -?*) # short options, maybe several: the first that takes a value ends them
        rest="${a#-}"; opt=""
        while [ -n "$rest" ]; do
            letter="${rest%"${rest#?}"}"; rest="${rest#?}"
            case "$letter" in [CFZjmp]) opt="-$letter"; break ;; esac
        done
        [ -n "$rest" ] || continue
        name="$opt"; value="${rest#=}"; opt="" ;;
    *)
        if [ -n "$opt" ]; then
            name="$opt"; value="$a"; opt=""
        else
            # From its first plain word on, `cargo run` passes all to the program.
            case "$cmd" in run | r) break ;; esac
            [ "$a" != clippy ] || clippy=1
            case "$cmd$a" in +*) ;; *) cmd="${cmd:-$a}" ;; esac
            continue
        fi ;;
    esac
    case "$cmd $name" in
    *" --manifest-path" | *" -m") manifest="$value" ;;
    "install --path") path="$value" ;;
    " -C") dir="$value" ;;
    esac
done
[ -n "$manifest" ] || manifest="${path:+$path/Cargo.toml}"
root="$(cd "$dir" && "$real" ${toolchain:+"$toolchain"} locate-project --workspace --message-format plain ${manifest:+--manifest-path "$manifest"} 2>/dev/null)"
[ -n "$root" ] || exec "$real" "$@"
root="$(cd "$(dirname "$root")" && pwd -P)"
case "$root/" in "$me"/worktrees/*) ;; *) exec "$real" "$@" ;; esac

up=""; d="$root"
while [ "$d" != "$me" ]; do up="$up/.."; d="$(dirname "$d")"; done
key=$((1000000000 + $(printf %s "$root" | cksum | cut -d' ' -f1) % 1000000000))
# Who has this key, and when it last built (cargo_trim.rs).
{ mkdir -p "$me/cargo-cache/worktrees" && printf '%s\n' "$root" > "$me/cargo-cache/worktrees/$key"; } 2>/dev/null || :
[ -z "${RUSTC_WRAPPER:-}" ] || export ORCHESTRA_RUSTC_WRAPPER="$RUSTC_WRAPPER"
# Two keys: clippy puts its own wrapper in place of RUSTC_WORKSPACE_WRAPPER.
export ORCHESTRA_CARGO_WORKSPACE="$root" RUSTC_WRAPPER="$me/rustc-wrapper" \
    RUSTC_WORKSPACE_WRAPPER="$root$up/rustc-wrapper" \
    CARGO_PROFILE_DEV_CODEGEN_UNITS="$key" CARGO_PROFILE_DEV_BUILD_OVERRIDE_CODEGEN_UNITS="$key"
# For clippy only: a release build keeps the project's own setting.
[ -z "$clippy" ] || export CARGO_PROFILE_RELEASE_CODEGEN_UNITS="$key" CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_CODEGEN_UNITS="$key"
exec "$real" "$@"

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
case "${RUSTC_WORKSPACE_WRAPPER:-}" in */.orchestra/*/rustc-wrapper) unset RUSTC_WORKSPACE_WRAPPER ;; esac
case "${RUSTC_WRAPPER:-}" in
*/.orchestra/rustc-wrapper)
    RUSTC_WRAPPER="${ORCHESTRA_RUSTC_WRAPPER:-}"
    [ -n "$RUSTC_WRAPPER" ] || unset RUSTC_WRAPPER ;;
esac
unset ORCHESTRA_RUSTC_WRAPPER ORCHESTRA_CARGO_WORKSPACE

# --path counts for `install` only, and -C before the subcommand only:
# elsewhere they may belong to the program that `cargo run` starts.
toolchain=""; manifest=""; path=""; dir="."; cmd=""; clippy=""; prev=""
for a in "$@"; do
    [ "$a" != "--" ] || break
    case "$cmd $prev" in
    *" --manifest-path") manifest="$a" ;;
    "install --path") path="$a" ;;
    " -C") dir="$a" ;;
    esac
    case "$a" in
    +*) [ -n "$prev" ] || toolchain="$a" ;;
    --manifest-path=*) manifest="${a#*=}" ;;
    --path=*) [ "$cmd" != install ] || path="${a#*=}" ;;
    clippy) clippy=1 ;;
    esac
    # The subcommand: the first word that is no option and no option's value.
    case "$cmd$a" in
    -* | +*) ;;
    *) case "$prev" in -C | -Z | --config | --color) ;; *) cmd="${cmd:-$a}" ;; esac ;;
    esac
    prev="$a"
done
[ -n "$manifest" ] || manifest="${path:+$path/Cargo.toml}"
root="$(cd "$dir" && "$real" ${toolchain:+"$toolchain"} locate-project --workspace --message-format plain ${manifest:+--manifest-path "$manifest"} 2>/dev/null)"
[ -n "$root" ] || exec "$real" "$@"
root="$(cd "$(dirname "$root")" && pwd -P)"
case "$root/" in "$me"/worktrees/*) ;; *) exec "$real" "$@" ;; esac

up=""; d="$root"
while [ "$d" != "$me" ]; do up="$up/.."; d="$(dirname "$d")"; done
key=$((1000000000 + $(printf %s "$root" | cksum | cut -d' ' -f1) % 1000000000))
[ -z "${RUSTC_WRAPPER:-}" ] || export ORCHESTRA_RUSTC_WRAPPER="$RUSTC_WRAPPER"
# Two keys: clippy puts its own wrapper in place of RUSTC_WORKSPACE_WRAPPER.
export ORCHESTRA_CARGO_WORKSPACE="$root" RUSTC_WRAPPER="$me/rustc-wrapper" \
    RUSTC_WORKSPACE_WRAPPER="$root$up/rustc-wrapper" \
    CARGO_PROFILE_DEV_CODEGEN_UNITS="$key" CARGO_PROFILE_DEV_BUILD_OVERRIDE_CODEGEN_UNITS="$key"
# For clippy only: a release build keeps the project's own setting.
[ -z "$clippy" ] || export CARGO_PROFILE_RELEASE_CODEGEN_UNITS="$key" CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_CODEGEN_UNITS="$key"
exec "$real" "$@"

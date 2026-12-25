#!/bin/sh
# Written by orchestra. Three uses:
# - RUSTC_WORKSPACE_WRAPPER, by a path that names the workspace: cargo then
#   gives the workspace's own crates their own outputs.
# - the guard (rustc-wrapper in the cargo config): in the build folder that
#   worktrees share, a worktree's crate must carry the key of its workspace,
#   which <repo>/.orchestra/bin/cargo sets. No crate is ever built there
#   without one, so none can be taken for another worktree's.
# - it marks the outputs of a workspace there with its key.
case "$0" in */../rustc-wrapper) exec "$@" ;; esac
keyed=""
case "${CARGO_MANIFEST_DIR:-}/" in
*/.orchestra/worktrees/*)
    case "$CARGO_MANIFEST_DIR/" in
    "${ORCHESTRA_CARGO_WORKSPACE:-/none}"/*)
        case " $* " in
        *"/../rustc-wrapper "* | *" codegen-units=${CARGO_PROFILE_DEV_CODEGEN_UNITS:-none} "*) keyed=1 ;;
        esac ;;
    esac
    case "$keyed $* " in
    " "*"/.orchestra/cargo-cache/"* | " "*"/.orchestra/cargo-shared/"* | " "*"/.orchestra/cargo-build/"*)
        echo "orchestra: $CARGO_MANIFEST_DIR cannot be built like this in the build folder that worktrees share (README, Worktrees). Run cargo as ${0%/rustc-wrapper}/bin/cargo, and cargo clippy without an alias. If that is refused too, build in a folder of its own: CARGO_BUILD_BUILD_DIR=\"\$PWD/target\" cargo ..." >&2
        exit 1 ;;
    esac ;;
esac
# Say whose output it is, for the trim of the shared folder (cargo_trim.rs).
if [ -n "$keyed" ]; then
    out=""; inc=""; prev=""
    for a in "$@"; do
        [ "$prev" != --out-dir ] || out="$a"
        case "$a" in incremental=*) inc="${a#incremental=}" ;; esac
        prev="$a"
    done
    # OUT_DIR: what the crate's build script wrote; rustc never writes there.
    for d in "$out" "${OUT_DIR:-}"; do
        case "$d" in
        */.orchestra/cargo-cache/*/build/*/*/out)
            echo "$CARGO_PROFILE_DEV_CODEGEN_UNITS" 2>/dev/null > "${d%/out}/worktree-key" || : ;;
        esac
    done
    # rustc takes the last one.
    case "$inc" in
    */.orchestra/cargo-cache/*/incremental)
        set -- "$@" -C "incremental=$inc/$CARGO_PROFILE_DEV_CODEGEN_UNITS" ;;
    esac
fi
[ -z "${ORCHESTRA_RUSTC_WRAPPER:-}" ] || exec "$ORCHESTRA_RUSTC_WRAPPER" "$@"
exec "$@"

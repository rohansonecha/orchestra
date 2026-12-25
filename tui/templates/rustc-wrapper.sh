#!/bin/sh
# Written by orchestra. Two uses:
# - RUSTC_WORKSPACE_WRAPPER, by a path that names the workspace: cargo then
#   gives the workspace's own crates their own outputs.
# - the guard (rustc-wrapper in the cargo config): in the build folder that
#   worktrees share, a worktree's crate must carry the key of its workspace,
#   which <repo>/.orchestra/bin/cargo sets. No crate is ever built there
#   without one, so none can be taken for another worktree's.
case "$0" in */../rustc-wrapper) exec "$@" ;; esac
case "${CARGO_MANIFEST_DIR:-}/" in
*/.orchestra/worktrees/*)
    keyed=""
    case "$CARGO_MANIFEST_DIR/" in
    "${ORCHESTRA_CARGO_WORKSPACE:-/none}"/*)
        case " $* " in
        *"/../rustc-wrapper "* | *" codegen-units=${CARGO_PROFILE_DEV_CODEGEN_UNITS:-none} "*) keyed=1 ;;
        esac ;;
    esac
    case "$keyed $* " in
    " "*"/.orchestra/cargo-shared/"* | " "*"/.orchestra/cargo-build/"*)
        echo "orchestra: $CARGO_MANIFEST_DIR cannot be built like this in the build folder that worktrees share (README, Worktrees). Run cargo as ${0%/rustc-wrapper}/bin/cargo, and cargo clippy without an alias. If that is refused too, build in a folder of its own: CARGO_BUILD_BUILD_DIR=\"\$PWD/target\" cargo ..." >&2
        exit 1 ;;
    esac ;;
esac
[ -z "${ORCHESTRA_RUSTC_WRAPPER:-}" ] || exec "$ORCHESTRA_RUSTC_WRAPPER" "$@"
exec "$@"

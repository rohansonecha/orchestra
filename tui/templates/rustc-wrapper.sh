#!/bin/sh
# Written by orchestra. Two uses:
# - RUSTC_WORKSPACE_WRAPPER, by a path that names the worktree: cargo then
#   gives the worktree's own crates their own outputs.
# - build.rustc-wrapper, the guard: in the shared build folder, a crate from a
#   worktree must carry that worktree's key. Without it, another worktree
#   could be given its output, and its tests would run the wrong code.
case "$0" in */worktrees/*) exec "$@" ;; esac
case "${CARGO_MANIFEST_DIR:-}" in
*/.orchestra/worktrees/*)
    case " $* " in
    *"/../../rustc-wrapper "*) ;;
    *" codegen-units=${CARGO_PROFILE_DEV_CODEGEN_UNITS:-none} "*) ;;
    *"/.orchestra/cargo-shared/"* | *"/.orchestra/cargo-build/"*)
        echo "orchestra: $CARGO_MANIFEST_DIR cannot be built in the build folder that worktrees share: it would have no output of its own (README, Worktrees). Build in this worktree's own folder: CARGO_BUILD_BUILD_DIR=\"\$PWD/target\" cargo ..." >&2
        exit 1 ;;
    esac ;;
esac
exec "$@"

# tests/lib/tmp.sh — temp dirs for tests. A test removes its own from its
# EXIT trap; one killed with SIGKILL cannot, so the next test that makes a
# temp dir removes the dirs of tests that are gone.
orch_test_mktemp() { # prints a new dir named after this shell's pid
    orch_test_sweep
    mktemp -d "${TMPDIR:-/tmp}/orch-$$.XXXXXX"
}
orch_test_sweep() {
    local d pid
    for d in "${TMPDIR:-/tmp}"/orch-*.??????; do
        [ -d "$d" ] && [ ! -L "$d" ] && [ -O "$d" ] || continue
        pid="${d##*/orch-}"; pid="${pid%.*}"
        case "$pid" in ''|*[!0-9]*) continue ;; esac
        kill -0 "$pid" 2>/dev/null || rm -rf "$d" || true
    done
}

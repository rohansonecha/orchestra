#!/bin/bash
# tests/cargo_shared.sh — the worktrees of a repo share compiled dependencies
# and never run each other's code. Two worktrees whose crates differ in one
# word build with the PATH the real binary gives their sessions (a fake claude,
# a private tmux socket, a temp HOME). Needs no network.
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="$(realpath "${BIN:-$TESTS/../tui/target/debug/orchestra}")"
source "$TESTS/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
export CARGO_HOME="$HOME/cargo-home"
export CARGO_TERM_COLOR=never # the checks read what cargo prints
# This shell may itself be an agent's, in a worktree.
unset CARGO_BUILD_BUILD_DIR RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_TARGET_DIR
unset CARGO_PROFILE_DEV_CODEGEN_UNITS CARGO_PROFILE_DEV_BUILD_OVERRIDE_CODEGEN_UNITS
unset CARGO_PROFILE_RELEASE_CODEGEN_UNITS CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_CODEGEN_UNITS
unset ORCHESTRA_CARGO_WORKSPACE ORCHESTRA_RUSTC_WRAPPER
unset CLAUDE_CODE_SESSION_ID

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
commit() { # commit <repo>: everything in it
    git -C "$1" add -A
    git -C "$1" -c user.name=t -c user.email=t@t commit -q -m x
}

# A dependency from outside the repo.
mkdir -p "$HOME/dep/src"
cat > "$HOME/dep/Cargo.toml" <<'EOF2'
[package]
name = "dep"
version = "0.1.0"
edition = "2021"
EOF2
echo 'pub fn one() -> i32 { 1 }' > "$HOME/dep/src/lib.rs"
git -C "$HOME/dep" init -q
commit "$HOME/dep"

# Below a folder with this name: the guard must not take it for its own.
REPO="$HOME/worktrees/repo"
mkdir -p "$REPO/src" "$REPO/mem/src" "$REPO/outside/src"
cat > "$REPO/Cargo.toml" <<EOF2
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[workspace]
members = ["mem"]
exclude = ["outside"]

[features]
x = ["dep:outside"]

[dependencies]
dep = { git = "file://$HOME/dep" }
mem = { path = "mem" }
outside = { path = "outside", optional = true }
EOF2
cat > "$REPO/build.rs" <<'EOF2'
fn main() {
    println!("cargo::rustc-env=WHO=main");
    std::fs::write(std::env::var("OUT_DIR").unwrap() + "/who", "main").unwrap();
    println!("cargo::rerun-if-changed=build.rs");
}
EOF2
cat > "$REPO/src/main.rs" <<'EOF2'
fn main() {
    println!("{} {} {}", env!("WHO"), mem::who(), dep::one());
}

#[test]
fn t_main() {
    assert_eq!(env!("WHO"), "main");
    assert_eq!(mem::who(), "main");
}
EOF2
for crate in mem outside; do
    printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$crate" > "$REPO/$crate/Cargo.toml"
done
echo 'pub fn who() -> &'"'"'static str { "main" }' > "$REPO/mem/src/lib.rs"
echo 'pub fn two() -> i32 { 2 }' > "$REPO/outside/src/lib.rs"
printf 'target/\n.orchestra/\n' > "$REPO/.gitignore"
git -C "$REPO" init -q
(cd "$REPO" && cargo generate-lockfile --quiet)
commit "$REPO"

# rename <dir> <from> <to>: the word its crates print, and the test's name.
rename() { sed -i "s/\"$2\"/\"$3\"/; s/WHO=$2/WHO=$3/; s/t_$2\b/t_$3/" "$1/build.rs" "$1/src/main.rs" "$1/mem/src/lib.rs"; }
# Older than any output: cargo then takes another worktree's for up to date.
make_old() { find "$1" -type f -not -path '*/target/*' -exec touch -d '1 hour ago' {} +; }
WT="$REPO/.orchestra/worktrees"
for w in a b; do
    git -C "$REPO" worktree add -q -b "worktree-$w" "$WT/$w"
    rename "$WT/$w" main "$w"
done
make_old "$WT/b"

mkdir -p "$HOME/bin"
cat > "$HOME/bin/claude" <<'EOF2'
#!/bin/bash
[ "${1:-}" != agents ] || { echo "[]"; exit 0; }
me="$(basename "$PWD")"
env > "$HOME/$me.env.part" && mv "$HOME/$me.env.part" "$HOME/$me.env"
printf '%s\n' "fake claude" "? for shortcuts" "0%/200k"
sleep 600
EOF2
chmod +x "$HOME/bin/claude"
mkdir -p "$HOME/.orchestra"
echo 'export PATH="$HOME/bin:$PATH"' > "$HOME/.orchestra/env"

start() { # start <worktree> <session id>: writes its environment to <worktree>.env
    mkdir -p "$HOME/.orchestra/sessions/fake-$1"
    cat > "$HOME/.orchestra/sessions/fake-$1/state.json" <<EOF2
{"name":"fake-$1","prompt":"old","worktree_path":"$WT/$1","created_at":1,"last_activity":1,"state":"Completed","id":"$2","backend":"claude"}
EOF2
    "$BIN" resume "fake-$1" > "$HOME/$1.out" 2>&1 || { echo "resume fake-$1 failed:"; cat "$HOME/$1.out"; }
    local end=$(($(date +%s) + 30))
    until [ -e "$HOME/$1.env" ]; do
        [ "$(date +%s)" -lt "$end" ] || { echo "$1 did not start"; tmux capture-pane -p -t "=fake-$1:" || true; exit 1; }
        sleep 0.2
    done
}
start a aaaaaaaa-1111-2222-3333-444444444444
start b bbbbbbbb-1111-2222-3333-444444444444

run_at() { # run_at <dir> <worktree> <command...>: with the PATH of that worktree's session
    local dir="$1" path; path="$(sed -n 's/^PATH=//p' "$HOME/$2.env")"; shift 2
    (cd "$dir" && env PATH="$path" "$@")
}
run() { run_at "$WT/$1" "$@"; }
# The tests an output says it ran, and how each ended.
ran() { sed -n 's/^test \(t_[a-z]*\) \.\.\. \(.*\)/\1 \2/p' "$1" | paste -sd, ; }

run a cargo test > "$HOME/a1" 2>&1 & pid_a=$!
run b cargo test > "$HOME/b1" 2>&1 & pid_b=$!
wait "$pid_a" || true; wait "$pid_b" || true
check "at the same time: a runs its own test" "$(ran "$HOME/a1")" "t_a ok"
check "at the same time: b runs its own test" "$(ran "$HOME/b1")" "t_b ok"
for w in a b; do run "$w" cargo test > "$HOME/${w}2" 2>&1 || true; done
check "one after the other: a runs its own test" "$(ran "$HOME/a2")" "t_a ok"
check "one after the other: b runs its own test" "$(ran "$HOME/b2")" "t_b ok"
check "the dependency is compiled once" "$(cat "$HOME"/[ab][12] | grep -c 'Compiling dep ' || true)" 1
for w in a b; do run "$w" cargo test --release > "$HOME/${w}3" 2>&1 || true; done
check "--release: a runs its own test" "$(ran "$HOME/a3")" "t_a ok"
check "--release: b runs its own test" "$(ran "$HOME/b3")" "t_b ok"
check "the shared folder is used" "$([ -d "$REPO/.orchestra/cargo-cache" ] && echo yes || echo no)" yes
check "no build folder in a worktree" "$(ls -d "$WT"/*/target/debug/build 2>/dev/null || true)" ""

echo "--- a's session builds something else ---"
make_old "$WT/b"
run_at "$WT/b" a cargo test > "$HOME/cd.out" 2>&1 || true
check "in b: runs b's test" "$(ran "$HOME/cd.out")" "t_b ok"
run a cargo test --manifest-path "$WT/b/Cargo.toml" > "$HOME/manifest.out" 2>&1 || true
check "b by --manifest-path: runs b's test" "$(ran "$HOME/manifest.out")" "t_b ok"
M="$WT/b/Cargo.toml"
for how in "-m $M" "-m$M" "-m=$M" "-vm $M" "-vm$M" "-vm=$M"; do
    run a cargo test $how > "$HOME/m.out" 2>&1 || true
    check "b by ${how%%"$WT"*}<b>: runs b's test" "$(ran "$HOME/m.out")" "t_b ok"
done
run b cargo build > "$HOME/build.out" 2>&1 || true
make_old "$WT/a"
runs() { # runs <arguments of cargo run in a>: what the program prints
    run a cargo run "$@" > "$HOME/run.out" 2>&1 || true
    tail -1 "$HOME/run.out"
}
check "run --bin app --manifest-path <b>: b's program" "$(runs --bin app --manifest-path "$M")" "b b 1"
check "run -p app --manifest-path <b> serve: b's program" "$(runs -p app --manifest-path "$M" serve)" "b b 1"
check "run -qm <b>: b's program" "$(runs -qm "$M")" "b b 1"
check "run serve --manifest-path <b>: the program's option, a's program" "$(runs serve --manifest-path "$M")" "a a 1"
check "run serve -m <b>: the program's option, a's program" "$(runs serve -m "$M")" "a a 1"
check "run -v serve --manifest-path=<b>: the program's option, a's program" "$(runs -v serve "--manifest-path=$M")" "a a 1"
for how in "--path $WT/b" "--path=$WT/b"; do
    rm -rf "$HOME/installed"
    run a cargo install $how --root "$HOME/installed" > "$HOME/install.out" 2>&1 || true
    check "cargo install ${how%%"$WT"*}<b>: installs b's program" "$("$HOME/installed/bin/app" 2>&1 || true)" "b b 1"
done
check "run serve --path <b> -C <b>: the program's options, a's program" "$(runs serve --path "$WT/b" -C "$WT/b")" "a a 1"
copy() { # copy <from> <to>: a worktree's files, without its outputs
    mkdir "$2"
    tar -C "$1" --exclude=./target --exclude=./.git --exclude=./two -cf - . | tar -C "$2" -xf -
}
copy "$WT/a" "$WT/a/two"
rename "$WT/a/two" a two
make_old "$WT/a/two"
run_at "$WT/a/two" a cargo test > "$HOME/two.out" 2>&1 || true
check "a second workspace in a: runs its own test" "$(ran "$HOME/two.out")" "t_two ok"

echo "--- other ways to run cargo ---"
printf '#!/bin/sh\necho "$1" >> "%s/wrapper.log"\nexec "$@"\n' "$HOME" > "$HOME/bin/log-rustc"
chmod +x "$HOME/bin/log-rustc"
touch "$WT/b/src/main.rs" "$WT/b/mem/src/lib.rs"
run b env RUSTC_WRAPPER="$HOME/bin/log-rustc" cargo test > "$HOME/wrapper.out" 2>&1 || true
check "the user's RUSTC_WRAPPER: b runs its own test" "$(ran "$HOME/wrapper.out")" "t_b ok"
check "the user's RUSTC_WRAPPER: is used" "$([ -s "$HOME/wrapper.log" ] && echo yes || echo no)" yes
make_old "$WT/b"
REAL=""
while read -r c; do
    case "$c" in */.orchestra/bin/cargo) ;; *) REAL="$c"; break ;; esac
done < <(type -ap cargo)
for w in a b; do
    RC=0; run "$w" "$REAL" test > "$HOME/$w.real" 2>&1 || RC=$?
    check "the real cargo in $w: refused" \
        "$([ "$RC" -ne 0 ] && grep -qF "$REPO/.orchestra/bin/cargo" "$HOME/$w.real" && echo yes || echo no)" yes
done
if command -v rustup > /dev/null; then
    run b cargo "+$(rustup show active-toolchain | cut -d' ' -f1)" test > "$HOME/toolchain.out" 2>&1 || true
    check "cargo +toolchain: b runs its own test" "$(ran "$HOME/toolchain.out")" "t_b ok"
fi

echo "--- clippy ---"

BAD='pub fn bad() -> i32 { return 5; }'
for f in mem/src/lib.rs src/main.rs build.rs; do echo "$BAD" >> "$WT/b/$f"; done
make_old "$WT/b"
clippy() { # clippy <worktree> [option...]
    local w="$1"; shift; RC=0
    run "$w" cargo clippy "$@" --workspace --all-targets --keep-going -- -D warnings -A dead_code > "$HOME/$w.clippy" 2>&1 || RC=$?
}
b_names() { # b_names <file> [name]: clippy failed in b, on this file
    check "${2:-clippy}: b fails on its $1" "$([ "$RC" -ne 0 ] && grep -qE -- "--> $1:" "$HOME/b.clippy" && echo yes || echo no)" yes
}
clippy a
check "clippy: a passes" "$RC" 0
clippy b
b_names mem/src/lib.rs
b_names build.rs
# main.rs needs both, so clippy gets to it only once they pass.
sed -i "/^pub fn bad/d" "$WT/b/mem/src/lib.rs" "$WT/b/build.rs"
make_old "$WT/b"
clippy b
b_names src/main.rs
clippy a --release
check "clippy --release: a passes" "$RC" 0
clippy b --release
b_names src/main.rs "clippy --release"

echo "--- outside the workspace ---"
RC=0; run b cargo build --features x > "$HOME/b.x" 2>&1 || RC=$?
check "a path dependency outside the workspace: refused" \
    "$([ "$RC" -ne 0 ] && grep -q 'cannot be built like this in the build folder' "$HOME/b.x" && echo yes || echo no)" yes
RC=0; run b env CARGO_BUILD_BUILD_DIR="$WT/b/target" cargo build --features x > "$HOME/b.own" 2>&1 || RC=$?
check "in the worktree's own folder: built" "$RC" 0

# A copy of the repo elsewhere, built by b's session.
copy "$WT/b" "$HOME/copy"
rename "$HOME/copy" b out
run_at "$HOME/copy" b cargo test > "$HOME/copy.out" 2>&1 || true
check "a copy outside the worktrees runs its own test" "$(ran "$HOME/copy.out")" "t_out ok"

echo "--- trim ---"
CACHE="$REPO/.orchestra/cargo-cache"
key_of() { grep -lxF "$WT/$1" "$CACHE/worktrees"/* 2>/dev/null | sed 's|.*/||'; }
owned_by() { # owned_by <key>: how many outputs carry it
    { find "$CACHE" -name worktree-key -exec grep -lxF "$1" {} + 2>/dev/null || true; } | wc -l
}
owned() { owned_by "$(key_of "$1")"; } # owned <worktree>
some() { [ "$1" -gt 0 ] && echo some || echo none; }
scripts() { { find "$CACHE" -path '*/build/app/*/out/who' -exec grep -lx "$1" {} + || true; } | wc -l; } # scripts <word>: outputs of build scripts that wrote it
there() { [ -e "$1" ] && echo yes || echo no; }
trim() { "$BIN" cargo-trim --repo "$REPO" "$@"; }
wait_for() { # wait_for <seconds> <command...>: until it succeeds
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.2; done
}

cat >> "$WT/a/src/main.rs" <<'EOF2'

#[test]
fn t_wait() {
    let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
    std::fs::write(home.join("waiting"), "").unwrap();
    for _ in 0..600 {
        if home.join("go").exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("nobody said go");
}
EOF2
# b as it was before clippy, and built, so that it has outputs to lose.
sed -i "/^pub fn bad/d" "$WT/b/src/main.rs"
run b cargo build > "$HOME/trim-b0.out" 2>&1 || true
check "b has outputs" "$(some "$(owned b)")" some
run a cargo test > "$HOME/trim-a1.out" 2>&1 & pid_a=$!
wait_for 60 test -e "$HOME/waiting" || true
check "a's test runs" "$(there "$HOME/waiting")" yes
trim --cap 0 > "$HOME/trim1.out" 2>&1 || true
check "while a's test runs: a's outputs stay" "$(some "$(owned a)")" some
check "while a's test runs: the dependency stays" "$(there "$CACHE/debug/build/dep")" yes
check "while a's test runs: b's outputs go" "$(owned b)" 0
RC=0; run b cargo build > "$HOME/trim-b1.out" 2>&1 || RC=$?
check "b builds again" "$RC" 0
check "b has outputs again" "$(some "$(owned b)")" some
check "the dependency is not compiled again" "$(grep -c 'Compiling dep ' "$HOME/trim-b1.out" || true)" 0

# The watcher trims a worktree that was removed; its record goes too.
KEY_B="$(key_of b)"
check "b's build script has an output" "$(some "$(scripts b)")" some
git -C "$REPO" worktree remove --force "$WT/b"
"$BIN" watch > "$HOME/watch.out" 2>&1 & pid_w=$!
b_gone() { [ "$(owned_by "$KEY_B")" -eq 0 ] && [ ! -e "$CACHE/worktrees/$KEY_B" ]; }
wait_for 30 b_gone || true
check "watch: the outputs of a removed worktree go" "$(owned_by "$KEY_B")" 0
check "watch: what its build script wrote goes" "$(scripts b)" 0
check "watch: what a's build script wrote stays" "$(some "$(scripts a)")" some
check "watch: its record goes" "$(there "$CACHE/worktrees/$KEY_B")" no
check "watch: a's test still runs" "$(kill -0 "$pid_a" 2>/dev/null && echo yes || echo no)" yes
kill "$pid_w" 2>/dev/null || true; wait "$pid_w" 2>/dev/null || true
touch "$HOME/go"
RC=0; wait "$pid_a" || RC=$?
check "a's test run passes" "$RC" 0
trim --cap 0 > "$HOME/trim2.out" 2>&1 || true
check "no cargo runs: a's outputs go" "$(owned a)" 0
check "no cargo runs: the dependency goes" "$(there "$CACHE/debug/build/dep")" no
RC=0; run a cargo test > "$HOME/trim-a2.out" 2>&1 || RC=$?
check "a's tests pass again" "$RC" 0

if [ "$FAIL" -gt 0 ]; then
    for f in "$HOME"/[ab][123] "$HOME"/*.clippy "$HOME"/b.x "$HOME"/b.own "$HOME"/*.real "$HOME"/*.out; do echo "--- ${f##*/}"; tail -15 "$f"; done
fi
echo "cargo_shared: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]

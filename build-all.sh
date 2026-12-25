#!/usr/bin/env bash
# Бинарники для всех платформ — в dist/. Собираются на Linux x86_64, для macOS — на
# macOS; для Linux — статические, работают в любом дистрибутиве.
#
#   ./build-all.sh [ПЛАТФОРМА...]     например ./build-all.sh linux-arm64 windows-amd64
#   ./build-all.sh --list             платформы и их цели Rust
#   VERSION=1.2.3 ./build-all.sh
#
# Нужны cargo-zigbuild, zig, cmake, clang (libclang) и цели Rust
# (rustup target add ...), для Windows x86 — ещё nasm. Платформа, цель которой не
# установлена, пропускается. PARALLEL — сколько собирать сразу (3), JOBS — сколько
# потоков у каждой сборки (4).
#
# Для macOS нужны библиотеки из SDK Apple: на Linux эти платформы пропускаются, если
# путь к нему не задан в SDKROOT. На самой macOS хватает cargo, cmake и Xcode.
set -euo pipefail
cd "$(dirname "$0")"

PLATFORMS=(
    'linux-amd64 x86_64-unknown-linux-musl'
    'linux-arm64 aarch64-unknown-linux-musl'
    'linux-arm armv7-unknown-linux-musleabihf'
    'linux-386 i686-unknown-linux-musl'
    'darwin-amd64 x86_64-apple-darwin'
    'darwin-arm64 aarch64-apple-darwin'
    'windows-amd64 x86_64-pc-windows-gnu'
    'windows-arm64 aarch64-pc-windows-gnullvm'
    'windows-386 i686-pc-windows-gnu'
    'freebsd-amd64 x86_64-unknown-freebsd'
    'freebsd-arm64 aarch64-unknown-freebsd'
)
OUT=dist
WORK=target/platforms
HOST=$(uname -s)
export ZIG="${ZIG:-$(command -v zig || echo "$HOME/.local/opt/zig-0.17.1/zig")}"
export CARGO_ZIGBUILD_ZIG_PATH="$ZIG"
export MACOSX_DEPLOYMENT_TARGET=11.0

# Что нужно BoringSSL под 32-битной Windows.
windows_386() {
    # С 80-битным long double привязки не собираются.
    export BINDGEN_EXTRA_CLANG_ARGS=-mlong-double-64
    # Файл cargo-zigbuild называет процессор X86, а BoringSSL ищет x86 и без него не
    # берёт свой ассемблер. Компиляторы — те же: их cargo-zigbuild кладёт в окружение.
    export CMAKE_TOOLCHAIN_FILE_i686_pc_windows_gnu="$PWD/$WORK/windows-386.cmake"
    cat > "$CMAKE_TOOLCHAIN_FILE_i686_pc_windows_gnu" << 'EOF'
set(CMAKE_SYSTEM_NAME Windows)
set(CMAKE_SYSTEM_PROCESSOR x86)
set(CMAKE_C_COMPILER $ENV{CC_i686_pc_windows_gnu})
set(CMAKE_CXX_COMPILER $ENV{CXX_i686_pc_windows_gnu})
set(CMAKE_AR $ENV{AR_i686_pc_windows_gnu})
set(CMAKE_RANLIB $ENV{RANLIB_i686_pc_windows_gnu})
set(CMAKE_C_LINKER_DEPFILE_SUPPORTED FALSE)
set(CMAKE_CXX_LINKER_DEPFILE_SUPPORTED FALSE)
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_PACKAGE ONLY)
EOF
}

build() {
    local name=$1 target=$2 suffix=''
    [[ $name != windows-* ]] || suffix=.exe
    [[ $name != windows-386 ]] || windows_386
    # У каждой цели свой каталог, поэтому они собираются одновременно.
    local command=zigbuild
    [[ $HOST != Darwin ]] || command=build
    CARGO_TARGET_DIR="$WORK/$target" CARGO_BUILD_JOBS="${JOBS:-4}" \
        cargo "$command" --release --locked -p ulov-server --bin ulov --target "$target"
    install -m 755 "$WORK/$target/$target/release/ulov$suffix" "$OUT/ulov-$name$suffix"
}

if [[ ${1:-} == --list ]]; then
    printf '%s\n' "${PLATFORMS[@]}"
    exit
fi
mkdir -p "$OUT" "$WORK/log"
if [[ ${1:-} == --one ]]; then
    shift
    if build "$@" > "$WORK/log/$1.log" 2>&1; then
        echo "готово  $1"
    else
        echo "ОШИБКА  $1, журнал — $WORK/log/$1.log"
        exit 1
    fi
    exit
fi

# Их читает crates/server/src/main.rs; видны в `ulov --version` и /version.
ULOV_VERSION="${VERSION:-$(git describe --tags --always --dirty 2>/dev/null || echo dev)}"
ULOV_GIT_SHA="$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
ULOV_GIT_BRANCH="$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)"
ULOV_BUILD_DATE="$(date -u +'%Y-%m-%d %H:%M:%S UTC')"
export ULOV_VERSION ULOV_GIT_SHA ULOV_GIT_BRANCH ULOV_BUILD_DATE

installed=$(rustup target list --installed)
selected=()
known=0
for platform in "${PLATFORMS[@]}"; do
    read -r name target <<< "$platform"
    [[ $# == 0 || " $* " == *" $name "* ]] || continue
    known=1
    if [[ $name == darwin-* && $HOST != Darwin && -z ${SDKROOT:-} ]]; then
        echo "пропуск $name: собирается на macOS или с SDK Apple (SDKROOT)"
    elif grep -qx "$target" <<< "$installed"; then
        selected+=("$platform")
        rm -f "$OUT/ulov-$name" "$OUT/ulov-$name.exe"
    else
        echo "пропуск $name: rustup target add $target"
    fi
done
[[ $known == 1 ]] || { echo "нет такой платформы: $*" >&2; exit 2; }
[[ ${#selected[@]} -gt 0 ]] || exit 1
cargo fetch --locked
status=0
printf '%s\n' "${selected[@]}" | xargs -P "${PARALLEL:-3}" -L 1 "$PWD/build-all.sh" --one || status=1
sum=(sha256sum)
command -v sha256sum > /dev/null || sum=(shasum -a 256)
(cd "$OUT" && "${sum[@]}" ulov-* > SHA256SUMS)
exit "$status"

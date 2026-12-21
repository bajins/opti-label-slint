#!/usr/bin/env bash
# 准备 Opti-Label 构建所需的便携工具（cmake / nasm / Strawberry Perl）到 %TEMP%/optilabel-tools。
#
# 设计要点：
# - 只写入 %TEMP%/optilabel-tools，绝不修改系统 PATH 或写入其他目录。
# - 已存在目标可执行文件时跳过下载，脚本可重复执行（幂等）。
# - 优先使用 unzip；若本机未安装（如 Git Bash 默认环境），回退到 PowerShell Expand-Archive。
# - 缺少工具时立即下载；Strawberry Perl 的下载/解压失败会清理其暂存目录，cmake/nasm 保持原有行为（重跑会先清空并重建暂存目录）。
# - 仅准备目录并打印 PATH/PERL 用法，不修改系统 PATH。
set -euo pipefail

CMAKE_VERSION="3.31.6"
NASM_VERSION="2.16.03"
STRAWBERRY_VERSION="5.42.3.2"
CMAKE_URL="https://github.com/Kitware/CMake/releases/download/v${CMAKE_VERSION}/cmake-${CMAKE_VERSION}-windows-x86_64.zip"
NASM_URL="https://www.nasm.us/pub/nasm/releasebuilds/${NASM_VERSION}/win64/nasm-${NASM_VERSION}-win64.zip"
STRAWBERRY_URL="https://github.com/StrawberryPerl/Perl-Dist-Strawberry/releases/download/SP_54232_64bit/strawberry-perl-${STRAWBERRY_VERSION}-64bit-portable.zip"

# Git Bash 下 TEMP 是 Windows 反斜杠路径（如 C:\Users\...\Temp），需要转成 POSIX 路径供 bash 使用。
if command -v cygpath >/dev/null 2>&1; then
  TEMP_POSIX="$(cygpath -u "${TEMP:-${TMPDIR:-/tmp}}")"
else
  TEMP_POSIX="${TEMP:-${TMPDIR:-/tmp}}"
fi
TOOLS_ROOT="$TEMP_POSIX/optilabel-tools"
mkdir -p "$TOOLS_ROOT"

# 将 POSIX 路径转为 Windows 路径（供 PowerShell Expand-Archive 使用）。
win_path() {
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -w "$1"
  else
    printf '%s' "$1"
  fi
}

# 解压 zip 压缩包到指定目录。
# $1: zip 文件路径；$2: 解压目标目录（自动创建）。
extract_zip() {
  local zip_file="$1"
  local dest_dir="$2"
  mkdir -p "$dest_dir"
  if command -v unzip >/dev/null 2>&1; then
    unzip -q -o "$zip_file" -d "$dest_dir"
  else
    powershell -NoProfile -Command \
      "Expand-Archive -LiteralPath '$(win_path "$zip_file")' -DestinationPath '$(win_path "$dest_dir")' -Force"
  fi
}

# 准备便携版 CMake：压缩包内含单层顶级目录 cmake-<ver>-windows-x86_64，去掉该层后放到 cmake/。
ensure_cmake() {
  if [ -f "$TOOLS_ROOT/cmake/bin/cmake.exe" ]; then
    echo "cmake 已就绪：$TOOLS_ROOT/cmake/bin/cmake.exe"
    return
  fi
  local stage="$TOOLS_ROOT/.staging-cmake"
  rm -rf "$stage"
  mkdir -p "$stage"
  echo "下载 CMake ${CMAKE_VERSION} ..."
  curl -fL --retry 3 -o "$stage/cmake.zip" "$CMAKE_URL"
  extract_zip "$stage/cmake.zip" "$stage/unpacked"
  # 压缩包顶层目录名为 cmake-<version>-windows-x86_64，定位后整体重命名为 TOOLS_ROOT/cmake。
  local inner
  inner="$(find "$stage/unpacked" -mindepth 1 -maxdepth 1 -type d -name 'cmake-*' | head -n 1)"
  if [ -z "$inner" ]; then
    echo "CMake 压缩包结构异常：未找到顶层 cmake-* 目录" >&2
    exit 1
  fi
  rm -rf "$TOOLS_ROOT/cmake"
  mv "$inner" "$TOOLS_ROOT/cmake"
  rm -rf "$stage"
  [ -f "$TOOLS_ROOT/cmake/bin/cmake.exe" ] || { echo "CMake 解压失败：未找到 bin/cmake.exe" >&2; exit 1; }
  echo "cmake 已就绪：$TOOLS_ROOT/cmake/bin/cmake.exe"
}

# 准备便携版 NASM：官方 win64 压缩包顶层即 nasm.exe；若含单层顶级目录则展平后放到 nasm/。
ensure_nasm() {
  if [ -f "$TOOLS_ROOT/nasm/nasm.exe" ]; then
    echo "nasm 已就绪：$TOOLS_ROOT/nasm/nasm.exe"
    return
  fi
  local stage="$TOOLS_ROOT/.staging-nasm"
  rm -rf "$stage"
  mkdir -p "$stage"
  echo "下载 NASM ${NASM_VERSION} ..."
  curl -fL --retry 3 -o "$stage/nasm.zip" "$NASM_URL"
  extract_zip "$stage/nasm.zip" "$stage/unpacked"
  rm -rf "$TOOLS_ROOT/nasm"
  if [ -f "$stage/unpacked/nasm.exe" ]; then
    mv "$stage/unpacked" "$TOOLS_ROOT/nasm"
  else
    local inner
    inner="$(find "$stage/unpacked" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
    mkdir -p "$TOOLS_ROOT/nasm"
    if [ -n "$inner" ]; then
      cp -R "$inner"/. "$TOOLS_ROOT/nasm/"
    fi
  fi
  rm -rf "$stage"
  [ -f "$TOOLS_ROOT/nasm/nasm.exe" ] || { echo "NASM 解压失败：未找到 nasm.exe" >&2; exit 1; }
  echo "nasm 已就绪：$TOOLS_ROOT/nasm/nasm.exe"
}

# 准备便携版 Strawberry Perl：portable zip 直接把 perl/ 等目录展开在压缩包根目录；
# 若压缩包含单层顶级目录，则展平该层后放到 strawberry/。
ensure_strawberry() {
  if [ -f "$TOOLS_ROOT/strawberry/perl/bin/perl.exe" ]; then
    echo "strawberry perl 已就绪：$TOOLS_ROOT/strawberry/perl/bin/perl.exe"
    return
  fi
  local stage="$TOOLS_ROOT/.staging-strawberry"
  rm -rf "$stage"
  mkdir -p "$stage"
  echo "下载 Strawberry Perl ${STRAWBERRY_VERSION} ..."
  if ! curl -fL --retry 3 -o "$stage/strawberry.zip" "$STRAWBERRY_URL"; then
    rm -rf "$stage"
    echo "Strawberry Perl 下载失败" >&2
    exit 1
  fi
  if ! extract_zip "$stage/strawberry.zip" "$stage/unpacked"; then
    rm -rf "$stage"
    echo "Strawberry Perl 解压失败" >&2
    exit 1
  fi
  # portable zip 直接在根展开；仍兼容含单层顶级目录（strawberry-*）的变体。
  local src="$stage/unpacked"
  if [ ! -f "$src/perl/bin/perl.exe" ]; then
    local inner
    inner="$(find "$src" -mindepth 1 -maxdepth 1 -type d -name 'strawberry*' | head -n 1)"
    if [ -z "$inner" ] || [ ! -f "$inner/perl/bin/perl.exe" ]; then
      rm -rf "$stage"
      echo "Strawberry Perl 压缩包结构异常：未找到 perl/bin/perl.exe" >&2
      exit 1
    fi
    src="$inner"
  fi
  rm -rf "$TOOLS_ROOT/strawberry"
  mv "$src" "$TOOLS_ROOT/strawberry"
  rm -rf "$stage"
  [ -f "$TOOLS_ROOT/strawberry/perl/bin/perl.exe" ] || { echo "Strawberry Perl 解压失败：未找到 perl/bin/perl.exe" >&2; exit 1; }
  echo "strawberry perl 已就绪：$TOOLS_ROOT/strawberry/perl/bin/perl.exe"
}

ensure_cmake
ensure_nasm
ensure_strawberry

cat <<EOF
工具已就绪：$TOOLS_ROOT

在构建命令前使用以下 PATH（仅当前 shell 生效，脚本不修改系统 PATH）：
export PATH="\$TEMP/optilabel-tools/cmake/bin:\$TEMP/optilabel-tools/nasm:\$PATH"
export PERL="\$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"

Git Bash 中 \$TEMP 为 Windows 路径，请改用：
export PATH="$TOOLS_ROOT/cmake/bin:$TOOLS_ROOT/nasm:\$PATH"
export PERL="$TOOLS_ROOT/strawberry/perl/bin/perl.exe"
EOF

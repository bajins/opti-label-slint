#!/usr/bin/env bash
# 准备 Opti-Label 构建所需的便携工具（cmake / nasm / Strawberry Perl / libclang）到 %TEMP%/optilabel-tools。
#
# 设计要点：
# - 只写入 %TEMP%/optilabel-tools，绝不修改系统 PATH 或写入其他目录。
# - 已存在目标可执行文件/动态库时跳过下载或安装，脚本可重复执行（幂等）。
# - 三个压缩包下载后先按固定 SHA256 常量（CMAKE_SHA256 / NASM_SHA256 / STRAWBERRY_SHA256）校验再解压；
#   下载、校验或解压失败时清理对应暂存目录（不触碰已安装工具），输出错误到 stderr 并以非零退出。
# - 校验优先使用 sha256sum；回退到 PowerShell Get-FileHash -Algorithm SHA256，比较时统一小写。
# - 优先使用 unzip；若本机未安装（如 Git Bash 默认环境），回退到 PowerShell Expand-Archive。
# - libclang 由 pip 按固定版本安装到独立目录（ocr-rs 的 bindgen 需要），不修改系统 Python 环境。
# - 缺少工具时立即下载/安装；仅准备目录并打印 PATH/PERL/LIBCLANG_PATH 用法，不修改系统 PATH。
set -euo pipefail

CMAKE_VERSION="3.31.6"
NASM_VERSION="2.16.03"
STRAWBERRY_VERSION="5.42.3.2"
LIBCLANG_VERSION="18.1.1"
CMAKE_URL="https://github.com/Kitware/CMake/releases/download/v${CMAKE_VERSION}/cmake-${CMAKE_VERSION}-windows-x86_64.zip"
NASM_URL="https://www.nasm.us/pub/nasm/releasebuilds/${NASM_VERSION}/win64/nasm-${NASM_VERSION}-win64.zip"
STRAWBERRY_URL="https://github.com/StrawberryPerl/Perl-Dist-Strawberry/releases/download/SP_54232_64bit/strawberry-perl-${STRAWBERRY_VERSION}-64bit-portable.zip"

# 三个固定版本压缩包的 SHA256（小写十六进制）；升级版本时须同步更新 URL、哈希与本仓库 docs/build-notes.md。
CMAKE_SHA256="d163cd3ab4959b0a53fa8988f2ddbd2e6c501658201e6a154386bad9dbe4f836"
NASM_SHA256="3ee4782247bcb874378d02f7eab4e294a84d3d15f3f6ee2de2f47a46aa7226e6"
STRAWBERRY_SHA256="102f1c85d0b12e3e03931e07bf755a12d556726fac2f1a5f18f64f09f74f1cca"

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

# 把字符串转义为 PowerShell 单引号字面量的内部内容（单引号双写），防止路径注入或解析失败。
# $1: 待转义的原始字符串；输出：转义后的文本（不含外层单引号）。
ps_quote() {
  local value="$1"
  printf '%s' "${value//\'/\'\'}"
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
    local ps_zip
    local ps_dest
    ps_zip="$(ps_quote "$(win_path "$zip_file")")"
    ps_dest="$(ps_quote "$(win_path "$dest_dir")")"
    powershell -NoProfile -Command \
      "Expand-Archive -LiteralPath '$ps_zip' -DestinationPath '$ps_dest' -Force"
  fi
}

# 计算文件 SHA256 并输出小写十六进制摘要。
# $1: 待校验文件路径；文件不存在或校验命令失败时返回非零。
sha256_of() {
  local file="$1"
  [ -f "$file" ] || return 1
  local digest
  if command -v sha256sum >/dev/null 2>&1; then
    # 经 stdin 读取，避免 Git Bash/Cygwin 对含反斜杠的文件名输出转义前缀（如 \hash *C:\...）。
    digest="$(sha256sum < "$file" 2>/dev/null | awk '{print $1}')" || return 1
  else
    # PowerShell 需要 Windows 路径；经 ps_quote 转义单引号以避免路径注入。
    local ps_path
    ps_path="$(ps_quote "$(win_path "$file")")"
    digest="$(powershell -NoProfile -Command \
      "(Get-FileHash -Algorithm SHA256 -LiteralPath '$ps_path').Hash" 2>/dev/null | tr -d '\r')" || return 1
  fi
  digest="$(printf '%s' "$digest" | tr 'A-F' 'a-f')"
  [[ "$digest" =~ ^[0-9a-f]{64}$ ]] || return 1
  printf '%s\n' "$digest"
}

# 校验文件 SHA256（期望值与实际值统一转小写比较）。
# $1: 待校验文件路径；$2: 期望的 SHA256；$3: 工具名称（用于错误信息）。
# 计算失败或不匹配时输出错误到 stderr 并返回非零。
verify_sha256() {
  local file="$1"
  local expected
  expected="$(printf '%s' "$2" | tr 'A-F' 'a-f')"
  local label="$3"
  local actual
  if ! actual="$(sha256_of "$file")"; then
    echo "${label} SHA256 校验失败：无法计算摘要（$file）" >&2
    return 1
  fi
  if [ "$actual" != "$expected" ]; then
    echo "${label} SHA256 不匹配：期望 $expected，实际 $actual（$file）" >&2
    return 1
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
  if ! curl -fL --retry 3 -o "$stage/cmake.zip" "$CMAKE_URL"; then
    rm -rf "$stage"
    echo "CMake 下载失败" >&2
    exit 1
  fi
  if ! verify_sha256 "$stage/cmake.zip" "$CMAKE_SHA256" "CMake"; then
    rm -rf "$stage"
    exit 1
  fi
  if ! extract_zip "$stage/cmake.zip" "$stage/unpacked"; then
    rm -rf "$stage"
    echo "CMake 解压失败" >&2
    exit 1
  fi
  # 压缩包顶层目录名为 cmake-<version>-windows-x86_64，定位后整体重命名为 TOOLS_ROOT/cmake。
  local inner
  inner="$(find "$stage/unpacked" -mindepth 1 -maxdepth 1 -type d -name 'cmake-*' | head -n 1)"
  if [ -z "$inner" ]; then
    rm -rf "$stage"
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
  if ! curl -fL --retry 3 -o "$stage/nasm.zip" "$NASM_URL"; then
    rm -rf "$stage"
    echo "NASM 下载失败" >&2
    exit 1
  fi
  if ! verify_sha256 "$stage/nasm.zip" "$NASM_SHA256" "NASM"; then
    rm -rf "$stage"
    exit 1
  fi
  if ! extract_zip "$stage/nasm.zip" "$stage/unpacked"; then
    rm -rf "$stage"
    echo "NASM 解压失败" >&2
    exit 1
  fi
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
  if ! verify_sha256 "$stage/strawberry.zip" "$STRAWBERRY_SHA256" "Strawberry Perl"; then
    rm -rf "$stage"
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

# 准备 libclang：ocr-rs 的 bindgen 需要 libclang.dll，按固定版本 pip 安装到独立目录。
# PyPI 的 libclang 包把原生库放在 clang/native/ 下，故 LIBCLANG_PATH 指向该目录。
ensure_libclang() {
  local target="$TOOLS_ROOT/libclang/clang/native/libclang.dll"
  if [ -f "$target" ]; then
    echo "libclang 已就绪：$target"
    return
  fi
  local python_cmd
  if command -v python >/dev/null 2>&1; then
    python_cmd=(python)
  elif command -v py >/dev/null 2>&1; then
    python_cmd=(py -3)
  else
    echo "libclang 安装失败：未找到 Python（python 或 py）" >&2
    exit 1
  fi
  echo "安装 libclang ${LIBCLANG_VERSION} ..."
  # pip 是原生 Windows 程序，--target 传 Windows 路径，避免 Git Bash 路径转换歧义。
  if ! "${python_cmd[@]}" -m pip install --disable-pip-version-check --no-warn-script-location \
    --target "$(win_path "$TOOLS_ROOT/libclang")" "libclang==${LIBCLANG_VERSION}"; then
    echo "libclang 安装失败" >&2
    exit 1
  fi
  [ -f "$target" ] || { echo "libclang 安装异常：未找到 clang/native/libclang.dll" >&2; exit 1; }
  echo "libclang 已就绪：$target"
}

ensure_cmake
ensure_nasm
ensure_strawberry
ensure_libclang

cat <<EOF
工具已就绪：$TOOLS_ROOT

在构建命令前使用以下 PATH（仅当前 shell 生效，脚本不修改系统 PATH）：
export PATH="\$TEMP/optilabel-tools/cmake/bin:\$TEMP/optilabel-tools/nasm:\$PATH"
export PERL="\$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"
export LIBCLANG_PATH="\$TEMP/optilabel-tools/libclang/clang/native"

Git Bash 中 \$TEMP 为 Windows 路径，请改用：
export PATH="$TOOLS_ROOT/cmake/bin:$TOOLS_ROOT/nasm:\$PATH"
export PERL="$TOOLS_ROOT/strawberry/perl/bin/perl.exe"
export LIBCLANG_PATH="$TOOLS_ROOT/libclang/clang/native"
EOF

#!/usr/bin/env python3
"""从本地 Ikonli Maven 包提取 Feather / Material Icons Outlined 字体与图标映射。

源项目 JavaFX 使用 Ikonli 12.4.0 的 Feather 与 Material2 图标包。本脚本读取 Maven
本地仓库中的图标包 jar 与 sources jar，完成以下生成（生成物提交到仓库，构建期不再
访问 Maven）：

- 复制两套字体到 ``crates/ol-app/ui/fonts/icons/``；
- 从 sources jar 的枚举源码解析源项目实际使用的 56 个 Feather 与 16 个 Material
  图标码点，生成 ``crates/ol-app/ui/icons/{feather,material}.slint`` 两个 Slint
  全局字符串常量；
- 生成字体许可证文件（Feather MIT、Material Icons Apache-2.0）。

图标名单来自源项目活动用法审计：对 ``src/main/java`` 执行
``grep -rhoE "Feather\\.[A-Z0-9_]+"`` 与 ``grep -rn "Material2"``，排除注释行后去重。
Material2 各变体（filled/outlined/round/sharp）共用同一套码点，渲染字体统一使用
MaterialIcons-Outlined.ttf，因此脚本会交叉校验各变体码点一致。

用法::

    python scripts/extract-ikonli-icons.py [--m2-repo PATH]
"""

from __future__ import annotations

import argparse
import re
import sys
import zipfile
from pathlib import Path

# Maven 本地仓库默认位置与两个图标包的版本目录。
DEFAULT_M2_REPO = Path.home() / ".m2" / "repository"
IKONLI_VERSION = "12.4.0"
FEATHER_PACK = Path("org/kordamp/ikonli/ikonli-feather-pack") / IKONLI_VERSION
MATERIAL2_PACK = Path("org/kordamp/ikonli/ikonli-material2-pack") / IKONLI_VERSION

# 字体在图标包 jar 内的资源路径。
FEATHER_FONT_MEMBER = "META-INF/resources/feather/4.28/fonts/feather.ttf"
MATERIAL_FONT_MEMBER = "META-INF/resources/material2/20200820/fonts/MaterialIcons-Outlined.ttf"

# 源项目实际使用的 Feather 枚举常量（56 个，按审计结果去重）。
FEATHER_USED = [
    "ACTIVITY",
    "ALERT_OCTAGON",
    "ALERT_TRIANGLE",
    "ALIGN_CENTER",
    "ALIGN_LEFT",
    "ALIGN_RIGHT",
    "ARROW_LEFT",
    "ARROW_RIGHT",
    "BAR_CHART_2",
    "BOLD",
    "BOOK",
    "BOX",
    "CHECK",
    "CHECK_SQUARE",
    "CHEVRONS_LEFT",
    "CHEVRONS_RIGHT",
    "CHEVRON_DOWN",
    "CHEVRON_LEFT",
    "CHEVRON_RIGHT",
    "COFFEE",
    "COLUMNS",
    "COPY",
    "DOWNLOAD",
    "EDIT_2",
    "EYE",
    "EYE_OFF",
    "FILE_TEXT",
    "FOLDER",
    "GRID",
    "HELP_CIRCLE",
    "IMAGE",
    "INFO",
    "ITALIC",
    "LAYOUT",
    "LINK_2",
    "LIST",
    "LOCK",
    "MINUS",
    "MORE_HORIZONTAL",
    "PIE_CHART",
    "PLAY",
    "PLUS",
    "PRINTER",
    "REFRESH_CW",
    "ROTATE_CCW",
    "SAVE",
    "SEARCH",
    "SLIDERS",
    "SQUARE",
    "TABLET",
    "TRASH_2",
    "TRENDING_UP",
    "TYPE",
    "UNDERLINE",
    "UPLOAD",
    "X",
]

# 源项目实际使用的 Material2 图标及其来源枚举类（16 个）。同一图标名的
# filled/outlined/round/sharp 码点一致，脚本会交叉校验后统一使用 Outlined 字体。
MATERIAL_USED = {
    "ACCOUNT_CIRCLE": "Material2OutlinedAL",
    "CHECK_CIRCLE": "Material2OutlinedAL",
    "DEVELOPER_MODE": "Material2OutlinedAL",
    "ERROR": "Material2OutlinedAL",
    "INFO": "Material2OutlinedAL",
    "CHEVRON_RIGHT": "Material2AL",
    "EXPAND_MORE": "Material2AL",
    "KEYBOARD_RETURN": "Material2AL",
    "SEARCH": "Material2MZ",
    "WB_SUNNY": "Material2MZ",
    "PRINT": "Material2OutlinedMZ",
    "SETTINGS": "Material2OutlinedMZ",
    "VERTICAL_ALIGN_BOTTOM": "Material2OutlinedMZ",
    "VERTICAL_ALIGN_CENTER": "Material2OutlinedMZ",
    "VERTICAL_ALIGN_TOP": "Material2OutlinedMZ",
    "VISIBILITY": "Material2OutlinedMZ",
}

# Material2 需要读取的枚举类：源用法涉及的 filled/outlined 四类，以及 round/sharp
# 全部变体用于码点一致性校验。
MATERIAL_ENUMS = [
    "Material2AL",
    "Material2MZ",
    "Material2OutlinedAL",
    "Material2OutlinedMZ",
    "Material2RoundAL",
    "Material2RoundMZ",
    "Material2SharpAL",
    "Material2SharpMZ",
]

# Java 枚举项格式：NAME("description", '\ue000')。
ENUM_ENTRY_RE = re.compile(
    r"^\s*([A-Z][A-Z0-9_]*)\(\"([^\"]+)\",\s*'\\u([0-9a-fA-F]{4})'\)",
    re.MULTILINE,
)

# Feather 图标字体许可证（Feather 图标由 Cole Bemis 以 MIT 许可发布）。
FEATHER_LICENSE = """\
Feather icons (feather.ttf)
Extracted from Ikonli 12.4.0 (ikonli-feather-pack), Feather 4.28.
https://github.com/feathericons/feather

The MIT License (MIT)

Copyright (c) 2013-2023 Cole Bemis

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"""

# Material Icons 字体许可证文件头部；正文使用 Apache-2.0 标准全文。
MATERIAL_LICENSE_HEADER = """\
Material Icons Outlined (MaterialIcons-Outlined.ttf)
Extracted from Ikonli 12.4.0 (ikonli-material2-pack), Material Icons 20200820.
https://github.com/google/material-design-icons

Copyright Google LLC. Licensed under the Apache License, Version 2.0.

"""


def read_zip_member(archive: Path, member: str) -> bytes:
    """读取 zip/jar 中的单个成员内容。

    形参 ``archive``：jar 文件路径；
    形参 ``member``：jar 内成员路径。
    """
    with zipfile.ZipFile(archive) as jar:
        return jar.read(member)


def parse_enum_source(source: str) -> dict[str, tuple[str, str]]:
    """解析 Ikonli 枚举源码为 ``常量名 -> (描述, 码点)`` 映射。

    形参 ``source``：枚举 Java 源码文本（UTF-8）。
    """
    entries: dict[str, tuple[str, str]] = {}
    for name, description, code in ENUM_ENTRY_RE.findall(source):
        entries[name] = (description, code.lower())
    if not entries:
        raise ValueError("枚举源码中没有解析到任何图标项")
    return entries


def feather_property_name(constant: str, description: str) -> str:
    """把 Feather 图标名转换为 Slint 属性名（snake_case）。

    源项目使用 Feather 的 ``-2`` 变体（bar-chart-2/edit-2/link-2/trash-2），
    Slint 侧统一使用去掉变体后缀的基础名（如 ``trash``），保持图标语义稳定。

    形参 ``constant``：枚举常量名；
    形参 ``description``：Ikonli 描述（形如 ``fth-trash-2``）。
    """
    prefix = "fth-"
    if not description.startswith(prefix):
        raise ValueError(f"{constant} 的描述不是 fth- 前缀：{description}")
    name = description[len(prefix) :].replace("-", "_")
    return name.removesuffix("_2")


def material_property_name(constant: str, description: str) -> str:
    """把 Material2 图标描述转换为 Slint 属性名。

    Ikonli 描述形如 ``mdoal-account_circle``，去掉变体前缀即图标名（已是 snake_case）。

    形参 ``constant``：枚举常量名；
    形参 ``description``：Ikonli 描述。
    """
    match = re.match(r"md[a-z]+-(.+)$", description)
    if match is None:
        raise ValueError(f"{constant} 的描述格式未知：{description}")
    return match.group(1)


def slint_escape(code: str) -> str:
    """把 4 位十六进制码点渲染为 Slint ``\\u{XXXX}`` 转义。

    形参 ``code``：4 位小写十六进制码点文本。
    """
    return f'"\\u{{{code}}}"'


def render_global(global_name: str, entries: dict[str, str], family: str, source_note: str) -> str:
    """生成一个 Slint 图标码点全局组件源码。

    形参 ``global_name``：Slint 全局名（FeatherIcons/MaterialIcons）；
    形参 ``entries``：``属性名 -> 码点`` 映射；
    形参 ``family``：字体族名（取自 TTF name 表）；
    形参 ``source_note``：生成来源说明。
    """
    lines = [
        f"// {source_note}",
        f"// 字体族名取自字体 name 表：\"{family}\"；本文件由 scripts/extract-ikonli-icons.py 生成，请勿手改。",
        f"export global {global_name} {{",
    ]
    for name in sorted(entries):
        lines.append(f"    out property <string> {name}: {slint_escape(entries[name])};")
    lines.append("}")
    return "\n".join(lines) + "\n"


def main() -> int:
    """执行提取与生成；返回进程退出码。

    失败时向标准错误输出原因并返回 1。
    """
    parser = argparse.ArgumentParser(description="从 Ikonli Maven 包提取图标字体与码点映射")
    parser.add_argument(
        "--m2-repo",
        type=Path,
        default=DEFAULT_M2_REPO,
        help=f"Maven 本地仓库路径（默认 {DEFAULT_M2_REPO}）",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    fonts_dir = repo_root / "crates/ol-app/ui/fonts/icons"
    icons_dir = repo_root / "crates/ol-app/ui/icons"
    feather_jar = args.m2_repo / FEATHER_PACK / f"ikonli-feather-pack-{IKONLI_VERSION}.jar"
    feather_sources = (
        args.m2_repo / FEATHER_PACK / f"ikonli-feather-pack-{IKONLI_VERSION}-sources.jar"
    )
    material_jar = args.m2_repo / MATERIAL2_PACK / f"ikonli-material2-pack-{IKONLI_VERSION}.jar"
    material_sources = (
        args.m2_repo / MATERIAL2_PACK / f"ikonli-material2-pack-{IKONLI_VERSION}-sources.jar"
    )
    for jar in (feather_jar, feather_sources, material_jar, material_sources):
        if not jar.is_file():
            print(f"缺少 Ikonli 包：{jar}", file=sys.stderr)
            return 1

    feather_entries = parse_enum_source(
        read_zip_member(
            feather_sources, "org/kordamp/ikonli/feather/Feather.java"
        ).decode("utf-8")
    )
    feather_codes: dict[str, str] = {}
    for constant in FEATHER_USED:
        if constant not in feather_entries:
            print(f"Feather 枚举缺少常量：{constant}", file=sys.stderr)
            return 1
        description, code = feather_entries[constant]
        feather_codes[feather_property_name(constant, description)] = code

    # Material2 各变体码点必须一致，否则不能统一用 Outlined 字体渲染。
    material_variants: dict[str, dict[str, str]] = {}
    for enum_name in MATERIAL_ENUMS:
        source = read_zip_member(
            material_sources, f"org/kordamp/ikonli/material2/{enum_name}.java"
        ).decode("utf-8")
        parsed = parse_enum_source(source)
        material_variants[enum_name] = {name: code for name, (_, code) in parsed.items()}
    material_codes: dict[str, str] = {}
    for constant, primary_enum in MATERIAL_USED.items():
        description, code = parse_enum_source(
            read_zip_member(
                material_sources, f"org/kordamp/ikonli/material2/{primary_enum}.java"
            ).decode("utf-8")
        )[constant]
        for enum_name, variant in material_variants.items():
            variant_code = variant.get(constant)
            if variant_code is not None and variant_code != code:
                print(
                    f"Material2 变体码点不一致：{constant} {primary_enum}={code} "
                    f"{enum_name}={variant_code}",
                    file=sys.stderr,
                )
                return 1
        material_codes[material_property_name(constant, description)] = code

    expected_feather = len(FEATHER_USED)
    expected_material = len(MATERIAL_USED)
    if len(feather_codes) != expected_feather or len(material_codes) != expected_material:
        print(
            f"图标去重后数量不符：Feather {len(feather_codes)}/{expected_feather}，"
            f"Material {len(material_codes)}/{expected_material}",
            file=sys.stderr,
        )
        return 1

    fonts_dir.mkdir(parents=True, exist_ok=True)
    icons_dir.mkdir(parents=True, exist_ok=True)

    (fonts_dir / "feather.ttf").write_bytes(read_zip_member(feather_jar, FEATHER_FONT_MEMBER))
    (fonts_dir / "MaterialIcons-Outlined.ttf").write_bytes(
        read_zip_member(material_jar, MATERIAL_FONT_MEMBER)
    )

    apache_license = read_zip_member(material_jar, "META-INF/LICENSE").decode("utf-8")
    (fonts_dir / "LICENSE-Feather.txt").write_text(FEATHER_LICENSE, encoding="utf-8")
    (fonts_dir / "LICENSE-MaterialIcons.txt").write_text(
        MATERIAL_LICENSE_HEADER + apache_license.rstrip() + "\n", encoding="utf-8"
    )

    (icons_dir / "feather.slint").write_text(
        render_global(
            "FeatherIcons",
            feather_codes,
            "FeatherIcons",
            "Feather 图标码点（Ikonli 12.4.0 / Feather 4.28，源项目活动用法 56 个）。\n"
            "// 源项目使用 feather 的 -2 变体（bar-chart-2/edit-2/link-2/trash-2），"
            "此处统一使用去掉变体后缀的基础名。",
        ),
        encoding="utf-8",
    )
    (icons_dir / "material.slint").write_text(
        render_global(
            "MaterialIcons",
            material_codes,
            "Material Icons Outlined",
            "Material Icons 码点（Ikonli 12.4.0 / Material Icons 20200820，源项目活动用法 16 个）。",
        ),
        encoding="utf-8",
    )

    print(f"Feather：{expected_feather} 个图标 -> ui/icons/feather.slint")
    print(f"Material：{expected_material} 个图标 -> ui/icons/material.slint")
    print(f"字体与许可证 -> {fonts_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

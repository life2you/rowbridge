#!/usr/bin/env bash
# RowBridge Linux 静态二进制一键安装脚本（安装 rowbridge-cli 与 rowbridge-mcp）
#
# 用法：
#   curl -fsSL https://raw.githubusercontent.com/life2you/rowbridge/main/scripts/install-linux.sh | bash
#   curl -fsSL https://raw.githubusercontent.com/life2you/rowbridge/main/scripts/install-linux.sh | bash -s -- --version v0.10.0 --dir /usr/local/bin
set -euo pipefail

OWNER="${OWNER:-life2you}"
REPO="${REPO:-rowbridge}"
VERSION=""
INSTALL_DIR=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)   VERSION="$2"; shift 2 ;;
    --version=*) VERSION="${1#*=}"; shift ;;
    --dir)       INSTALL_DIR="$2"; shift 2 ;;
    --dir=*)     INSTALL_DIR="${1#*=}"; shift ;;
    -h|--help)
      sed -n '2,8p' "$0"
      exit 0
      ;;
    *) echo "未知参数: $1" >&2; exit 1 ;;
  esac
done

OS="$(uname -s)"
if [[ "$OS" != "Linux" ]]; then
  echo "本脚本仅用于 Linux（当前系统: $OS）。macOS 请使用: brew install --cask life2you/tap/rowbridge" >&2
  exit 1
fi

ARCH_RAW="$(uname -m)"
case "$ARCH_RAW" in
  x86_64|amd64)  ARCH="amd64" ;;
  aarch64|arm64) ARCH="arm64" ;;
  *) echo "暂不支持的 CPU 架构: $ARCH_RAW" >&2; exit 1 ;;
esac

if [[ -z "$INSTALL_DIR" ]]; then
  if [[ "$(id -u)" -eq 0 ]] || [[ -w "/usr/local/bin" ]]; then
    INSTALL_DIR="/usr/local/bin"
  else
    INSTALL_DIR="${HOME}/.local/bin"
  fi
fi

if [[ -z "$VERSION" ]]; then
  echo "==> 获取最新 Release 版本..."
  VERSION="$(
    curl -fsSL "https://api.github.com/repos/$OWNER/$REPO/releases/latest" |
      sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1
  )"
  [[ -n "$VERSION" ]] || { echo "无法解析最新版本号，请通过 --version vX.Y.Z 显式指定" >&2; exit 1; }
fi

VER_NO_V="${VERSION#v}"
ARCHIVE="rowbridge_${VER_NO_V}_linux_${ARCH}.tar.gz"
BASE_URL="https://github.com/$OWNER/$REPO/releases/download/${VERSION}"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "==> 下载 $ARCHIVE ($VERSION)..."
curl -fL --retry 3 "$BASE_URL/$ARCHIVE" -o "$TMP_DIR/$ARCHIVE"

if curl -fsSL "$BASE_URL/SHA256SUMS" -o "$TMP_DIR/SHA256SUMS"; then
  EXPECTED="$(grep -E "[[:space:]](\./|dist-release/)?${ARCHIVE}\$" "$TMP_DIR/SHA256SUMS" | awk '{print $1}' | head -n1 || true)"
  if [[ -n "$EXPECTED" ]]; then
    if command -v sha256sum >/dev/null 2>&1; then
      ACTUAL="$(sha256sum "$TMP_DIR/$ARCHIVE" | awk '{print $1}')"
    else
      ACTUAL="$(shasum -a 256 "$TMP_DIR/$ARCHIVE" | awk '{print $1}')"
    fi
    if [[ "$ACTUAL" != "$EXPECTED" ]]; then
      echo "SHA256 校验失败！期望: $EXPECTED，实际: $ACTUAL" >&2
      exit 1
    fi
    echo "==> SHA256 校验通过"
  fi
fi

tar -xzf "$TMP_DIR/$ARCHIVE" -C "$TMP_DIR"
mkdir -p "$INSTALL_DIR"
install -m 0755 "$TMP_DIR/rowbridge-cli" "$INSTALL_DIR/rowbridge-cli"
install -m 0755 "$TMP_DIR/rowbridge-mcp" "$INSTALL_DIR/rowbridge-mcp"

echo "已安装到 $INSTALL_DIR:"
echo "  $("$INSTALL_DIR/rowbridge-cli" --version)"
echo "  $("$INSTALL_DIR/rowbridge-mcp" --version)"
if [[ ":$PATH:" != *":$INSTALL_DIR:"* ]]; then
  echo "提示：请将 $INSTALL_DIR 加入 PATH，例如：export PATH=\"$INSTALL_DIR:\$PATH\""
fi

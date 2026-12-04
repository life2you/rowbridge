# syntax=docker/dockerfile:1.7
# 多架构 Linux 静态镜像（amd64 / arm64）：包含 rowbridge-cli 与 rowbridge-mcp
#
# 构建示例：
#   docker build -t rowbridge:local .
#
# 使用示例：
#   docker run --rm -v "$PWD/data:/data" rowbridge:local connections list
#   docker run --rm -i -v "$PWD/data:/data" --entrypoint rowbridge-mcp rowbridge:local --saved-connections-only

FROM rust:1-alpine AS builder

RUN apk add --no-cache musl-dev gcc

WORKDIR /src

# 先拷贝清单与锁文件以最大化依赖层缓存
COPY Cargo.toml Cargo.lock ./
COPY crates/rowbridge-core/Cargo.toml crates/rowbridge-core/Cargo.toml
COPY crates/rowbridge-mcp/Cargo.toml crates/rowbridge-mcp/Cargo.toml
COPY crates/rowbridge-gpui/Cargo.toml crates/rowbridge-gpui/Cargo.toml
COPY src-tauri/Cargo.toml src-tauri/Cargo.toml

# 仅拷贝服务端编译所需的源码（跳过 GPUI 与 Tauri 源码实现，保留最小占位满足 workspace 解析）
COPY crates/rowbridge-core/src crates/rowbridge-core/src
COPY crates/rowbridge-mcp/src crates/rowbridge-mcp/src
RUN mkdir -p crates/rowbridge-gpui/src src-tauri/src \
 && printf 'fn main() {}\n' > crates/rowbridge-gpui/src/main.rs \
 && printf 'fn main() {}\n' > src-tauri/src/main.rs \
 && printf 'pub fn noop() {}\n' > src-tauri/src/lib.rs

# 显式传入 --target 使 RUSTFLAGS="+crt-static" 仅作用于目标产物，不影响宿主机 proc-macro（serde/clap/tokio）
# 使用 thin LTO 并顺序链接两个二进制，避免低内存（2GB）服务器 / Docker 构建机 OOM
ARG CARGO_BUILD_JOBS=4
RUN TARGET="$(rustc -vV | awk '/^host:/ {print $2}')" \
 && export RUSTFLAGS="-C target-feature=+crt-static" \
 && export CARGO_PROFILE_RELEASE_LTO=thin \
 && export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=4 \
 && cargo build --release --locked --target "$TARGET" -p rowbridge-core --bin rowbridge-cli \
 && cargo build --release --locked --target "$TARGET" -p rowbridge-mcp --bin rowbridge-mcp \
 && strip "target/$TARGET/release/rowbridge-cli" "target/$TARGET/release/rowbridge-mcp" \
 && cp "target/$TARGET/release/rowbridge-cli" /tmp/rowbridge-cli \
 && cp "target/$TARGET/release/rowbridge-mcp" /tmp/rowbridge-mcp

FROM alpine:3.21 AS runtime

RUN apk add --no-cache ca-certificates tzdata \
 && mkdir -p /data /jobs \
 && chmod 700 /data

COPY --from=builder /tmp/rowbridge-cli /usr/local/bin/rowbridge-cli
COPY --from=builder /tmp/rowbridge-mcp /usr/local/bin/rowbridge-mcp

ENV ROWBRIDGE_DATA_DIR=/data
ENV TZ=Asia/Shanghai

WORKDIR /data
VOLUME ["/data"]

ENTRYPOINT ["rowbridge-cli"]
CMD ["--help"]

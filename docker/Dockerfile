# syntax=docker/dockerfile:1

ARG ROS_DISTRO=jazzy

# ---------------------------------------------------------------------------
# moq-relay from crates.io
# ---------------------------------------------------------------------------
FROM rust:1-bookworm AS relay-build
ARG MOQ_RELAY_VERSION=0.22.0
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo install moq-relay --version ${MOQ_RELAY_VERSION} --locked --root /opt/moq

FROM debian:bookworm-slim AS relay
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=relay-build /opt/moq/bin/moq-relay /usr/local/bin/moq-relay
COPY docker/relay.toml /etc/moq/relay.toml
EXPOSE 4443/udp 4443/tcp
ENTRYPOINT ["moq-relay", "/etc/moq/relay.toml"]

# ---------------------------------------------------------------------------
# moqros workspace (needs a sourced ROS 2 environment for r2r)
# ---------------------------------------------------------------------------
FROM ros:${ROS_DISTRO}-ros-base AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
      curl ca-certificates clang libclang-dev pkg-config libvpx-dev libaom-dev \
    && rm -rf /var/lib/apt/lists/*
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
ENV PATH=/root/.cargo/bin:$PATH \
    # Only generate bindings for these message packages; data bridges handle only these types.
    IDL_PACKAGE_FILTER="std_msgs;sensor_msgs;geometry_msgs;nav_msgs;rosgraph_msgs;diagnostic_msgs"
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/root/.cargo/registry \
    --mount=type=cache,target=/src/target \
    . /opt/ros/${ROS_DISTRO}/setup.sh \
    && cargo build --release --workspace --locked --features moqros/av1 \
    && cp target/release/moqros-pub target/release/moqros-sub target/release/moqros-bridge \
          target/release/image_source /usr/local/bin/

FROM ros:${ROS_DISTRO}-ros-base AS ros
# libvpx's soname differs per Ubuntu release, so install whichever runtime package libvpx-dev pulls in.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ffmpeg libaom3 python3-numpy \
       $(apt-cache depends libvpx-dev | awk '/Depends: libvpx[0-9]/ {print $2}') \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/moqros-pub /usr/local/bin/moqros-sub /usr/local/bin/moqros-bridge \
     /usr/local/bin/image_source /usr/local/bin/
# The simulated robot of the teleop demo (docker/teleop.compose.yml).
COPY --chmod=755 examples/sim/teleop_sim.py /usr/local/bin/teleop_sim

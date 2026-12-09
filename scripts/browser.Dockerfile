FROM ubuntu:24.04 AS build
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    build-essential curl ca-certificates git python3 pkg-config cmake clang libclang-dev llvm-dev m4 perl \
    libfontconfig-dev libfreetype-dev libssl-dev libdbus-1-dev libudev-dev libxkbcommon-dev \
    libegl1-mesa-dev libgl1-mesa-dev libgles2-mesa-dev libgbm-dev libegl-mesa0 libgl1-mesa-dri \
    libx11-dev libxcb1-dev libwayland-dev libunwind-dev libharfbuzz-dev fonts-dejavu-core
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
ENV PATH=/root/.cargo/bin:$PATH
WORKDIR /work

FROM ubuntu:24.04 AS runtime
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    ca-certificates libfontconfig1 libfreetype6 libstdc++6 libegl1 libegl-mesa0 libgl1 libgles2 libgl1-mesa-dri \
    libunwind8 fontconfig fonts-dejavu-core fonts-droid-fallback && fc-cache -f && rm -rf /var/lib/apt/lists/*

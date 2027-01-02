ARG CI_IMAGE
FROM ${CI_IMAGE}
ARG NEXTEST_VERSION

ENV LANG=C.UTF-8 RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:${PATH}
WORKDIR /work

RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates curl git build-essential pkg-config \
      libgtk-4-dev libvte-2.91-gtk4-dev libadwaita-1-dev \
      libgtksourceview-5-dev libglib2.0-dev-bin xvfb xauth dbus-x11 python3 \
      mesa-utils gdb libxtst6 bubblewrap procps \
 && rm -rf /var/lib/apt/lists/*

RUN command -v cargo \
 || (curl -fsSL https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable)

RUN curl -fsSL "https://get.nexte.st/${NEXTEST_VERSION}/linux" | tar -xz -C "${CARGO_HOME}/bin"

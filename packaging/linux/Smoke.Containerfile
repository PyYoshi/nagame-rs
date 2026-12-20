# SPDX-License-Identifier: GPL-3.0-or-later
FROM docker.io/library/ubuntu:24.04@sha256:2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a
ENV DEBIAN_FRONTEND=noninteractive
# システムのlibheifとプラグインはあえて入れない。デコードにはAppImageの同梱分を使わせる。
RUN apt-get update && apt-get install -y --no-install-recommends \
        python3 libstdc++6 libvulkan1 mesa-vulkan-drivers xvfb xauth \
        fontconfig fonts-dejavu-core dbus-x11 \
    && rm -rf /var/lib/apt/lists/*

# SPDX-License-Identifier: GPL-3.0-or-later
FROM docker.io/library/ubuntu:24.04@sha256:b7521181b30c566b297c6b60a0a59124213353c05552c67c76285ffef2866486
ENV DEBIAN_FRONTEND=noninteractive
# システムのlibheifとプラグインはあえて入れない。デコードにはAppImageの同梱分を使わせる。
RUN apt-get update && apt-get install -y --no-install-recommends \
        python3 libstdc++6 libvulkan1 mesa-vulkan-drivers xvfb xauth \
        fontconfig fonts-dejavu-core dbus-x11 \
    && rm -rf /var/lib/apt/lists/*

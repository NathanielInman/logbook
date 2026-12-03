#!/usr/bin/env bash
# Ubuntu 24.04 does not package gtk4-layer-shell; build it from source.
# Installs both the shared and the static library under /usr/local. Also
# installs PipeWire's headers and libclang, which the pipewire crate's
# bindings are generated from.
set -euxo pipefail
# gtk4-layer-shell v1.3.0, by commit: a tag can be moved.
commit="${1:-1c963c51514581c41b9bdae08cdf69171265cdda}"
apt="sudo apt-get -o Acquire::Retries=5 -o Acquire::http::Timeout=30"
$apt update
$apt install -y libgtk-4-dev libwayland-dev wayland-protocols meson ninja-build \
  libpipewire-0.3-dev libspa-0.2-dev clang libclang-dev
git init -q /tmp/gtk4-layer-shell
cd /tmp/gtk4-layer-shell
git fetch --depth 1 https://github.com/wmww/gtk4-layer-shell "$commit"
git checkout -q FETCH_HEAD
meson setup build --prefix=/usr/local -Ddefault_library=both -Dintrospection=false -Dvapi=false -Dexamples=false -Ddocs=false -Dtests=false
ninja -C build
sudo ninja -C build install
sudo ldconfig

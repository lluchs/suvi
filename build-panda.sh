#!/usr/bin/env bash
set -e
set -o pipefail
set -x

# Disable all plugins, then enable selected plugins.
sed -i 's/^\w/#\0/' panda/panda/plugins/config.panda
for plugin in callstack_instr osi osi_linux; do
  sed -i 's/^#\('$plugin'\)$/\1/' panda/panda/plugins/config.panda
done

sed -i 's/std=c++11/std=c++17/' panda/rules.mak

mkdir -p panda/build
pushd panda/build
LLVM_CONFIG_BINARY=false "$BASH" ../build.sh x86_64-softmmu --disable-werror --disable-xen --disable-sdl --disable-gtk --disable-spice --disable-opengl
popd

if ! pip install -e panda/panda/python/core; then
  (cd panda/panda/python/core && ./create_panda_datatypes.py)
  echo "pip install failed, add $PWD/panda/panda/python/core to PYTHONPATH"
fi

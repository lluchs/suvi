#!/usr/bin/env bash
set -e
set -o pipefail
set -x

if ! [[ -d panda ]]; then
  git clone https://github.com/panda-re/panda
  git -C panda checkout v1.8.55
fi

# Set our plugin configuration.
rm panda/panda/plugins/config.panda
ln -s ../../../config.panda panda/panda/plugins/config.panda

sed -i 's/std=c++11/std=c++17/' panda/rules.mak

mkdir -p panda/build
pushd panda/build
LLVM_CONFIG_BINARY=false "$BASH" ../build.sh x86_64-softmmu --disable-werror --disable-xen --disable-sdl --disable-gtk --disable-spice --disable-opengl
popd

if ! pip install -e panda/panda/python/core; then
  (cd panda/panda/python/core && ./create_panda_datatypes.py)
  echo "pip install failed, add $PWD/panda/panda/python/core to PYTHONPATH"
fi

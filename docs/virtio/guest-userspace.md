<!-- SPDX-License-Identifier: MIT -->
# Guest NVIDIA userspace

- Use NVIDIA userspace matching the host driver exactly.
- Leandro supplies the guest RM/UVM interfaces; do not load NVIDIA's `nvidia.ko`
  or `nvidia_uvm.ko` in the guest.
- Display uses NVIDIA's `nvidia-modeset`/`nvidia-drm` built against Leandro.
- Installation: [Ubuntu](ubuntu-desktop.md),
  [NixOS compute](vm-preparation.md#nixos-userspace-after-boot).

## Missing libraries

`ldd` shows linked dependencies, but NVIDIA also loads libraries with `dlopen`.
Inspect both linked and runtime names; verify failures with `strace -e trace=file`.

```sh
objdump -p /path/to/libcuda.so.VERSION | grep NEEDED
```

- Check 32-bit and 64-bit loader paths separately.
- Repeat after adding libraries: each can introduce further dependencies.
- An ioctl trace cannot reveal a failed library-file lookup.
- NixOS uses its configured loader environment; Ubuntu uses `ldconfig`.

## GBM

- GBM resolves `<drivername>_gbm.so` using the DRM driver name, `nvidia-drm` here.
- Install the matching NVIDIA GBM backend for each required bit width.
- Missing 32-bit GBM support was suspected in a historical Steam failure; it
  did not explain the separate 64-bit Xwayland failure. See issue 22 in
  [Known issues](../../llm/design/virtio/open-questions.md).

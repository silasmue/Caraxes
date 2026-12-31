<!-- SPDX-License-Identifier: MIT -->
# Guest userspace audit, driver 610.43.03

- The staged 64-bit set resolved all referenced NVIDIA names after optional
  tile raster, NVVM, PKCS#11, debugger, OpenCL and Vulkan SC libraries were added.
- The 32-bit set gained NVVM, PTX JIT, tile raster and available video/GLES libraries.
- The host lacked 32-bit NVVM70, PKCS#11, PKCS#11 OpenSSL3, CUDA debugger and rtcore.
  Unresolved names remained `libnvidia-nvvm70.so.4`,
  `libnvidia-pkcs11-openssl3.so.610.43.03` and `libnvidia-pkcs11.so.610.43.03`.
- Without a 32-bit rtcore library, that setup could not provide it to 32-bit
  Vulkan acceleration-structure clients. Recheck availability on each driver.
- This audit describes that staged payload, not the current installation.

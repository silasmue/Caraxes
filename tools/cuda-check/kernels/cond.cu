// SPDX-License-Identifier: MIT
// The body of a loop in a graph; on its own because it needs a function of the driver.
extern "C" __global__ void again(unsigned *left, unsigned *rounds, cudaGraphConditionalHandle h) {
  ++*rounds;
  if (--*left == 0) cudaGraphSetConditional(h, 0);
}

# SPDX-License-Identifier: MIT
import time
t = time.time() + 4
n = 0
while time.time() < t:
    n += 1
print("sum", n)

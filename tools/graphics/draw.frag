#version 450
// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
// MASK makes the second pipeline of vk-draw-timing.c another program with another result.
layout(constant_id = 1) const uint MASK = 0;
layout(location = 0) flat in uint color;
layout(location = 0) out uint result;

void main()
{
    result = color ^ MASK;
}

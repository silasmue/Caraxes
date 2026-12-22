#version 450
// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
// One draw of vk-draw-timing.c: the vertex gives a position in pixels and a tag, the draw an
// origin, a depth and a tint. UNIFORM selects where the draw's data comes from.
layout(constant_id = 0) const bool UNIFORM = false;
struct Draw { vec2 origin; float depth; uint tint; };
layout(push_constant) uniform Push { Draw d; } push_data;
layout(set = 0, binding = 0) uniform Uniform { Draw d; } uniform_data;
layout(location = 0) in vec2 position;
layout(location = 1) in uint tag;
layout(location = 0) flat out uint color;

void main()
{
    Draw d;
    if (UNIFORM) d = uniform_data.d; else d = push_data.d;
    gl_Position = vec4((d.origin + position) / 512.0 - 1.0, d.depth, 1.0);
    color = tag ^ d.tint;
}

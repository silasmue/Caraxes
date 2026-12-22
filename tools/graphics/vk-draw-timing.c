// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
// Per-draw GPU cost, the Linux counterpart of tools/windows/d3d11-draw-timing.ps1. A frame is N
// small indexed draws into an offscreen image; an arm says in which memory the vertices and
// indices lie, whether every draw fetches its own or all fetch draw 0's, and what happens
// between two draws. The result is the slope of the GPU timestamps over N. Every frame's
// image is checked in full: host-visible data is rewritten before every frame, so a cache that
// keeps an old line shows up as a wrong pixel.
#include <errno.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <vulkan/vulkan.h>
#include "shaders.inc"

#define SIZE 1024u                     // the image: 32 x 32 cells of 32 pixels
#define GRID 32u
#define CELL 32u
#define INNER 16u                      // each draw tiles a 16 pixel square in the cell's middle
#define MARGIN 8u
#define MAX_DRAWS 1000u
#define MAX_QUADS 64u
#define DEPTH_LAYERS 128u              // full-image quads of the depth arms, at most
#define MASK UINT32_C(0x40000000)      // the second pipeline's (draw.frag)
#define UNIFORM_STRIDE 256u
#define WAIT_NS UINT64_C(10000000000)

enum memory { VRAM, BAR, HOST, HOST_CACHED, MEMORIES };
enum between { PLAIN, UNIFORM, PIPELINE, PASS, DEPTH_NEAR, DEPTH_FAR, BETWEENS };

static const char *const memory_names[MEMORIES] = {"vram", "bar", "host", "host-cached"};
static const char *const between_names[BETWEENS] = {"plain", "uniform", "pipeline", "pass",
                                                    "depth-near", "depth-far"};

struct arm { enum memory memory; int shared; enum between between; };

// Every memory with both data layouts; then what happens between draws, on shared data in
// video memory, so that nothing but that differs from the plain arm.
static const struct arm arms[] = {
    {VRAM, 0, PLAIN}, {VRAM, 1, PLAIN}, {BAR, 0, PLAIN}, {BAR, 1, PLAIN},
    {HOST, 0, PLAIN}, {HOST, 1, PLAIN}, {HOST_CACHED, 0, PLAIN}, {HOST_CACHED, 1, PLAIN},
    {VRAM, 1, UNIFORM}, {HOST, 1, UNIFORM}, {VRAM, 1, PIPELINE}, {VRAM, 1, PASS},
    {VRAM, 1, DEPTH_NEAR}, {VRAM, 1, DEPTH_FAR},
};

struct vertex { float x, y; uint32_t tag; };
struct draw { float x, y, depth; uint32_t tint; };

struct buffer { VkBuffer buffer; VkDeviceMemory memory; void *mapped; uint32_t type; };

struct options { uint32_t frames, warmup, quads, seconds; const char *only; };

struct gpu {
    VkInstance instance;
    VkPhysicalDevice physical;
    VkPhysicalDeviceProperties properties;
    VkPhysicalDeviceMemoryProperties memory;
    char driver[VK_MAX_DRIVER_INFO_SIZE];
    VkDevice device;
    VkQueue queue;
    uint32_t family, timestamp_bits;
    VkCommandPool pool;
    VkCommandBuffer commands;
    VkFence fence;
    VkQueryPool queries;
    VkImage color, depth;
    VkImageView color_view, depth_view;
    struct buffer readback, staging;
    VkDescriptorSetLayout set_layout;
    VkDescriptorPool descriptor_pool;
    VkDescriptorSet set;
    VkPipelineLayout layout;
    VkPipeline push, uniform, masked, layered;
};

// Offsets in an arm's one buffer: draws * quads quads, one full-image quad, the uniforms.
struct layout { VkDeviceSize index, full_index, uniform, bytes; uint32_t vertices, indices; };

static uint64_t now_ns(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * UINT64_C(1000000000) + (uint64_t)ts.tv_nsec;
}

_Noreturn static void failure(int code, const char *what)
{
    printf("{\"type\":\"failure\",\"exit\":%d,\"what\":\"%s\"}\n", code, what);
    fflush(stdout);
    _exit(code);
}

static void check(VkResult r, const char *what)
{
    if (r != VK_SUCCESS) {
        fprintf(stderr, "%s: VkResult %d\n", what, r);
        failure(r == VK_TIMEOUT || r == VK_ERROR_DEVICE_LOST ? 3 : 2, "Vulkan call failed");
    }
}
#define VK(call) check((call), #call)

static uint32_t parse_u32(const char *text, uint32_t min, uint32_t max)
{
    errno = 0;
    char *end = NULL;
    unsigned long n = strtoul(text, &end, 10);
    if (errno || *end || n < min || n > max) failure(2, "out-of-range numeric argument");
    return (uint32_t)n;
}

static void arm_name(const struct arm *a, char *out, size_t size)
{
    snprintf(out, size, "%s-%s-%s", memory_names[a->memory], a->shared ? "shared" : "own",
             between_names[a->between]);
}

static struct options parse(int argc, char **argv)
{
    struct options o = {.frames = 8, .warmup = 2, .quads = 64, .seconds = 60, .only = ""};
    for (int i = 1; i < argc; i++) {
        const char *value = i + 1 < argc ? argv[i + 1] : NULL;
        if (!strcmp(argv[i], "--frames") && value) o.frames = parse_u32(value, 1, 64);
        else if (!strcmp(argv[i], "--warmup") && value) o.warmup = parse_u32(value, 1, 16);
        else if (!strcmp(argv[i], "--quads") && value) o.quads = parse_u32(value, 1, MAX_QUADS);
        else if (!strcmp(argv[i], "--seconds") && value) o.seconds = parse_u32(value, 1, 120);
        else if (!strcmp(argv[i], "--only") && value) o.only = value;
        else {
            puts("usage: vk-draw-timing [--frames 1..64] [--warmup 1..16] [--quads 1|4|16|64]"
                 " [--only TEXT] [--seconds 1..120] | --self-test\n"
                 "--only runs the arms whose name holds TEXT. Output is JSONL. Exit 0=PASS,"
                 " 1=wrong image, 2=setup, 3=timeout/device lost.");
            failure(2, "unrecognized or incomplete argument");
        }
        i++;
    }
    if (o.quads != 1 && o.quads != 4 && o.quads != 16 && o.quads != 64)
        failure(2, "quads must be 1, 4, 16 or 64");
    return o;
}

static struct layout layout_of(uint32_t quads)
{
    struct layout l = {.vertices = 4 * quads, .indices = 6 * quads};
    l.index = (MAX_DRAWS * l.vertices + 4) * sizeof(struct vertex);
    l.full_index = l.index + MAX_DRAWS * l.indices * sizeof(uint16_t);
    l.uniform = (l.full_index + 6 * sizeof(uint16_t) + UNIFORM_STRIDE - 1) & ~(VkDeviceSize)(UNIFORM_STRIDE - 1);
    l.bytes = l.uniform + MAX_DRAWS * UNIFORM_STRIDE;
    return l;
}

static uint32_t tag_of(uint32_t frame, uint32_t draw)
{
    return ((frame * 0x9e3779b9u) ^ (draw * 0x85ebca6bu)) & ~MASK;
}

static uint32_t tint_of(uint32_t frame, uint32_t draw)
{
    return (frame * 0xc2b2ae35u + draw * 0x27d4eb2fu + 1) & ~MASK;
}

static struct draw draw_of(uint32_t frame, uint32_t i, uint32_t n, enum between between)
{
    struct draw d = {.tint = tint_of(frame, i)};
    if (between == DEPTH_NEAR || between == DEPTH_FAR) {
        uint32_t layer = between == DEPTH_NEAR ? i : n - 1 - i;
        d.depth = (float)(layer + 1) / (DEPTH_LAYERS + 2);
    } else {
        d.x = (float)(i % GRID * CELL + MARGIN);
        d.y = (float)(i / GRID * CELL + MARGIN);
    }
    return d;
}

static void quad(struct vertex *v, uint16_t *ix, uint32_t first, float x, float y, float step,
                 uint32_t tag)
{
    static const uint16_t corner[6] = {0, 1, 2, 2, 1, 3};
    for (uint32_t c = 0; c < 4; c++)
        v[c] = (struct vertex){x + (float)(c & 1) * step, y + (float)(c >> 1) * step, tag};
    for (uint32_t c = 0; c < 6; c++) ix[c] = (uint16_t)(first + corner[c]);
}

// The whole content of an arm's buffer for `frame`.
static void fill(uint8_t *out, const struct layout *l, uint32_t quads, uint32_t frame, uint32_t n,
                 enum between between)
{
    struct vertex *v = (struct vertex *)out;
    uint16_t *ix = (uint16_t *)(out + l->index);
    uint32_t side = quads == 64 ? 8 : quads == 16 ? 4 : quads == 4 ? 2 : 1;
    float step = (float)INNER / (float)side;
    for (uint32_t d = 0; d < MAX_DRAWS; d++)
        for (uint32_t q = 0; q < quads; q++)
            quad(v + d * l->vertices + 4 * q, ix + d * l->indices + 6 * q, 4 * q,
                 (float)(q % side) * step, (float)(q / side) * step, step, tag_of(frame, d));
    quad(v + MAX_DRAWS * l->vertices, (uint16_t *)(out + l->full_index), 0, 0, 0, SIZE,
         tag_of(frame, 0));
    for (uint32_t d = 0; d < n; d++) {
        struct draw u = draw_of(frame, d, n, between);
        memcpy(out + l->uniform + d * UNIFORM_STRIDE, &u, sizeof(u));
    }
}

// The pixel (x, y) after `n` draws of arm `a`; `data` is the frame the vertices are from.
static uint32_t expected(const struct arm *a, uint32_t data, uint32_t frame, uint32_t n,
                         uint32_t x, uint32_t y)
{
    if (a->between == DEPTH_NEAR || a->between == DEPTH_FAR)
        return n ? tag_of(data, 0) ^ tint_of(frame, a->between == DEPTH_NEAR ? 0 : n - 1) : 0;
    uint32_t i = y / CELL * GRID + x / CELL, cx = x % CELL - MARGIN, cy = y % CELL - MARGIN;
    if (i >= n || cx >= INNER || cy >= INNER) return 0;
    uint32_t color = tag_of(data, a->shared ? 0 : i) ^ tint_of(frame, i);
    return a->between == PIPELINE && (i & 1) ? color ^ MASK : color;
}

static uint64_t timestamp_delta(uint64_t start, uint64_t end, uint32_t bits)
{
    return bits == 64 ? end - start : (end - start) & ((UINT64_C(1) << bits) - 1);
}

static int compare_u64(const void *a, const void *b)
{
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return x < y ? -1 : x > y;
}

static double median(uint64_t *v, uint32_t n)
{
    qsort(v, n, sizeof(*v), compare_u64);
    return n & 1 ? (double)v[n / 2] : ((double)v[n / 2 - 1] + (double)v[n / 2]) / 2;
}

static double slope(const uint32_t *x, const double *y, uint32_t n)
{
    double sx = 0, sy = 0, sxx = 0, sxy = 0;
    for (uint32_t i = 0; i < n; i++) {
        sx += x[i];
        sy += y[i];
        sxx += (double)x[i] * x[i];
        sxy += x[i] * y[i];
    }
    return (n * sxy - sx * sy) / (n * sxx - sx * sx);
}

static int self_test(void)
{
    int ok = timestamp_delta(250, 5, 8) == 11 && timestamp_delta(UINT64_MAX - 3, 2, 64) == 6;
    uint64_t odd[3] = {9, 1, 5}, even[4] = {4, 1, 3, 2};
    ok &= median(odd, 3) == 5 && median(even, 4) == 2.5;
    uint32_t x[4] = {0, 250, 500, 1000};
    double y[4] = {10, 510, 1010, 2010};
    double s = slope(x, y, 4);
    ok &= s > 1.999 && s < 2.001;
    // Own data lies apart, the last index stays in the draw's vertices, the uniforms are last.
    struct layout l = layout_of(64);
    ok &= l.vertices == 256 && l.indices == 384 && l.uniform % UNIFORM_STRIDE == 0;
    uint8_t *b = calloc(1, l.bytes);
    if (!b) failure(2, "out of memory");
    fill(b, &l, 64, 3, 7, UNIFORM);
    const struct vertex *v = (const struct vertex *)b;
    const uint16_t *ix = (const uint16_t *)(b + l.index);
    ok &= v[256].tag == tag_of(3, 1) && v[255].x == INNER && v[255].y == INNER;
    ok &= ix[383] == 255 && ((const uint16_t *)(b + l.full_index))[5] == 3;
    struct draw d;
    memcpy(&d, b + l.uniform + 6 * UNIFORM_STRIDE, sizeof(d));
    ok &= d.x == 6 * CELL + MARGIN && d.y == MARGIN && d.tint == tint_of(3, 6);
    free(b);
    // Pixels: a cell's margin and a cell past the draws are clear; a stale vertex differs.
    struct arm own = {HOST, 0, PLAIN}, near = {VRAM, 1, DEPTH_NEAR}, alt = {VRAM, 1, PIPELINE};
    ok &= expected(&own, 1, 1, 2, 0, 0) == 0 && expected(&own, 1, 1, 2, 2 * CELL + MARGIN, MARGIN) == 0;
    ok &= expected(&own, 1, 1, 2, CELL + MARGIN, MARGIN) == (tag_of(1, 1) ^ tint_of(1, 1));
    ok &= expected(&own, 0, 1, 2, CELL + MARGIN, MARGIN) != expected(&own, 1, 1, 2, CELL + MARGIN, MARGIN);
    ok &= expected(&near, 0, 1, 9, 5, 5) == (tag_of(0, 0) ^ tint_of(1, 0));
    ok &= (expected(&alt, 0, 1, 2, CELL + MARGIN, MARGIN) & MASK) && !(expected(&alt, 0, 1, 2, MARGIN, MARGIN) & MASK);
    // The first layer of the near arm is the nearest, the last of the far arm.
    ok &= draw_of(0, 0, 9, DEPTH_NEAR).depth < draw_of(0, 8, 9, DEPTH_NEAR).depth;
    ok &= draw_of(0, 0, 9, DEPTH_FAR).depth > draw_of(0, 8, 9, DEPTH_FAR).depth;
    printf("{\"type\":\"self_test\",\"pass\":%s}\n", ok ? "true" : "false");
    return ok ? 0 : 1;
}

// The first memory type with all of `want` and none of `avoid`; UINT32_MAX without one.
static uint32_t memory_type(const struct gpu *g, uint32_t allowed, VkMemoryPropertyFlags want,
                            VkMemoryPropertyFlags avoid)
{
    for (uint32_t i = 0; i < g->memory.memoryTypeCount; i++) {
        VkMemoryPropertyFlags f = g->memory.memoryTypes[i].propertyFlags;
        if ((allowed & (1u << i)) && (f & want) == want && !(f & avoid)) return i;
    }
    return UINT32_MAX;
}

static uint32_t type_of(const struct gpu *g, uint32_t allowed, enum memory m)
{
    const VkMemoryPropertyFlags local = VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT,
        visible = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
        cached = VK_MEMORY_PROPERTY_HOST_CACHED_BIT;
    switch (m) {
    case VRAM: return memory_type(g, allowed, local, visible);
    case BAR: return memory_type(g, allowed, local | visible, 0);
    case HOST: return memory_type(g, allowed, visible, local | cached);
    default: return memory_type(g, allowed, visible | cached, local);
    }
}

// 0: this device has no memory of that sort for the buffer.
static int create_buffer(struct gpu *g, VkDeviceSize bytes, VkBufferUsageFlags usage,
                         enum memory m, struct buffer *b)
{
    VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = bytes,
                             .usage = usage, .sharingMode = VK_SHARING_MODE_EXCLUSIVE};
    memset(b, 0, sizeof(*b));
    VK(vkCreateBuffer(g->device, &bi, NULL, &b->buffer));
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(g->device, b->buffer, &req);
    b->type = type_of(g, req.memoryTypeBits, m);
    if (b->type == UINT32_MAX) {
        vkDestroyBuffer(g->device, b->buffer, NULL);
        return 0;
    }
    VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                               .allocationSize = req.size, .memoryTypeIndex = b->type};
    VK(vkAllocateMemory(g->device, &ai, NULL, &b->memory));
    VK(vkBindBufferMemory(g->device, b->buffer, b->memory, 0));
    if (m != VRAM) VK(vkMapMemory(g->device, b->memory, 0, VK_WHOLE_SIZE, 0, &b->mapped));
    return 1;
}

static void destroy_buffer(struct gpu *g, struct buffer *b)
{
    vkDestroyBuffer(g->device, b->buffer, NULL);
    vkFreeMemory(g->device, b->memory, NULL);
}

static void create_image(struct gpu *g, VkFormat format, VkImageUsageFlags usage,
                         VkImageAspectFlags aspect, VkImage *image, VkImageView *view)
{
    VkImageCreateInfo ii = {.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .imageType = VK_IMAGE_TYPE_2D, .format = format, .extent = {SIZE, SIZE, 1},
        .mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_OPTIMAL, .usage = usage};
    VK(vkCreateImage(g->device, &ii, NULL, image));
    VkMemoryRequirements req;
    vkGetImageMemoryRequirements(g->device, *image, &req);
    VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = req.size, .memoryTypeIndex = type_of(g, req.memoryTypeBits, VRAM)};
    if (ai.memoryTypeIndex == UINT32_MAX) failure(2, "no video memory type for the image");
    VkDeviceMemory memory;
    VK(vkAllocateMemory(g->device, &ai, NULL, &memory));
    VK(vkBindImageMemory(g->device, *image, memory, 0));
    VkImageViewCreateInfo vi = {.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = *image,
        .viewType = VK_IMAGE_VIEW_TYPE_2D, .format = format,
        .subresourceRange = {aspect, 0, 1, 0, 1}};
    VK(vkCreateImageView(g->device, &vi, NULL, view));
}

static VkPipeline create_pipeline(struct gpu *g, VkShaderModule vert, VkShaderModule frag,
                                  uint32_t uniform, uint32_t mask, int depth)
{
    VkSpecializationMapEntry ve = {0, 0, 4}, fe = {1, 0, 4};
    VkSpecializationInfo vs = {1, &ve, 4, &uniform}, fs = {1, &fe, 4, &mask};
    VkPipelineShaderStageCreateInfo stages[2] = {
        {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
         .stage = VK_SHADER_STAGE_VERTEX_BIT, .module = vert, .pName = "main", .pSpecializationInfo = &vs},
        {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
         .stage = VK_SHADER_STAGE_FRAGMENT_BIT, .module = frag, .pName = "main", .pSpecializationInfo = &fs},
    };
    VkVertexInputBindingDescription bind = {0, sizeof(struct vertex), VK_VERTEX_INPUT_RATE_VERTEX};
    VkVertexInputAttributeDescription attr[2] = {
        {0, 0, VK_FORMAT_R32G32_SFLOAT, 0}, {1, 0, VK_FORMAT_R32_UINT, 8}};
    VkPipelineVertexInputStateCreateInfo in = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
        .vertexBindingDescriptionCount = 1, .pVertexBindingDescriptions = &bind,
        .vertexAttributeDescriptionCount = 2, .pVertexAttributeDescriptions = attr};
    VkPipelineInputAssemblyStateCreateInfo ia = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
        .topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST};
    VkViewport viewport = {0, 0, SIZE, SIZE, 0, 1};
    VkRect2D scissor = {{0, 0}, {SIZE, SIZE}};
    VkPipelineViewportStateCreateInfo vp = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
        .viewportCount = 1, .pViewports = &viewport, .scissorCount = 1, .pScissors = &scissor};
    VkPipelineRasterizationStateCreateInfo rs = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
        .polygonMode = VK_POLYGON_MODE_FILL, .cullMode = VK_CULL_MODE_NONE, .lineWidth = 1};
    VkPipelineMultisampleStateCreateInfo ms = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
        .rasterizationSamples = VK_SAMPLE_COUNT_1_BIT};
    VkPipelineDepthStencilStateCreateInfo ds = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO,
        .depthTestEnable = depth, .depthWriteEnable = depth, .depthCompareOp = VK_COMPARE_OP_LESS};
    VkPipelineColorBlendAttachmentState ba = {.colorWriteMask = VK_COLOR_COMPONENT_R_BIT};
    VkPipelineColorBlendStateCreateInfo cb = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
        .attachmentCount = 1, .pAttachments = &ba};
    VkFormat format = VK_FORMAT_R32_UINT;
    VkPipelineRenderingCreateInfo ri = {.sType = VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO,
        .colorAttachmentCount = 1, .pColorAttachmentFormats = &format,
        .depthAttachmentFormat = depth ? VK_FORMAT_D32_SFLOAT : VK_FORMAT_UNDEFINED};
    VkGraphicsPipelineCreateInfo pi = {.sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
        .pNext = &ri, .stageCount = 2, .pStages = stages, .pVertexInputState = &in,
        .pInputAssemblyState = &ia, .pViewportState = &vp, .pRasterizationState = &rs,
        .pMultisampleState = &ms, .pDepthStencilState = &ds, .pColorBlendState = &cb,
        .layout = g->layout};
    VkPipeline pipeline;
    VK(vkCreateGraphicsPipelines(g->device, VK_NULL_HANDLE, 1, &pi, NULL, &pipeline));
    return pipeline;
}

static VkShaderModule create_module(struct gpu *g, const uint32_t *code, size_t bytes)
{
    VkShaderModuleCreateInfo mi = {.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
                                   .codeSize = bytes, .pCode = code};
    VkShaderModule m;
    VK(vkCreateShaderModule(g->device, &mi, NULL, &m));
    return m;
}

static void create_gpu(struct gpu *g)
{
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .pApplicationName = "owned-vk-draw-timing", .apiVersion = VK_API_VERSION_1_3};
    VkInstanceCreateInfo ii = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
    VK(vkCreateInstance(&ii, NULL, &g->instance));
    VkPhysicalDevice devices[16];
    uint32_t count = 16;
    VK(vkEnumeratePhysicalDevices(g->instance, &count, devices));
    for (uint32_t i = 0; i < count && !g->physical; i++) {
        VkPhysicalDeviceDriverProperties driver = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES};
        VkPhysicalDeviceProperties2 props = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &driver};
        vkGetPhysicalDeviceProperties2(devices[i], &props);
        if (props.properties.vendorID == 0x10de && driver.driverID == VK_DRIVER_ID_NVIDIA_PROPRIETARY &&
            props.properties.apiVersion >= VK_API_VERSION_1_3) {
            g->physical = devices[i];
            g->properties = props.properties;
            memcpy(g->driver, driver.driverInfo, sizeof(g->driver));
        }
    }
    if (!g->physical) failure(2, "no NVIDIA device with Vulkan 1.3");
    if (!(g->properties.limits.timestampPeriod > 0)) failure(2, "no timestamps");
    vkGetPhysicalDeviceMemoryProperties(g->physical, &g->memory);
    VkQueueFamilyProperties families[32];
    count = 32;
    vkGetPhysicalDeviceQueueFamilyProperties(g->physical, &count, families);
    for (g->family = 0; g->family < count; g->family++)
        if ((families[g->family].queueFlags & VK_QUEUE_GRAPHICS_BIT) && families[g->family].timestampValidBits) break;
    if (g->family == count) failure(2, "no graphics queue with timestamps");
    g->timestamp_bits = families[g->family].timestampValidBits;
    float priority = 1;
    VkDeviceQueueCreateInfo qi = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .queueFamilyIndex = g->family, .queueCount = 1, .pQueuePriorities = &priority};
    VkPhysicalDeviceVulkan13Features f13 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
        .synchronization2 = VK_TRUE, .dynamicRendering = VK_TRUE};
    VkDeviceCreateInfo di = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .pNext = &f13,
        .queueCreateInfoCount = 1, .pQueueCreateInfos = &qi};
    VK(vkCreateDevice(g->physical, &di, NULL, &g->device));
    vkGetDeviceQueue(g->device, g->family, 0, &g->queue);
    VkCommandPoolCreateInfo ci = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, .queueFamilyIndex = g->family};
    VK(vkCreateCommandPool(g->device, &ci, NULL, &g->pool));
    VkCommandBufferAllocateInfo ca = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = g->pool, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1};
    VK(vkAllocateCommandBuffers(g->device, &ca, &g->commands));
    VkFenceCreateInfo fi = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VK(vkCreateFence(g->device, &fi, NULL, &g->fence));
    VkQueryPoolCreateInfo qp = {.sType = VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO,
        .queryType = VK_QUERY_TYPE_TIMESTAMP, .queryCount = 2};
    VK(vkCreateQueryPool(g->device, &qp, NULL, &g->queries));
    create_image(g, VK_FORMAT_R32_UINT, VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
                 VK_IMAGE_ASPECT_COLOR_BIT, &g->color, &g->color_view);
    create_image(g, VK_FORMAT_D32_SFLOAT, VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT,
                 VK_IMAGE_ASPECT_DEPTH_BIT, &g->depth, &g->depth_view);
    if (!create_buffer(g, SIZE * SIZE * 4, VK_BUFFER_USAGE_TRANSFER_DST_BIT, HOST_CACHED, &g->readback) ||
        !create_buffer(g, layout_of(MAX_QUADS).bytes, VK_BUFFER_USAGE_TRANSFER_SRC_BIT, HOST_CACHED, &g->staging))
        failure(2, "no cached host memory");

    VkDescriptorSetLayoutBinding binding = {.descriptorType = VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC,
        .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_VERTEX_BIT};
    VkDescriptorSetLayoutCreateInfo li = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        .bindingCount = 1, .pBindings = &binding};
    VK(vkCreateDescriptorSetLayout(g->device, &li, NULL, &g->set_layout));
    VkDescriptorPoolSize ps = {VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC, 1};
    VkDescriptorPoolCreateInfo pi = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
        .maxSets = 1, .poolSizeCount = 1, .pPoolSizes = &ps};
    VK(vkCreateDescriptorPool(g->device, &pi, NULL, &g->descriptor_pool));
    VkDescriptorSetAllocateInfo sa = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
        .descriptorPool = g->descriptor_pool, .descriptorSetCount = 1, .pSetLayouts = &g->set_layout};
    VK(vkAllocateDescriptorSets(g->device, &sa, &g->set));
    VkPushConstantRange range = {VK_SHADER_STAGE_VERTEX_BIT, 0, sizeof(struct draw)};
    VkPipelineLayoutCreateInfo pl = {.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
        .setLayoutCount = 1, .pSetLayouts = &g->set_layout,
        .pushConstantRangeCount = 1, .pPushConstantRanges = &range};
    VK(vkCreatePipelineLayout(g->device, &pl, NULL, &g->layout));
    VkShaderModule vert = create_module(g, vert_spv, sizeof(vert_spv)),
                   frag = create_module(g, frag_spv, sizeof(frag_spv));
    g->push = create_pipeline(g, vert, frag, 0, 0, 0);
    g->uniform = create_pipeline(g, vert, frag, 1, 0, 0);
    g->masked = create_pipeline(g, vert, frag, 0, MASK, 0);
    g->layered = create_pipeline(g, vert, frag, 0, 0, 1);
}

static void full_barrier(VkCommandBuffer c, VkPipelineStageFlags2 to, VkAccessFlags2 access)
{
    VkMemoryBarrier2 mb = {.sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER_2,
        .srcStageMask = VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT, .srcAccessMask = VK_ACCESS_2_MEMORY_WRITE_BIT,
        .dstStageMask = to, .dstAccessMask = access};
    VkDependencyInfo di = {.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO,
        .memoryBarrierCount = 1, .pMemoryBarriers = &mb};
    vkCmdPipelineBarrier2(c, &di);
}

static void to_general(VkCommandBuffer c, VkImage image, VkImageAspectFlags aspect)
{
    VkImageMemoryBarrier2 ib = {.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
        .srcStageMask = VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT,
        .dstStageMask = VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT,
        .dstAccessMask = VK_ACCESS_2_MEMORY_READ_BIT | VK_ACCESS_2_MEMORY_WRITE_BIT,
        .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED,
        .newLayout = aspect == VK_IMAGE_ASPECT_COLOR_BIT ? VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL
                                                         : VK_IMAGE_LAYOUT_DEPTH_ATTACHMENT_OPTIMAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = image, .subresourceRange = {aspect, 0, 1, 0, 1}};
    VkDependencyInfo di = {.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO,
        .imageMemoryBarrierCount = 1, .pImageMemoryBarriers = &ib};
    vkCmdPipelineBarrier2(c, &di);
}

static void begin_pass(struct gpu *g, int depth, int clear)
{
    VkAttachmentLoadOp load = clear ? VK_ATTACHMENT_LOAD_OP_CLEAR : VK_ATTACHMENT_LOAD_OP_LOAD;
    VkRenderingAttachmentInfo ca = {.sType = VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
        .imageView = g->color_view, .imageLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        .loadOp = load, .storeOp = VK_ATTACHMENT_STORE_OP_STORE};
    VkRenderingAttachmentInfo da = {.sType = VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
        .imageView = g->depth_view, .imageLayout = VK_IMAGE_LAYOUT_DEPTH_ATTACHMENT_OPTIMAL,
        .loadOp = load, .storeOp = VK_ATTACHMENT_STORE_OP_STORE, .clearValue.depthStencil.depth = 1};
    VkRenderingInfo ri = {.sType = VK_STRUCTURE_TYPE_RENDERING_INFO,
        .renderArea = {{0, 0}, {SIZE, SIZE}}, .layerCount = 1,
        .colorAttachmentCount = 1, .pColorAttachments = &ca, .pDepthAttachment = depth ? &da : NULL};
    vkCmdBeginRendering(g->commands, &ri);
}

// Submit the recorded commands and wait; the time from the submit to the signalled fence.
static uint64_t run_commands(struct gpu *g)
{
    VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1,
                       .pCommandBuffers = &g->commands};
    VK(vkEndCommandBuffer(g->commands));
    VK(vkResetFences(g->device, 1, &g->fence));
    uint64_t t0 = now_ns();
    VK(vkQueueSubmit(g->queue, 1, &si, g->fence));
    VK(vkWaitForFences(g->device, 1, &g->fence, VK_TRUE, WAIT_NS));
    return now_ns() - t0;
}

static void begin_commands(struct gpu *g)
{
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    VK(vkBeginCommandBuffer(g->commands, &bi));
}

// One frame of `n` draws: the GPU time in ns in `gpu`, the submit-to-fence time in `wall`.
static void frame(struct gpu *g, const struct arm *a, const struct buffer *b, const struct layout *l,
                  uint32_t number, uint32_t n, uint64_t *gpu, uint64_t *wall)
{
    int depth = a->between == DEPTH_NEAR || a->between == DEPTH_FAR;
    VkCommandBuffer c = g->commands;
    begin_commands(g);
    vkCmdResetQueryPool(c, g->queries, 0, 2);
    to_general(c, g->color, VK_IMAGE_ASPECT_COLOR_BIT);
    to_general(c, g->depth, VK_IMAGE_ASPECT_DEPTH_BIT);
    VkDeviceSize zero = 0;
    vkCmdBindVertexBuffers(c, 0, 1, &b->buffer, &zero);
    vkCmdBindIndexBuffer(c, b->buffer, l->index, VK_INDEX_TYPE_UINT16);
    vkCmdBindPipeline(c, VK_PIPELINE_BIND_POINT_GRAPHICS,
                      depth ? g->layered : a->between == UNIFORM ? g->uniform : g->push);
    vkCmdWriteTimestamp2(c, VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT, g->queries, 0);
    begin_pass(g, depth, 1);
    for (uint32_t i = 0; i < n; i++) {
        if (a->between == PASS && i) {
            vkCmdEndRendering(c);
            full_barrier(c, VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT,
                         VK_ACCESS_2_MEMORY_READ_BIT | VK_ACCESS_2_MEMORY_WRITE_BIT);
            begin_pass(g, 0, 0);
        }
        if (a->between == PIPELINE)
            vkCmdBindPipeline(c, VK_PIPELINE_BIND_POINT_GRAPHICS, i & 1 ? g->masked : g->push);
        if (a->between == UNIFORM) {
            uint32_t offset = i * UNIFORM_STRIDE;
            vkCmdBindDescriptorSets(c, VK_PIPELINE_BIND_POINT_GRAPHICS, g->layout, 0, 1, &g->set, 1, &offset);
        } else {
            struct draw d = draw_of(number, i, n, a->between);
            vkCmdPushConstants(c, g->layout, VK_SHADER_STAGE_VERTEX_BIT, 0, sizeof(d), &d);
        }
        if (depth)
            vkCmdDrawIndexed(c, 6, 1, MAX_DRAWS * l->indices, (int32_t)(MAX_DRAWS * l->vertices), 0);
        else {
            uint32_t from = a->shared ? 0 : i;
            vkCmdDrawIndexed(c, l->indices, 1, from * l->indices, (int32_t)(from * l->vertices), 0);
        }
    }
    vkCmdEndRendering(c);
    vkCmdWriteTimestamp2(c, VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT, g->queries, 1);
    VkImageMemoryBarrier2 ib = {.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
        .srcStageMask = VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT, .srcAccessMask = VK_ACCESS_2_MEMORY_WRITE_BIT,
        .dstStageMask = VK_PIPELINE_STAGE_2_COPY_BIT, .dstAccessMask = VK_ACCESS_2_TRANSFER_READ_BIT,
        .oldLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, .newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = g->color, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
    VkDependencyInfo di = {.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO,
        .imageMemoryBarrierCount = 1, .pImageMemoryBarriers = &ib};
    vkCmdPipelineBarrier2(c, &di);
    VkBufferImageCopy copy = {.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1},
                              .imageExtent = {SIZE, SIZE, 1}};
    vkCmdCopyImageToBuffer(c, g->color, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, g->readback.buffer, 1, &copy);
    full_barrier(c, VK_PIPELINE_STAGE_2_HOST_BIT, VK_ACCESS_2_HOST_READ_BIT);
    *wall = run_commands(g);
    uint64_t t[2];
    VK(vkGetQueryPoolResults(g->device, g->queries, 0, 2, sizeof(t), t, sizeof(t[0]), VK_QUERY_RESULT_64_BIT));
    *gpu = (uint64_t)((double)timestamp_delta(t[0], t[1], g->timestamp_bits) *
                      (double)g->properties.limits.timestampPeriod);
}

static uint64_t wrong_pixels(const struct gpu *g, const struct arm *a, uint32_t data, uint32_t number,
                             uint32_t n)
{
    const uint32_t *p = g->readback.mapped;
    uint64_t wrong = 0;
    for (uint32_t y = 0; y < SIZE; y++)
        for (uint32_t x = 0; x < SIZE; x++) wrong += p[y * SIZE + x] != expected(a, data, number, n, x, y);
    return wrong;
}

static void upload(struct gpu *g, const struct buffer *b, VkDeviceSize bytes)
{
    begin_commands(g);
    VkBufferCopy copy = {.size = bytes};
    vkCmdCopyBuffer(g->commands, g->staging.buffer, b->buffer, 1, &copy);
    full_barrier(g->commands, VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT, VK_ACCESS_2_MEMORY_READ_BIT);
    run_commands(g);
}

// Run arm `a` and print its line; the number of wrong pixels.
static uint64_t run_arm(struct gpu *g, const struct options *o, const struct arm *a, uint32_t *number)
{
    static const uint32_t draws[4] = {0, 250, 500, 1000}, layers[4] = {0, 32, 64, 128};
    char name[64];
    arm_name(a, name, sizeof(name));
    struct layout l = layout_of(o->quads);
    struct buffer b;
    if (!create_buffer(g, l.bytes, VK_BUFFER_USAGE_VERTEX_BUFFER_BIT | VK_BUFFER_USAGE_INDEX_BUFFER_BIT |
                       VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT, a->memory, &b)) {
        printf("{\"type\":\"arm\",\"name\":\"%s\",\"skipped\":\"no such memory type\"}\n", name);
        return 0;
    }
    VkDescriptorBufferInfo di = {b.buffer, l.uniform, sizeof(struct draw)};
    VkWriteDescriptorSet w = {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = g->set,
        .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC, .pBufferInfo = &di};
    vkUpdateDescriptorSets(g->device, 1, &w, 0, NULL);
    const uint32_t *ns = a->between >= DEPTH_NEAR ? layers : draws;
    double gpu_us[4], wall_us[4];
    uint64_t wrong = 0;
    for (uint32_t k = 0; k < 4; k++) {
        uint64_t gpu[64], wall[64];
        for (uint32_t f = 0; f < o->warmup + o->frames; f++) {
            uint32_t id = ++*number;
            // The CPU writes host-visible data directly, before every frame.
            fill(b.mapped ? b.mapped : g->staging.mapped, &l, o->quads, id, ns[k], a->between);
            if (!b.mapped) upload(g, &b, l.bytes);
            uint32_t at = f < o->warmup ? 0 : f - o->warmup;
            frame(g, a, &b, &l, id, ns[k], &gpu[at], &wall[at]);
            wrong += wrong_pixels(g, a, id, id, ns[k]);
        }
        gpu_us[k] = median(gpu, o->frames) / 1000;
        wall_us[k] = median(wall, o->frames) / 1000;
    }
    printf("{\"type\":\"arm\",\"name\":\"%s\",\"memory_type\":%u,\"us_per_draw\":%.4f,\"draws\":[%u,%u,%u,%u],"
           "\"gpu_us\":[%.1f,%.1f,%.1f,%.1f],\"wall_us\":[%.1f,%.1f,%.1f,%.1f],\"wrong_pixels\":%" PRIu64 "}\n",
           name, b.type, slope(ns, gpu_us, 4), ns[0], ns[1], ns[2], ns[3], gpu_us[0], gpu_us[1], gpu_us[2],
           gpu_us[3], wall_us[0], wall_us[1], wall_us[2], wall_us[3], wrong);
    fflush(stdout);
    destroy_buffer(g, &b);
    return wrong;
}

int main(int argc, char **argv)
{
    if (argc == 2 && !strcmp(argv[1], "--self-test")) return self_test();
    struct options o = parse(argc, argv);
    alarm(o.seconds);
    uint64_t t0 = now_ns();
    static struct gpu g;
    create_gpu(&g);
    printf("{\"type\":\"device\",\"name\":\"%s\",\"driver\":\"%s\",\"quads\":%u,\"bytes_per_draw\":%zu,"
           "\"frames\":%u}\n", g.properties.deviceName, g.driver, o.quads,
           4 * o.quads * sizeof(struct vertex) + 6 * o.quads * sizeof(uint16_t), o.frames);
    uint32_t number = 0, run = 0;
    uint64_t wrong = 0;
    // The first arm once more in front, not counted: the clocks rise from idle under it.
    struct options warm = o;
    warm.frames = 16;
    printf("{\"type\":\"warmup\"}\n");
    wrong += run_arm(&g, &warm, &arms[1], &number);
    for (size_t i = 0; i < sizeof(arms) / sizeof(arms[0]); i++) {
        char name[64];
        arm_name(&arms[i], name, sizeof(name));
        if (!strstr(name, o.only)) continue;
        wrong += run_arm(&g, &o, &arms[i], &number);
        run++;
    }
    VK(vkDeviceWaitIdle(g.device));
    vkDestroyDevice(g.device, NULL);
    vkDestroyInstance(g.instance, NULL);
    printf("{\"type\":\"result\",\"pass\":%s,\"arms\":%u,\"wrong_pixels\":%" PRIu64 ",\"seconds\":%.1f}\n",
           wrong || !run ? "false" : "true", run, wrong, (double)(now_ns() - t0) / 1e9);
    return wrong || !run ? 1 : 0;
}

// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
// Does the GPU ever read old bytes of host memory? The CPU writes a pattern of its own for every
// round, a shader copies it twice, the CPU checks every word. In between the memory is rewritten
// in place, or freed and allocated again, so its pages come back in other places and sizes.
// Usage: vk-stale-read [seconds] [seed]. Exit 0: every word right, 1: wrong words, 2: set-up.
//        vk-stale-read 0 [seed]: how much the GPU keeps. The CPU rewrites the memory between two
//        reads of one submission without the barrier Vulkan asks for: old words are allowed here,
//        and none at all means that nothing was cached and the test above has shown nothing.
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <vulkan/vulkan.h>
#include "shaders.inc"

#define SLOTS 12
#define FLIP 0x5a5a5a5au
#define VK(call) check((call), #call, __LINE__)

struct slot {
    VkBuffer buffer[2];
    VkDeviceMemory memory[2];
    uint32_t *map[2];
    VkDescriptorSet set;
    uint32_t words, type, round;
};

static VkPhysicalDeviceMemoryProperties props;
static VkDevice dev;
static VkDescriptorPool pool;
static VkDescriptorSetLayout set_layout;
static uint64_t state;

static void check(VkResult r, const char *call, int line)
{
    if (r == VK_SUCCESS) return;
    printf("STALE error %s = %d, line %d\n", call, r, line);
    exit(2);
}

static uint32_t rnd(uint32_t n)
{
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    return (uint32_t)(state >> 20) % n;
}

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)t.tv_sec + (double)t.tv_nsec / 1e9;
}

// The round is in the high half: a wrong word tells which round it is from.
static uint32_t pattern(uint32_t round, uint32_t i)
{
    return round << 16 | ((i * 0x9e3779b1u >> 16) & 0xffff);
}

static void make(struct slot *s, uint32_t words, uint32_t type)
{
    s->words = words;
    s->type = type;
    VkDescriptorBufferInfo info[2];
    VkWriteDescriptorSet write[2];
    for (int k = 0; k < 2; k++) {
        VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = words * 4ull,
                                 .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT};
        VK(vkCreateBuffer(dev, &bi, NULL, &s->buffer[k]));
        VkMemoryRequirements req;
        vkGetBufferMemoryRequirements(dev, s->buffer[k], &req);
        if (!(req.memoryTypeBits >> type & 1)) check(VK_ERROR_UNKNOWN, "memory type of a buffer", __LINE__);
        VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                                   .allocationSize = req.size, .memoryTypeIndex = type};
        VK(vkAllocateMemory(dev, &ai, NULL, &s->memory[k]));
        VK(vkBindBufferMemory(dev, s->buffer[k], s->memory[k], 0));
        VK(vkMapMemory(dev, s->memory[k], 0, VK_WHOLE_SIZE, 0, (void **)&s->map[k]));
        info[k] = (VkDescriptorBufferInfo){s->buffer[k], 0, VK_WHOLE_SIZE};
    }
    VkDescriptorSetAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
                                      .descriptorPool = pool, .descriptorSetCount = 1, .pSetLayouts = &set_layout};
    VK(vkAllocateDescriptorSets(dev, &ai, &s->set));
    for (uint32_t k = 0; k < 2; k++)
        write[k] = (VkWriteDescriptorSet){.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = s->set, .dstBinding = k,
            .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .pBufferInfo = &info[k]};
    vkUpdateDescriptorSets(dev, 2, write, 0, NULL);
}

static void drop(struct slot *s)
{
    VK(vkFreeDescriptorSets(dev, pool, 1, &s->set));
    for (int k = 0; k < 2; k++) {
        vkDestroyBuffer(dev, s->buffer[k], NULL);
        vkFreeMemory(dev, s->memory[k], NULL);
    }
}

int main(int argc, char **argv)
{
    double seconds = argc > 1 ? atof(argv[1]) : 20;
    state = argc > 2 ? strtoull(argv[2], NULL, 0) : 1;
    state = state * 0x9e3779b97f4a7c15ull | 1;
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_2};
    VkInstanceCreateInfo ii = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
    VkInstance instance;
    VK(vkCreateInstance(&ii, NULL, &instance));
    VkPhysicalDevice devices[16], gpu = NULL;
    uint32_t n = 16;
    vkEnumeratePhysicalDevices(instance, &n, devices);
    VkPhysicalDeviceProperties p;
    for (uint32_t i = 0; i < n && !gpu; i++) {
        vkGetPhysicalDeviceProperties(devices[i], &p);
        if (p.vendorID == 0x10de) gpu = devices[i];
    }
    if (!gpu) check(VK_ERROR_UNKNOWN, "an NVIDIA device", __LINE__);
    vkGetPhysicalDeviceMemoryProperties(gpu, &props);
    // Host memory, coherent: written by the CPU and read by the GPU without a call in between.
    uint32_t types[VK_MAX_MEMORY_TYPES], ntypes = 0;
    for (uint32_t i = 0; i < props.memoryTypeCount; i++) {
        VkMemoryPropertyFlags f = props.memoryTypes[i].propertyFlags;
        if ((f & VK_MEMORY_PROPERTY_HOST_COHERENT_BIT) && !(f & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)) types[ntypes++] = i;
    }
    if (!ntypes) check(VK_ERROR_UNKNOWN, "coherent host memory", __LINE__);

    float priority = 1;
    VkDeviceQueueCreateInfo qi = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueCount = 1, .pQueuePriorities = &priority};
    VkDeviceCreateInfo di = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1, .pQueueCreateInfos = &qi};
    VK(vkCreateDevice(gpu, &di, NULL, &dev));
    VkQueue queue;
    vkGetDeviceQueue(dev, 0, 0, &queue);
    VkDescriptorSetLayoutBinding b[2];
    for (uint32_t k = 0; k < 2; k++)
        b[k] = (VkDescriptorSetLayoutBinding){k, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL};
    VkDescriptorSetLayoutCreateInfo li = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, .bindingCount = 2, .pBindings = b};
    VK(vkCreateDescriptorSetLayout(dev, &li, NULL, &set_layout));
    VkDescriptorPoolSize ps = {VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 2 * SLOTS};
    VkDescriptorPoolCreateInfo pi = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
        .flags = VK_DESCRIPTOR_POOL_CREATE_FREE_DESCRIPTOR_SET_BIT, .maxSets = SLOTS, .poolSizeCount = 1, .pPoolSizes = &ps};
    VK(vkCreateDescriptorPool(dev, &pi, NULL, &pool));
    VkPushConstantRange pc = {VK_SHADER_STAGE_COMPUTE_BIT, 0, 8};
    VkPipelineLayoutCreateInfo pli = {.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
        .setLayoutCount = 1, .pSetLayouts = &set_layout, .pushConstantRangeCount = 1, .pPushConstantRanges = &pc};
    VkPipelineLayout layout;
    VK(vkCreatePipelineLayout(dev, &pli, NULL, &layout));
    VkShaderModuleCreateInfo mi = {.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO, .codeSize = sizeof(stream_spv), .pCode = stream_spv};
    VkShaderModule module;
    VK(vkCreateShaderModule(dev, &mi, NULL, &module));
    VkComputePipelineCreateInfo ci = {.sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO, .layout = layout,
        .stage = {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_COMPUTE_BIT, .module = module, .pName = "main"}};
    VkPipeline pipeline;
    VK(vkCreateComputePipelines(dev, NULL, 1, &ci, NULL, &pipeline));
    VkCommandPoolCreateInfo cpi = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT};
    VkCommandPool cpool;
    VK(vkCreateCommandPool(dev, &cpi, NULL, &cpool));
    VkCommandBufferAllocateInfo cai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = cpool, .commandBufferCount = 1};
    VkCommandBuffer cb;
    VK(vkAllocateCommandBuffers(dev, &cai, &cb));
    VkFenceCreateInfo fi = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VkFence fence;
    VK(vkCreateFence(dev, &fi, NULL, &fence));

    struct slot slots[SLOTS] = {0};
    for (uint32_t t = 0; seconds <= 0 && t < ntypes; t++) {
        VkEventCreateInfo ei = {.sType = VK_STRUCTURE_TYPE_EVENT_CREATE_INFO};
        VkEvent event;
        VK(vkCreateEvent(dev, &ei, NULL, &event));
        struct slot *s = &slots[0];
        make(s, 65536, types[t]);
        for (uint32_t i = 0; i < s->words; i++) s->map[0][i] = pattern(1, i), s->map[1][i] = 0;
        VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
        VK(vkBeginCommandBuffer(cb, &bi));
        vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
        vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_COMPUTE, layout, 0, 1, &s->set, 0, NULL);
        uint32_t push[2] = {s->words, 1};
        vkCmdPushConstants(cb, layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, 8, push);
        vkCmdDispatch(cb, s->words / 1024, 1, 1);
        vkCmdWaitEvents(cb, 1, &event, VK_PIPELINE_STAGE_HOST_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, NULL, 0, NULL, 0, NULL);
        vkCmdDispatch(cb, s->words / 1024, 1, 1);
        VK(vkEndCommandBuffer(cb));
        VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb};
        VK(vkQueueSubmit(queue, 1, &si, fence));
        volatile uint32_t *out = s->map[1];
        double t0 = now();
        uint32_t first = 0;
        while (first < s->words && now() - t0 < 1) first += out[first] == (pattern(1, first) ^ FLIP);
        for (uint32_t i = 0; i < s->words; i++) s->map[0][i] = pattern(2, i);
        __sync_synchronize();
        VK(vkSetEvent(dev, event));
        VK(vkWaitForFences(dev, 1, &fence, VK_TRUE, 10000000000ull));
        VK(vkResetFences(dev, 1, &fence));
        uint32_t kept = 0, fresh = 0;
        for (uint32_t i = 0; i < s->words; i++) {
            kept += s->map[1][i] == (pattern(1, i) ^ FLIP);
            fresh += s->map[1][i] == (pattern(2, i) ^ FLIP);
        }
        printf("STALE control, memory type %u (flags %#x): first read done for %u words; of %u read again %u old, %u new\n",
               types[t], props.memoryTypes[types[t]].propertyFlags, first, s->words, kept, fresh);
        drop(s);
        s->words = 0;
        vkDestroyEvent(dev, event, NULL);
    }
    if (seconds <= 0) return 0;
    uint64_t bytes = 0, wrong = 0, old = 0, rewritten = 0, again = 0;
    uint32_t round = 0;
    for (double t0 = now(); now() - t0 < seconds && round < 0xfffe;) {
        struct slot *s = &slots[rnd(SLOTS)];
        round++;
        if (!s->words || rnd(3) == 0) {
            if (s->words) drop(s);
            make(s, 1024 * (1 + rnd(rnd(4) ? 64 : 1024)), types[rnd(ntypes)]);
            again++;
        } else {
            rewritten++;
        }
        for (uint32_t i = 0; i < s->words; i++) s->map[0][i] = pattern(round, i);
        VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
        VK(vkBeginCommandBuffer(cb, &bi));
        vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
        vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_COMPUTE, layout, 0, 1, &s->set, 0, NULL);
        uint32_t push[2] = {s->words, 1};
        vkCmdPushConstants(cb, layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, 8, push);
        VkMemoryBarrier mb = {.sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER, .srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT,
                              .dstAccessMask = VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_HOST_READ_BIT};
        for (int k = 0; k < 2; k++) { // the second pass finds the lines of the first
            vkCmdDispatch(cb, (s->words + 1023) / 1024, 1, 1);
            vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &mb, 0, NULL, 0, NULL);
        }
        VK(vkEndCommandBuffer(cb));
        VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb};
        VK(vkQueueSubmit(queue, 1, &si, fence));
        VK(vkWaitForFences(dev, 1, &fence, VK_TRUE, 10000000000ull));
        VK(vkResetFences(dev, 1, &fence));
        uint64_t before = wrong;
        for (uint32_t i = 0; i < s->words; i++) {
            uint32_t got = s->map[1][i] ^ FLIP;
            if (got == pattern(round, i)) continue;
            uint32_t from = got >> 16;
            if (wrong++ - before < 1)
                printf("STALE BAD round %u, word %u of %u, memory type %u: %#x, that is %s round %u\n", round, i, s->words, s->type,
                       got, from < round && got == pattern(from, i) ? "the same word of" : "no word of", from);
            old += from < round && got == pattern(from, i);
        }
        bytes += s->words * 4ull;
        s->round = round;
    }
    for (int i = 0; i < SLOTS; i++)
        if (slots[i].words) drop(&slots[i]);
    printf("STALE %s: %u rounds (%" PRIu64 " rewritten in place, %" PRIu64 " allocated), %" PRIu64 " MiB, %u memory types, %"
           PRIu64 " wrong words, %" PRIu64 " of them from an earlier round\n",
           wrong ? "BAD" : "ok", round, rewritten, again, bytes >> 20, ntypes, wrong, old);
    return wrong != 0;
}

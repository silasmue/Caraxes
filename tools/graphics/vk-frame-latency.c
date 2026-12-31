// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
// What a busy VM costs the host's desktop: like a compositor, submit a little GPU work at every
// frame of a 60 Hz screen and measure how long it takes until it is done. A frame that needs
// more than one period would have been shown late.
// Usage: vk-frame-latency [seconds] [iterations of alu.comp] [Hz]
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <vulkan/vulkan.h>
#include "shaders.inc"

#define WORDS 262144u
#define VK(call) check((call), #call, __LINE__)

static void check(VkResult r, const char *call, int line)
{
    if (r == VK_SUCCESS) return;
    printf("LATENCY error %s = %d, line %d\n", call, r, line);
    exit(2);
}

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)t.tv_sec + (double)t.tv_nsec / 1e9;
}

static int order(const void *a, const void *b)
{
    double x = *(const double *)a, y = *(const double *)b;
    return (x > y) - (x < y);
}

int main(int argc, char **argv)
{
    double seconds = argc > 1 ? atof(argv[1]) : 20, period = 1 / (argc > 3 ? atof(argv[3]) : 60);
    uint32_t push[2] = {WORDS, argc > 2 ? (uint32_t)atoi(argv[2]) : 1000};
    if (seconds <= 0 || seconds > 3600 || period <= 0) return 2;
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_2};
    VkInstanceCreateInfo ii = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
    VkInstance instance;
    VK(vkCreateInstance(&ii, NULL, &instance));
    VkPhysicalDevice devices[16], gpu = NULL;
    uint32_t n = 16;
    vkEnumeratePhysicalDevices(instance, &n, devices);
    for (uint32_t i = 0; i < n && !gpu; i++) {
        VkPhysicalDeviceProperties p;
        vkGetPhysicalDeviceProperties(devices[i], &p);
        if (p.vendorID == 0x10de) gpu = devices[i];
    }
    if (!gpu) check(VK_ERROR_UNKNOWN, "an NVIDIA device", __LINE__);
    float priority = 1;
    VkDeviceQueueCreateInfo qi = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueCount = 1, .pQueuePriorities = &priority};
    VkDeviceCreateInfo di = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1, .pQueueCreateInfos = &qi};
    VkDevice dev;
    VK(vkCreateDevice(gpu, &di, NULL, &dev));
    VkQueue queue; // family 0: the graphics engine, as a compositor's
    vkGetDeviceQueue(dev, 0, 0, &queue);

    VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = WORDS * 8ull, .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT};
    VkBuffer buffer;
    VK(vkCreateBuffer(dev, &bi, NULL, &buffer));
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(dev, buffer, &req);
    VkPhysicalDeviceMemoryProperties props;
    vkGetPhysicalDeviceMemoryProperties(gpu, &props);
    uint32_t type = 0;
    while (type < props.memoryTypeCount && !((req.memoryTypeBits >> type & 1) && (props.memoryTypes[type].propertyFlags & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT))) type++;
    VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = req.size, .memoryTypeIndex = type};
    VkDeviceMemory memory;
    VK(vkAllocateMemory(dev, &ai, NULL, &memory));
    VK(vkBindBufferMemory(dev, buffer, memory, 0));

    VkDescriptorSetLayoutBinding b[2];
    for (uint32_t k = 0; k < 2; k++)
        b[k] = (VkDescriptorSetLayoutBinding){k, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL};
    VkDescriptorSetLayoutCreateInfo li = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, .bindingCount = 2, .pBindings = b};
    VkDescriptorSetLayout set_layout;
    VK(vkCreateDescriptorSetLayout(dev, &li, NULL, &set_layout));
    VkDescriptorPoolSize ps = {VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 2};
    VkDescriptorPoolCreateInfo pi = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, .maxSets = 1, .poolSizeCount = 1, .pPoolSizes = &ps};
    VkDescriptorPool pool;
    VK(vkCreateDescriptorPool(dev, &pi, NULL, &pool));
    VkDescriptorSetAllocateInfo si = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO, .descriptorPool = pool, .descriptorSetCount = 1, .pSetLayouts = &set_layout};
    VkDescriptorSet set;
    VK(vkAllocateDescriptorSets(dev, &si, &set));
    VkDescriptorBufferInfo info[2] = {{buffer, 0, WORDS * 4ull}, {buffer, WORDS * 4ull, WORDS * 4ull}};
    VkWriteDescriptorSet write[2];
    for (uint32_t k = 0; k < 2; k++)
        write[k] = (VkWriteDescriptorSet){.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = set, .dstBinding = k,
            .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .pBufferInfo = &info[k]};
    vkUpdateDescriptorSets(dev, 2, write, 0, NULL);
    VkPushConstantRange pc = {VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(push)};
    VkPipelineLayoutCreateInfo pli = {.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
        .setLayoutCount = 1, .pSetLayouts = &set_layout, .pushConstantRangeCount = 1, .pPushConstantRanges = &pc};
    VkPipelineLayout layout;
    VK(vkCreatePipelineLayout(dev, &pli, NULL, &layout));
    VkShaderModuleCreateInfo mi = {.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO, .codeSize = sizeof(alu_spv), .pCode = alu_spv};
    VkShaderModule module;
    VK(vkCreateShaderModule(dev, &mi, NULL, &module));
    VkComputePipelineCreateInfo ci = {.sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO, .layout = layout,
        .stage = {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_COMPUTE_BIT, .module = module, .pName = "main"}};
    VkPipeline pipeline;
    VK(vkCreateComputePipelines(dev, NULL, 1, &ci, NULL, &pipeline));
    VkCommandPoolCreateInfo cpi = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
    VkCommandPool cpool;
    VK(vkCreateCommandPool(dev, &cpi, NULL, &cpool));
    VkCommandBufferAllocateInfo cai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = cpool, .commandBufferCount = 1};
    VkCommandBuffer cb;
    VK(vkAllocateCommandBuffers(dev, &cai, &cb));
    VkCommandBufferBeginInfo begin = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    VK(vkBeginCommandBuffer(cb, &begin));
    vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
    vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_COMPUTE, layout, 0, 1, &set, 0, NULL);
    vkCmdPushConstants(cb, layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(push), push);
    vkCmdDispatch(cb, WORDS / 256, 1, 1);
    VK(vkEndCommandBuffer(cb));
    VkFenceCreateInfo fi = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VkFence fence;
    VK(vkCreateFence(dev, &fi, NULL, &fence));

    uint32_t most = (uint32_t)(seconds / period) + 1, count = 0, late = 0;
    double *ms = malloc(most * sizeof(*ms)), start = now();
    if (!ms) return 2;
    for (double next = start; count < most && next - start < seconds; next += period) {
        double wait = next - now();
        if (wait > 0) {
            struct timespec t = {(time_t)wait, (long)((wait - (double)(time_t)wait) * 1e9)};
            nanosleep(&t, NULL);
        } else {
            while (next + period < now()) next += period; // the frames that were missed
        }
        double t0 = now();
        VkSubmitInfo submit = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb};
        VK(vkQueueSubmit(queue, 1, &submit, fence));
        VK(vkWaitForFences(dev, 1, &fence, VK_TRUE, 10000000000ull));
        ms[count] = (now() - t0) * 1000;
        late += ms[count++] > period * 1000;
        VK(vkResetFences(dev, 1, &fence));
    }
    qsort(ms, count, sizeof(*ms), order);
    printf("LATENCY %u frames of %u iterations: p50 %.2f ms, p95 %.2f, p99 %.2f, max %.2f; %u later than %.1f ms\n", count, push[1],
           ms[count / 2], ms[count * 95 / 100], ms[count * 99 / 100], ms[count - 1], late, period * 1000);
    return 0;
}

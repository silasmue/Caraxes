// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
/*
 * vk-sparse: GPU reads and writes of sparse VA (docs/vfio/memory-model.md §8). A sparse
 * buffer's unbound regions are sparse GMMU entries in the guest's page tables: the card
 * reads zero through them and drops a write, without a fault. The shadow mirrors them as
 * sparse host VA (shadow.rs "Sparse ranges", 2026-10-13).
 *
 * RUN IT ONLY AGAINST A DEVICE WITH THAT MIRROR. Without it the first case does not fault: it
 * stalls the host's GR until the context-switch timeout (host Xid 109 after 4.29 s, run L1 of
 * 2026-10-13), and the host desktop freezes for that long.
 *
 * The buffer is 64 MiB with SPARSE_BINDING and SPARSE_RESIDENCY. Each step runs on the GPU
 * and is checked on the CPU through a host-visible buffer:
 *   1  copy from unbound regions (start, a 64 KiB page inside, across 2 MiB, the end): zero
 *   2  bind 1 MiB, write a pattern into it and read it back (the control: bound memory works)
 *   3  copy a pattern into an unbound region, read it back: zero (the write is dropped)
 *   4  compute shader: read an unbound region (zero) and the bound one (the pattern)
 *   5  compute shader: write an unbound region, read it back: zero
 *   6  sparse to mapped: bind memory where step 1 read zero; pattern in, pattern out, and
 *      the unbound VA beside it still reads zero
 *   7  mapped to sparse: unbind it again; it reads zero, the first binding still its pattern
 * A step that loses the device (VK_ERROR_DEVICE_LOST after a fault) fails and ends the run.
 *
 * Build (the guest needs only libvulkan.so.1; headers from the host tree if it has none):
 *   glslangValidator -V --vn sparse_comp -o sparse_comp.h sparse.comp
 *   cc -O1 -o vk-sparse vk-sparse.c -l:libvulkan.so.1
 * Exit 0: every step passed.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vulkan.h>

#include "sparse_comp.h"

#define MIB (1024ull * 1024ull)
#define SPARSE_SIZE (64 * MIB)
#define STAGE_SIZE (2 * MIB)
#define CHECK(call)                                                          \
    do {                                                                     \
        VkResult r_ = (call);                                                \
        if (r_ != VK_SUCCESS) {                                              \
            printf("FATAL %s -> %d (line %d)\n", #call, (int)r_, __LINE__);  \
            printf("SPARSE-TEST: aborted, %d pass, %d fail\n", n_pass, n_fail + 1); \
            exit(2);                                                         \
        }                                                                    \
    } while (0)

static int n_pass, n_fail;
static VkDevice dev;
static VkQueue queue;
static VkCommandPool pool;
static VkBuffer sparse, stage;
static uint8_t *stage_map;
static VkPipeline pipe;
static VkPipelineLayout pipe_layout;
static VkDescriptorSet dset;

static void result(const char *what, int ok, const char *detail)
{
    printf("%s  %s%s%s\n", ok ? "PASS" : "FAIL", what, detail[0] ? ": " : "", detail);
    fflush(stdout);
    if (ok)
        n_pass++;
    else
        n_fail++;
}

/* Run one command buffer and wait; a lost device ends the run. */
static void run(void (*fill)(VkCommandBuffer, void *), void *arg, const char *what)
{
    VkCommandBufferAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                                      .commandPool = pool,
                                      .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                                      .commandBufferCount = 1};
    VkCommandBuffer cb;
    CHECK(vkAllocateCommandBuffers(dev, &ai, &cb));
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                                   .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    CHECK(vkBeginCommandBuffer(cb, &bi));
    fill(cb, arg);
    CHECK(vkEndCommandBuffer(cb));
    VkFenceCreateInfo fi = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VkFence fence;
    CHECK(vkCreateFence(dev, &fi, NULL, &fence));
    VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb};
    VkResult r = vkQueueSubmit(queue, 1, &si, fence);
    if (r == VK_SUCCESS)
        r = vkWaitForFences(dev, 1, &fence, VK_TRUE, 20ull * 1000 * 1000 * 1000);
    if (r != VK_SUCCESS) {
        char d[96];
        snprintf(d, sizeof d, "the GPU work failed: VkResult %d%s", (int)r,
                 r == VK_ERROR_DEVICE_LOST ? " (DEVICE_LOST)" : r == VK_TIMEOUT ? " (TIMEOUT)" : "");
        result(what, 0, d);
        printf("SPARSE-TEST: aborted, %d pass, %d fail\n", n_pass, n_fail);
        exit(1);
    }
    vkDestroyFence(dev, fence, NULL);
    vkFreeCommandBuffers(dev, pool, 1, &cb);
}

struct copy {
    VkBuffer src, dst;
    VkDeviceSize src_off, dst_off, size;
};

static void fill_copy(VkCommandBuffer cb, void *arg)
{
    struct copy *c = arg;
    VkBufferCopy r = {.srcOffset = c->src_off, .dstOffset = c->dst_off, .size = c->size};
    vkCmdCopyBuffer(cb, c->src, c->dst, 1, &r);
}

struct shade {
    uint32_t base, n, write;
};

static void fill_shade(VkCommandBuffer cb, void *arg)
{
    struct shade *s = arg;
    vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pipe);
    vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pipe_layout, 0, 1, &dset, 0, NULL);
    vkCmdPushConstants(cb, pipe_layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof *s, s);
    vkCmdDispatch(cb, (s->n + 63) / 64, 1, 1);
}

static uint32_t pattern(uint32_t seed, size_t i)
{
    return seed ^ (uint32_t)(i * 2654435761u);
}

/* Copy `size` bytes of the sparse buffer at `off` to the stage and compare them with zero
 * (`seed` 0) or with the pattern of `seed`. */
static void expect(const char *what, VkDeviceSize off, VkDeviceSize size, uint32_t seed)
{
    memset(stage_map, 0xA5, size);
    struct copy c = {sparse, stage, off, 0, size};
    run(fill_copy, &c, what);
    const uint32_t *w = (const uint32_t *)stage_map;
    size_t bad = 0, first = 0;
    for (size_t i = 0; i < size / 4; i++) {
        uint32_t want = seed ? pattern(seed, i) : 0;
        if (w[i] != want && bad++ == 0)
            first = i;
    }
    char d[160];
    if (bad)
        snprintf(d, sizeof d, "offset %#llx: %zu of %llu words differ, first at word %zu: %#x", (unsigned long long)off,
                 bad, (unsigned long long)(size / 4), first, w[first]);
    else
        snprintf(d, sizeof d, "offset %#llx, %llu KiB %s", (unsigned long long)off, (unsigned long long)(size / 1024),
                 seed ? "the pattern" : "zero");
    result(what, bad == 0, d);
}

/* Write the pattern of `seed` to the sparse buffer at `off` through a GPU copy. */
static void put(const char *what, VkDeviceSize off, VkDeviceSize size, uint32_t seed)
{
    uint32_t *w = (uint32_t *)stage_map;
    for (size_t i = 0; i < size / 4; i++)
        w[i] = pattern(seed, i);
    struct copy c = {stage, sparse, 0, off, size};
    run(fill_copy, &c, what);
}

static void bind(VkDeviceSize off, VkDeviceSize size, VkDeviceMemory mem, VkDeviceSize mem_off)
{
    VkSparseMemoryBind b = {.resourceOffset = off, .size = size, .memory = mem, .memoryOffset = mem_off};
    VkSparseBufferMemoryBindInfo bb = {.buffer = sparse, .bindCount = 1, .pBinds = &b};
    VkBindSparseInfo info = {.sType = VK_STRUCTURE_TYPE_BIND_SPARSE_INFO, .bufferBindCount = 1, .pBufferBinds = &bb};
    VkFenceCreateInfo fi = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VkFence fence;
    CHECK(vkCreateFence(dev, &fi, NULL, &fence));
    CHECK(vkQueueBindSparse(queue, 1, &info, fence));
    CHECK(vkWaitForFences(dev, 1, &fence, VK_TRUE, 20ull * 1000 * 1000 * 1000));
    vkDestroyFence(dev, fence, NULL);
}

static uint32_t memory_type(VkPhysicalDevice pd, uint32_t bits, VkMemoryPropertyFlags want)
{
    VkPhysicalDeviceMemoryProperties mp;
    vkGetPhysicalDeviceMemoryProperties(pd, &mp);
    for (uint32_t i = 0; i < mp.memoryTypeCount; i++)
        if ((bits & (1u << i)) && (mp.memoryTypes[i].propertyFlags & want) == want)
            return i;
    printf("FATAL no memory type for bits %#x flags %#x\n", bits, want);
    exit(2);
}

int main(void)
{
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_1};
    VkInstanceCreateInfo ici = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
    VkInstance inst;
    CHECK(vkCreateInstance(&ici, NULL, &inst));
    uint32_t n = 16;
    VkPhysicalDevice pds[16], pd = VK_NULL_HANDLE;
    vkEnumeratePhysicalDevices(inst, &n, pds);
    VkPhysicalDeviceProperties props;
    VkPhysicalDeviceFeatures feat;
    for (uint32_t i = 0; i < n && pd == VK_NULL_HANDLE; i++) {
        vkGetPhysicalDeviceProperties(pds[i], &props);
        vkGetPhysicalDeviceFeatures(pds[i], &feat);
        if (props.vendorID == 0x10de && feat.sparseBinding && feat.sparseResidencyBuffer)
            pd = pds[i];
    }
    if (pd == VK_NULL_HANDLE) {
        printf("FATAL no NVIDIA device with sparseBinding and sparseResidencyBuffer among %u\n", n);
        return 2;
    }
    printf("device %s, driver %#x, residencyNonResidentStrict %u\n", props.deviceName, props.driverVersion,
           props.sparseProperties.residencyNonResidentStrict);
    uint32_t nq = 16, qf = UINT32_MAX;
    VkQueueFamilyProperties qp[16];
    vkGetPhysicalDeviceQueueFamilyProperties(pd, &nq, qp);
    const VkQueueFlags need = VK_QUEUE_COMPUTE_BIT | VK_QUEUE_SPARSE_BINDING_BIT;
    for (uint32_t i = 0; i < nq && qf == UINT32_MAX; i++)
        if ((qp[i].queueFlags & need) == need)
            qf = i;
    if (qf == UINT32_MAX) {
        printf("FATAL no queue family with compute and sparse binding\n");
        return 2;
    }
    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
                                   .queueFamilyIndex = qf,
                                   .queueCount = 1,
                                   .pQueuePriorities = &prio};
    VkPhysicalDeviceFeatures on = {.sparseBinding = VK_TRUE, .sparseResidencyBuffer = VK_TRUE};
    VkDeviceCreateInfo dci = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
                              .queueCreateInfoCount = 1,
                              .pQueueCreateInfos = &qci,
                              .pEnabledFeatures = &on};
    CHECK(vkCreateDevice(pd, &dci, NULL, &dev));
    vkGetDeviceQueue(dev, qf, 0, &queue);
    VkCommandPoolCreateInfo pci = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .queueFamilyIndex = qf};
    CHECK(vkCreateCommandPool(dev, &pci, NULL, &pool));

    /* The sparse buffer, and memory for two bindings of 1 MiB each. */
    VkBufferCreateInfo sbi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                              .flags = VK_BUFFER_CREATE_SPARSE_BINDING_BIT | VK_BUFFER_CREATE_SPARSE_RESIDENCY_BIT,
                              .size = SPARSE_SIZE,
                              .usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT |
                                       VK_BUFFER_USAGE_STORAGE_BUFFER_BIT};
    CHECK(vkCreateBuffer(dev, &sbi, NULL, &sparse));
    VkMemoryRequirements mr;
    vkGetBufferMemoryRequirements(dev, sparse, &mr);
    printf("sparse buffer %llu MiB, block %llu KiB\n", (unsigned long long)(SPARSE_SIZE / MIB),
           (unsigned long long)(mr.alignment / 1024));
    if (mr.alignment > MIB || MIB % mr.alignment) {
        printf("FATAL sparse block size %llu does not divide 1 MiB\n", (unsigned long long)mr.alignment);
        return 2;
    }
    VkMemoryAllocateInfo mai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                                .allocationSize = 2 * MIB,
                                .memoryTypeIndex =
                                    memory_type(pd, mr.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)};
    VkDeviceMemory backing;
    CHECK(vkAllocateMemory(dev, &mai, NULL, &backing));

    /* The host-visible stage. */
    VkBufferCreateInfo hbi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                              .size = STAGE_SIZE,
                              .usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT |
                                       VK_BUFFER_USAGE_STORAGE_BUFFER_BIT};
    CHECK(vkCreateBuffer(dev, &hbi, NULL, &stage));
    vkGetBufferMemoryRequirements(dev, stage, &mr);
    mai.allocationSize = mr.size;
    mai.memoryTypeIndex = memory_type(pd, mr.memoryTypeBits,
                                      VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    VkDeviceMemory stage_mem;
    CHECK(vkAllocateMemory(dev, &mai, NULL, &stage_mem));
    CHECK(vkBindBufferMemory(dev, stage, stage_mem, 0));
    void *p;
    CHECK(vkMapMemory(dev, stage_mem, 0, VK_WHOLE_SIZE, 0, &p));
    stage_map = p;

    /* The compute pipeline: binding 0 the sparse buffer, binding 1 the stage. */
    VkDescriptorSetLayoutBinding lb[2] = {
        {.binding = 0, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT},
        {.binding = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT}};
    VkDescriptorSetLayoutCreateInfo lci = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, .bindingCount = 2, .pBindings = lb};
    VkDescriptorSetLayout dsl;
    CHECK(vkCreateDescriptorSetLayout(dev, &lci, NULL, &dsl));
    VkPushConstantRange pcr = {.stageFlags = VK_SHADER_STAGE_COMPUTE_BIT, .size = sizeof(struct shade)};
    VkPipelineLayoutCreateInfo plci = {.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
                                       .setLayoutCount = 1,
                                       .pSetLayouts = &dsl,
                                       .pushConstantRangeCount = 1,
                                       .pPushConstantRanges = &pcr};
    CHECK(vkCreatePipelineLayout(dev, &plci, NULL, &pipe_layout));
    VkShaderModuleCreateInfo smci = {.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
                                     .codeSize = sizeof sparse_comp,
                                     .pCode = sparse_comp};
    VkShaderModule sm;
    CHECK(vkCreateShaderModule(dev, &smci, NULL, &sm));
    VkComputePipelineCreateInfo cpci = {.sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
                                        .stage = {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                                                  .stage = VK_SHADER_STAGE_COMPUTE_BIT,
                                                  .module = sm,
                                                  .pName = "main"},
                                        .layout = pipe_layout};
    CHECK(vkCreateComputePipelines(dev, VK_NULL_HANDLE, 1, &cpci, NULL, &pipe));
    VkDescriptorPoolSize dps = {.type = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .descriptorCount = 2};
    VkDescriptorPoolCreateInfo dpci = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, .maxSets = 1, .poolSizeCount = 1, .pPoolSizes = &dps};
    VkDescriptorPool dpool;
    CHECK(vkCreateDescriptorPool(dev, &dpci, NULL, &dpool));
    VkDescriptorSetAllocateInfo dsai = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
                                        .descriptorPool = dpool,
                                        .descriptorSetCount = 1,
                                        .pSetLayouts = &dsl};
    CHECK(vkAllocateDescriptorSets(dev, &dsai, &dset));
    VkDescriptorBufferInfo dbi[2] = {{sparse, 0, VK_WHOLE_SIZE}, {stage, 0, VK_WHOLE_SIZE}};
    VkWriteDescriptorSet wds[2] = {
        {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = dset, .dstBinding = 0, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .pBufferInfo = &dbi[0]},
        {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = dset, .dstBinding = 1, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .pBufferInfo = &dbi[1]}};
    vkUpdateDescriptorSets(dev, 2, wds, 0, NULL);

    const VkDeviceSize K = 1024, A = 16 * MIB /* first binding */, B = 0 /* second binding */;
    /* 1: copies from unbound regions. */
    expect("1 copy from unbound, the buffer's start", 0, 256 * K, 0);
    expect("1 copy from unbound, one 64 KiB page", 5 * 64 * K, 64 * K, 0);
    expect("1 copy from unbound, across 2 MiB", 3 * MIB + 512 * K, 2 * MIB, 0);
    expect("1 copy from unbound, the buffer's end", SPARSE_SIZE - 256 * K, 256 * K, 0);
    /* 2: the control. */
    bind(A, MIB, backing, 0);
    put("2 copy into bound memory", A, MIB, 0x1111);
    expect("2 copy from bound memory", A, MIB, 0x1111);
    /* 3: a write into an unbound region is dropped. */
    put("3 copy into unbound", 8 * MIB, 512 * K, 0x2222);
    expect("3 copy from unbound after the write", 8 * MIB, 512 * K, 0);
    expect("3 the bound region beside it kept its pattern", A, MIB, 0x1111);
    /* 4: shader reads. */
    {
        struct shade s = {.base = (uint32_t)(24 * MIB / 4), .n = 65536, .write = 0};
        memset(stage_map, 0xA5, s.n * 4);
        run(fill_shade, &s, "4 shader read of unbound");
        const uint32_t *w = (const uint32_t *)stage_map;
        size_t bad = 0;
        for (uint32_t i = 0; i < s.n; i++)
            bad += w[i] != 0;
        char d[64];
        snprintf(d, sizeof d, "%zu of %u words not zero", bad, s.n);
        result("4 shader read of unbound", bad == 0, d);
        s.base = (uint32_t)(A / 4);
        memset(stage_map, 0xA5, s.n * 4);
        run(fill_shade, &s, "4 shader read of bound");
        bad = 0;
        for (uint32_t i = 0; i < s.n; i++)
            bad += w[i] != pattern(0x1111, i);
        snprintf(d, sizeof d, "%zu of %u words differ from the pattern", bad, s.n);
        result("4 shader read of bound", bad == 0, d);
    }
    /* 5: shader write into unbound. */
    {
        struct shade s = {.base = (uint32_t)(32 * MIB / 4), .n = 65536, .write = 1};
        run(fill_shade, &s, "5 shader write of unbound");
        expect("5 copy from unbound after the shader write", 32 * MIB, 256 * K, 0);
    }
    /* 6: sparse to mapped. */
    bind(B, MIB, backing, MIB);
    put("6 copy into the new binding", B, MIB, 0x3333);
    expect("6 sparse to mapped: the new binding", B, MIB, 0x3333);
    expect("6 the unbound VA beside it", B + MIB, MIB, 0);
    /* 7: and back. */
    bind(B, MIB, VK_NULL_HANDLE, 0);
    expect("7 mapped to sparse: unbound again", B, MIB, 0);
    expect("7 the first binding kept its pattern", A, MIB, 0x1111);

    vkDeviceWaitIdle(dev);
    printf("SPARSE-TEST: done, %d pass, %d fail\n", n_pass, n_fail);
    return n_fail ? 1 : 0;
}

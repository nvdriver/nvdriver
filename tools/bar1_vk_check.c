// Proves that BAR1 maps all the VRAM it claims to, end to end through Vulkan.
//
// 1. Finds the DEVICE_LOCAL | HOST_VISIBLE | HOST_COHERENT memory type (VRAM the CPU maps through BAR1)
//    and reports its heap size.
// 2. Allocates --mib of it (default 1024, four times a stock 256 MiB BAR1) in chunks of up to 256 MiB, all mapped
//    at the same time.
// 3. The CPU writes a pattern that depends on chunk and offset; the GPU copies each chunk to VRAM-only
//    scratch and writes it back with its two halves swapped; the CPU checks the swap. So the GPU read
//    what the CPU wrote at every BAR1 offset, and the CPU read back what the GPU wrote.
//
// Build: gcc -O2 -Wall -Wextra tools/bar1_vk_check.c -lvulkan -o target/bar1_vk_check
// Run:   target/bar1_vk_check [--mib N]   (needs access to the render node: a logged-in seat or root)
// Prints BAR1VK_PASS / BAR1VK_FAIL <reason>; the exit status is 0 only on PASS.

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vulkan.h>

#define MIB (1024ull * 1024ull)
#define MAX_CHUNK (256 * MIB)
#define MAX_CHUNKS 64

static int fail(const char *what, VkResult r)
{
    printf("BAR1VK_FAIL %s (VkResult %d)\n", what, (int)r);
    return 1;
}

#define CHECK(call, what)                    \
    do {                                     \
        VkResult r_ = (call);                \
        if (r_ != VK_SUCCESS)                \
            return fail(what, r_);           \
    } while (0)

static uint32_t pattern(uint32_t chunk, uint64_t word)
{
    return (uint32_t)(word * 2654435761u) ^ (chunk << 24) ^ 0x5a5a0000u;
}

static int find_type(const VkPhysicalDeviceMemoryProperties *mp, uint32_t bits, VkMemoryPropertyFlags want,
                     VkMemoryPropertyFlags avoid)
{
    for (uint32_t i = 0; i < mp->memoryTypeCount; i++) {
        VkMemoryPropertyFlags f = mp->memoryTypes[i].propertyFlags;
        if ((bits & (1u << i)) && (f & want) == want && !(f & avoid))
            return (int)i;
    }
    return -1;
}

static VkResult make_buffer(VkDevice dev, VkDeviceSize size, VkBuffer *buf)
{
    VkBufferCreateInfo bi = {
        .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
        .size = size,
        .usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
    };
    return vkCreateBuffer(dev, &bi, NULL, buf);
}

static VkResult bind_memory(VkDevice dev, VkBuffer buf, uint32_t type, VkDeviceMemory *mem)
{
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(dev, buf, &req);
    VkMemoryAllocateInfo ai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = req.size,
        .memoryTypeIndex = type,
    };
    VkResult r = vkAllocateMemory(dev, &ai, NULL, mem);
    return r != VK_SUCCESS ? r : vkBindBufferMemory(dev, buf, *mem, 0);
}

int main(int argc, char **argv)
{
    uint64_t want_mib = 1024;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--mib") || i + 1 >= argc) {
            fprintf(stderr, "usage: %s [--mib N]\n", argv[0]);
            return 2;
        }
        const char *arg = argv[++i];
        char *end;
        want_mib = strtoull(arg, &end, 0);
        if (*arg < '0' || *arg > '9' || *end || !want_mib || want_mib > MAX_CHUNKS * MAX_CHUNK / MIB) {
            fprintf(stderr, "--mib must be 1..%llu\n", (unsigned long long)(MAX_CHUNKS * MAX_CHUNK / MIB));
            return 2;
        }
    }
    const VkDeviceSize CHUNK = want_mib * MIB < MAX_CHUNK ? want_mib * MIB : MAX_CHUNK;
    uint32_t nchunks = (uint32_t)((want_mib * MIB + CHUNK - 1) / CHUNK);

    VkApplicationInfo app = { .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_1 };
    VkInstanceCreateInfo ici = { .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app };
    VkInstance inst;
    CHECK(vkCreateInstance(&ici, NULL, &inst), "vkCreateInstance");

    VkPhysicalDevice *pds = NULL, pd = VK_NULL_HANDLE;
    uint32_t npd;
    VkResult listed;
    do {
        CHECK(vkEnumeratePhysicalDevices(inst, &npd, NULL), "vkEnumeratePhysicalDevices");
        free(pds);
        pds = calloc(npd + 1, sizeof(*pds));
        if (!pds)
            return fail("calloc", VK_ERROR_OUT_OF_HOST_MEMORY);
        listed = vkEnumeratePhysicalDevices(inst, &npd, pds);
    } while (listed == VK_INCOMPLETE);
    CHECK(listed, "vkEnumeratePhysicalDevices");
    VkPhysicalDeviceProperties props;
    for (uint32_t i = 0; i < npd && pd == VK_NULL_HANDLE; i++) {
        vkGetPhysicalDeviceProperties(pds[i], &props);
        if (props.vendorID == 0x10de)
            pd = pds[i];
    }
    free(pds);
    if (pd == VK_NULL_HANDLE)
        return fail("no NVIDIA Vulkan device", VK_ERROR_INITIALIZATION_FAILED);
    printf("BAR1VK_DEVICE %s\n", props.deviceName);

    VkPhysicalDeviceMemoryProperties mp;
    vkGetPhysicalDeviceMemoryProperties(pd, &mp);
    for (uint32_t i = 0; i < mp.memoryHeapCount; i++)
        printf("BAR1VK_HEAP %u size_mib=%llu device_local=%d\n", i,
               (unsigned long long)(mp.memoryHeaps[i].size / MIB),
               !!(mp.memoryHeaps[i].flags & VK_MEMORY_HEAP_DEVICE_LOCAL_BIT));
    const VkMemoryPropertyFlags bar = VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT | VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT |
                                      VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
    int bar_type = find_type(&mp, ~0u, bar, 0);
    if (bar_type < 0)
        return fail("no DEVICE_LOCAL|HOST_VISIBLE memory type", VK_ERROR_FEATURE_NOT_PRESENT);
    uint64_t bar_heap_mib = mp.memoryHeaps[mp.memoryTypes[bar_type].heapIndex].size / MIB;
    printf("BAR1VK_BAR_TYPE %d heap_mib=%llu want_mib=%llu\n", bar_type, (unsigned long long)bar_heap_mib,
           (unsigned long long)want_mib);
    if (bar_heap_mib < want_mib) {
        printf("BAR1VK_FAIL host-visible VRAM heap is %llu MiB, below the %llu MiB asked for\n",
               (unsigned long long)bar_heap_mib, (unsigned long long)want_mib);
        return 1;
    }

    uint32_t nqf = 16, qf = UINT32_MAX;
    VkQueueFamilyProperties qfp[16];
    vkGetPhysicalDeviceQueueFamilyProperties(pd, &nqf, qfp);
    for (uint32_t i = 0; i < nqf && qf == UINT32_MAX; i++)
        if (qfp[i].queueFlags & (VK_QUEUE_TRANSFER_BIT | VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT))
            qf = i;
    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci = { .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = qf,
                                    .queueCount = 1, .pQueuePriorities = &prio };
    VkDeviceCreateInfo dci = { .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1,
                               .pQueueCreateInfos = &qci };
    VkDevice dev;
    CHECK(vkCreateDevice(pd, &dci, NULL, &dev), "vkCreateDevice");
    VkQueue q;
    vkGetDeviceQueue(dev, qf, 0, &q);

    // VRAM-only scratch: DEVICE_LOCAL and not HOST_VISIBLE, so it never goes through BAR1.
    VkBuffer scratch;
    VkDeviceMemory scratch_mem;
    CHECK(make_buffer(dev, CHUNK, &scratch), "scratch buffer");
    VkMemoryRequirements sreq;
    vkGetBufferMemoryRequirements(dev, scratch, &sreq);
    int vram_type = find_type(&mp, sreq.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT,
                              VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT);
    if (vram_type < 0)
        return fail("no VRAM-only memory type", VK_ERROR_FEATURE_NOT_PRESENT);
    CHECK(bind_memory(dev, scratch, (uint32_t)vram_type, &scratch_mem), "scratch memory");

    // Every chunk stays allocated and mapped until the end, so the mappings really cover want_mib at once.
    VkBuffer bufs[MAX_CHUNKS];
    VkDeviceMemory mems[MAX_CHUNKS];
    uint32_t *maps[MAX_CHUNKS];
    VkDeviceSize sizes[MAX_CHUNKS];
    for (uint32_t c = 0; c < nchunks; c++) {
        // the last chunk holds only what is left of --mib
        sizes[c] = want_mib * MIB - c * CHUNK < CHUNK ? want_mib * MIB - c * CHUNK : CHUNK;
        CHECK(make_buffer(dev, sizes[c], &bufs[c]), "BAR buffer");
        CHECK(bind_memory(dev, bufs[c], (uint32_t)bar_type, &mems[c]), "BAR memory (allocation past BAR1?)");
        CHECK(vkMapMemory(dev, mems[c], 0, sizes[c], 0, (void **)&maps[c]), "vkMapMemory");
        for (uint64_t w = 0; w < sizes[c] / 4; w++)
            maps[c][w] = pattern(c, w);
    }
    printf("BAR1VK_MAPPED chunks=%u total_mib=%llu\n", nchunks, (unsigned long long)want_mib);

    VkCommandPoolCreateInfo pci = { .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                                    .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
                                    .queueFamilyIndex = qf };
    VkCommandPool pool;
    CHECK(vkCreateCommandPool(dev, &pci, NULL, &pool), "vkCreateCommandPool");
    VkCommandBufferAllocateInfo cai = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                                        .commandPool = pool, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                                        .commandBufferCount = 1 };
    VkCommandBuffer cb;
    CHECK(vkAllocateCommandBuffers(dev, &cai, &cb), "vkAllocateCommandBuffers");
    VkFenceCreateInfo fci = { .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
    VkFence fence;
    CHECK(vkCreateFence(dev, &fci, NULL, &fence), "vkCreateFence");

    uint64_t bad = 0, checked = 0;
    for (uint32_t c = 0; c < nchunks; c++) {
        VkCommandBufferBeginInfo bi = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                                        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT };
        CHECK(vkBeginCommandBuffer(cb, &bi), "vkBeginCommandBuffer");
        const VkDeviceSize size = sizes[c];
        const uint64_t words = size / 4, half = words / 2;
        VkBufferCopy whole = { 0, 0, size };
        vkCmdCopyBuffer(cb, bufs[c], scratch, 1, &whole);
        VkMemoryBarrier mb = { .sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
                               .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT | VK_ACCESS_TRANSFER_READ_BIT,
                               .dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_TRANSFER_WRITE_BIT };
        vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 1, &mb, 0,
                             NULL, 0, NULL);
        VkBufferCopy swap[2] = { { 0, size / 2, size / 2 }, { size / 2, 0, size / 2 } };
        vkCmdCopyBuffer(cb, scratch, bufs[c], 2, swap);
        /* the fence alone does not make the copy visible to the CPU */
        VkMemoryBarrier host = { .sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
                                 .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
                                 .dstAccessMask = VK_ACCESS_HOST_READ_BIT };
        vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &host, 0,
                             NULL, 0, NULL);
        CHECK(vkEndCommandBuffer(cb), "vkEndCommandBuffer");
        VkSubmitInfo si = { .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1,
                            .pCommandBuffers = &cb };
        CHECK(vkQueueSubmit(q, 1, &si, fence), "vkQueueSubmit");
        CHECK(vkWaitForFences(dev, 1, &fence, VK_TRUE, 10ull * 1000 * 1000 * 1000), "vkWaitForFences");
        CHECK(vkResetFences(dev, 1, &fence), "vkResetFences");
        CHECK(vkResetCommandBuffer(cb, 0), "vkResetCommandBuffer");

        // Reads through BAR1 are uncached: check one word per 4 KiB page, plus the first and last 64 KiB.
        for (uint64_t w = 0; w < words; w++) {
            if ((w & 1023) && w >= 16384 && w < words - 16384)
                continue;
            uint32_t expect = pattern(c, w < half ? w + half : w - half);
            checked++;
            if (maps[c][w] != expect && bad++ < 8)
                printf("BAR1VK_MISMATCH chunk=%u offset=0x%llx got=0x%08x want=0x%08x\n", c,
                       (unsigned long long)(w * 4), maps[c][w], expect);
        }
    }

    for (uint32_t c = 0; c < nchunks; c++) {
        vkUnmapMemory(dev, mems[c]);
        vkDestroyBuffer(dev, bufs[c], NULL);
        vkFreeMemory(dev, mems[c], NULL);
    }
    vkDestroyFence(dev, fence, NULL);
    vkDestroyCommandPool(dev, pool, NULL);
    vkDestroyBuffer(dev, scratch, NULL);
    vkFreeMemory(dev, scratch_mem, NULL);
    vkDestroyDevice(dev, NULL);
    vkDestroyInstance(inst, NULL);

    printf("BAR1VK_CHECKED words=%llu mismatches=%llu\n", (unsigned long long)checked, (unsigned long long)bad);
    if (bad) {
        printf("BAR1VK_FAIL data mismatch\n");
        return 1;
    }
    printf("BAR1VK_PASS %llu MiB mapped through BAR1 and round-tripped by the GPU\n", (unsigned long long)want_mib);
    return 0;
}

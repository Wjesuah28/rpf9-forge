#define _POSIX_C_SOURCE 200809L
#include <vulkan/vulkan.h>
#include <nvml.h>
#include <errno.h>
#include <inttypes.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define MIB UINT64_C(1048576)
#define PHYSICAL (6144 * MIB)
#define BLOCK (256 * MIB)
#define MAX_BLOCKS 16
#define FRESH_NS UINT64_C(500000000)
#define GPU_NS UINT64_C(2000000000)
#define U "%" PRIu64

typedef struct {
    VkBuffer buffer;
    VkDeviceMemory memory;
    uint64_t size;
    uint32_t type;
} Block;

typedef struct {
    uint64_t start, end, budget, usage, global, reserved, free_bytes;
    unsigned temp;
    int ac;
} Reading;

static struct {
    VkInstance instance;
    VkPhysicalDevice physical;
    VkPhysicalDeviceMemoryProperties props;
    uint32_t heap;
    VkDevice device;
    VkQueue queue;
    VkCommandPool pool;
    VkCommandBuffer cmd;
    VkFence fence;
    bool busy, nvml;
    nvmlDevice_t gpu;
    const char *ac_path;
    Block blocks[MAX_BLOCKS];
    unsigned limit, allocated, freed;
    uint64_t live;
} g;
static volatile sig_atomic_t interrupted;

static uint64_t now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) {
        perror("clock_gettime");
        exit(EXIT_FAILURE);
    }
    return (uint64_t)ts.tv_sec * UINT64_C(1000000000) + (uint64_t)ts.tv_nsec;
}

static void cleanup(void);

static void fail(const char *why) {
    fprintf(stderr, U " ERROR %s\n", now(), why);
    cleanup();
    exit(EXIT_FAILURE);
}

static void signal_stop(int sig) { interrupted = sig; }
static void check_stop(void) { if (interrupted) fail("interrupted"); }

static void vk_check(VkResult r, const char *call) {
    if (r != VK_SUCCESS) {
        fprintf(stderr, U " VK_RESULT %d\n", now(), (int)r);
        fail(call);
    }
}
#define VK(call) vk_check((call), #call)

static void nv_check(nvmlReturn_t r, const char *call) {
    if (r != NVML_SUCCESS) {
        fprintf(stderr, U " NVML %s\n", now(), nvmlErrorString(r));
        fail(call);
    }
}
#define NV(call) nv_check((call), #call)

static void release(Block *b) {
    if (b->buffer) vkDestroyBuffer(g.device, b->buffer, NULL);
    if (b->memory) {
        vkFreeMemory(g.device, b->memory, NULL);
        g.live -= b->size;
        ++g.freed;
        fprintf(stderr, U " FREE bytes=" U " live=" U "\n", now(), b->size, g.live);
    }
    *b = (Block){0};
}

static void cleanup(void) {
    if (g.busy) {
        VkResult r = vkWaitForFences(g.device, 1, &g.fence, VK_TRUE, GPU_NS);
        if (r != VK_SUCCESS && r != VK_ERROR_DEVICE_LOST) {
            fprintf(stderr, U " CLEANUP incomplete fence=%d live=" U
                    " driver_reclaim_on_exit\n", now(), (int)r, g.live);
            _Exit(EXIT_FAILURE);
        }
    }
    for (unsigned i = MAX_BLOCKS; i > 0; --i) release(&g.blocks[i - 1]);
    fprintf(stderr, U " TEARDOWN fence\n", now());
    if (g.fence) vkDestroyFence(g.device, g.fence, NULL);
    fprintf(stderr, U " TEARDOWN pool\n", now());
    if (g.pool) vkDestroyCommandPool(g.device, g.pool, NULL);
    fprintf(stderr, U " TEARDOWN device\n", now());
    if (g.device) vkDestroyDevice(g.device, NULL);
    fprintf(stderr, U " TEARDOWN instance\n", now());
    if (g.instance) vkDestroyInstance(g.instance, NULL);
    if (g.nvml) {
        nvmlReturn_t r = nvmlShutdown();
        if (r != NVML_SUCCESS) {
            fprintf(stderr, U " ERROR shutdown=%s\n", now(), nvmlErrorString(r));
            _Exit(EXIT_FAILURE);
        }
    }
    fprintf(stderr, U " CLEANUP allocated=%u freed=%u live=" U "\n",
            now(), g.allocated, g.freed, g.live);
}

static void identify(void) {
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .pApplicationName = "pressure-probe", .apiVersion = VK_API_VERSION_1_1};
    VkInstanceCreateInfo ci = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &app};
    VK(vkCreateInstance(&ci, NULL, &g.instance));
    VkPhysicalDevice devices[32];
    uint32_t count = 32;
    VK(vkEnumeratePhysicalDevices(g.instance, &count, devices));
    for (uint32_t i = 0; i < count; ++i) {
        VkPhysicalDeviceProperties props;
        vkGetPhysicalDeviceProperties(devices[i], &props);
        if (props.vendorID == 0x10de && props.deviceID == 0x2520) {
            if (g.physical) fail("ambiguous RTX 3060");
            g.physical = devices[i];
        }
    }
    if (!g.physical) fail("RTX 3060 missing");
    VkExtensionProperties ext[512];
    count = 512;
    VK(vkEnumerateDeviceExtensionProperties(g.physical, NULL, &count, ext));
    bool has_budget = false, has_pci = false;
    for (uint32_t i = 0; i < count; ++i) {
        has_budget |= !strcmp(ext[i].extensionName, VK_EXT_MEMORY_BUDGET_EXTENSION_NAME);
        has_pci |= !strcmp(ext[i].extensionName, VK_EXT_PCI_BUS_INFO_EXTENSION_NAME);
    }
    if (!has_pci || !has_budget) fail("required device extension missing");
    VkPhysicalDevicePCIBusInfoPropertiesEXT pci = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PCI_BUS_INFO_PROPERTIES_EXT};
    VkPhysicalDeviceProperties2 props = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
        .pNext = &pci};
    vkGetPhysicalDeviceProperties2(g.physical, &props);
    char id[40];
    snprintf(id, sizeof(id), "%08x:%02x:%02x.%x", pci.pciDomain, pci.pciBus, pci.pciDevice,
             pci.pciFunction);
    NV(nvmlInit_v2());
    g.nvml = true;
    NV(nvmlDeviceGetHandleByPciBusId_v2(id, &g.gpu));
    vkGetPhysicalDeviceMemoryProperties(g.physical, &g.props);
    g.heap = UINT32_MAX;
    for (uint32_t i = 0; i < g.props.memoryHeapCount; ++i) {
        if (g.props.memoryHeaps[i].flags & VK_MEMORY_HEAP_DEVICE_LOCAL_BIT) {
            if (g.heap != UINT32_MAX) fail("ambiguous local heap");
            g.heap = i;
        }
    }
    if (g.heap == UINT32_MAX || g.props.memoryHeaps[g.heap].size != PHYSICAL)
        fail("unexpected local heap");
    fprintf(stderr, U " GPU pci=%s name=%s heap=%u heap_bytes=" U " heap_flags=%u\n",
            now(), id, props.properties.deviceName, g.heap, PHYSICAL,
            g.props.memoryHeaps[g.heap].flags);
}

static void setup_queue(void) {
    uint32_t count = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(g.physical, &count, NULL);
    VkQueueFamilyProperties families[64];
    if (count > 64) fail("too many queue families");
    vkGetPhysicalDeviceQueueFamilyProperties(g.physical, &count, families);
    uint32_t family = 0;
    while (family < count && !(families[family].queueFlags &
            (VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT))) ++family;
    if (family == count) fail("no fill-capable queue");
    float priority = 1.0f;
    VkDeviceQueueCreateInfo qi = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .queueFamilyIndex = family, .queueCount = 1, .pQueuePriorities = &priority};
    const char *extension = VK_EXT_MEMORY_BUDGET_EXTENSION_NAME;
    VkDeviceCreateInfo di = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .queueCreateInfoCount = 1, .pQueueCreateInfos = &qi,
        .enabledExtensionCount = 1, .ppEnabledExtensionNames = &extension};
    VK(vkCreateDevice(g.physical, &di, NULL, &g.device));
    vkGetDeviceQueue(g.device, family, 0, &g.queue);
    VkCommandPoolCreateInfo pi = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .queueFamilyIndex = family, .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT};
    VK(vkCreateCommandPool(g.device, &pi, NULL, &g.pool));
    VkCommandBufferAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = g.pool, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1};
    VK(vkAllocateCommandBuffers(g.device, &ai, &g.cmd));
    VkFenceCreateInfo fi = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VK(vkCreateFence(g.device, &fi, NULL, &g.fence));
}

static Reading read_now(void) {
    check_stop();
    Reading r = {.start = now()};
    FILE *power = fopen(g.ac_path, "r");
    if (!power) fail("AC online unreadable");
    char status[8];
    bool ok = fgets(status, sizeof(status), power) && !strcmp(status, "1\n");
    fclose(power);
    if (!ok) fail("external power offline or invalid");
    r.ac = 1;
    nvmlTemperature_t temperature = {.version = nvmlTemperature_v1, .sensorType = NVML_TEMPERATURE_GPU};
    NV(nvmlDeviceGetTemperatureV(g.gpu, &temperature));
    if (temperature.temperature < 0) fail("invalid GPU temperature");
    r.temp = (unsigned)temperature.temperature;
    if (r.temp >= 85) {
        fprintf(stderr, U " TEMPERATURE %u\n", now(), r.temp);
        fail("temperature >= 85 C");
    }
    nvmlMemory_v2_t mem = {.version = nvmlMemory_v2};
    NV(nvmlDeviceGetMemoryInfo_v2(g.gpu, &mem));
    r.global = mem.used;
    r.reserved = mem.reserved;
    r.free_bytes = mem.free;
    if (mem.total != PHYSICAL || mem.used > PHYSICAL || mem.free > PHYSICAL ||
        mem.reserved > PHYSICAL) fail("invalid NVML memory");
    VkPhysicalDeviceMemoryBudgetPropertiesEXT budget = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_BUDGET_PROPERTIES_EXT};
    VkPhysicalDeviceMemoryProperties2 props = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_PROPERTIES_2, .pNext = &budget};
    vkGetPhysicalDeviceMemoryProperties2(g.physical, &props);
    r.budget = budget.heapBudget[g.heap];
    r.usage = budget.heapUsage[g.heap];
    r.end = now();
    if (!r.budget || r.budget > PHYSICAL || r.usage > PHYSICAL) fail("invalid Vulkan telemetry");
    if (r.end - r.start > FRESH_NS) fail("stale telemetry");
    return r;
}

static uint64_t ceil_mib(uint64_t bytes) { return (bytes + MIB - 1) / MIB; }

static void fill(Block *b) {
    VK(vkResetCommandBuffer(g.cmd, 0));
    VkCommandBufferBeginInfo begin = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    VK(vkBeginCommandBuffer(g.cmd, &begin));
    vkCmdFillBuffer(g.cmd, b->buffer, 0, BLOCK, 0x83c083c0u);
    VK(vkEndCommandBuffer(g.cmd));
    VK(vkResetFences(g.device, 1, &g.fence));
    VkSubmitInfo submit = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .commandBufferCount = 1, .pCommandBuffers = &g.cmd};
    VK(vkQueueSubmit(g.queue, 1, &submit, g.fence));
    g.busy = true;
    VK(vkWaitForFences(g.device, 1, &g.fence, VK_TRUE, GPU_NS));
    g.busy = false;
}

static void add(Block *b) {
    VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = BLOCK,
        .usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT, .sharingMode = VK_SHARING_MODE_EXCLUSIVE};
    VK(vkCreateBuffer(g.device, &bi, NULL, &b->buffer));
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(g.device, b->buffer, &req);
    if (req.size < BLOCK || req.size > g.limit * BLOCK - g.live)
        fail("real requirements exceed allocation limit");
    for (b->type = 0; b->type < g.props.memoryTypeCount; ++b->type) {
        VkMemoryType type = g.props.memoryTypes[b->type];
        if ((req.memoryTypeBits & (UINT32_C(1) << b->type)) && type.heapIndex == g.heap &&
            (type.propertyFlags & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) &&
            !(type.propertyFlags & (VK_MEMORY_PROPERTY_LAZILY_ALLOCATED_BIT |
                                    VK_MEMORY_PROPERTY_PROTECTED_BIT))) break;
    }
    if (b->type == g.props.memoryTypeCount) fail("no compatible local memory type");
    b->size = req.size;
    VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = req.size, .memoryTypeIndex = b->type};
    Reading r = read_now();
    fprintf(stderr, U " GUARD start=" U " bytes=" U " heap=%u type=%u flags=%u"
            " budget=" U " usage=" U " global=" U " temp=%u ac=%d live=" U "\n",
            r.end, r.start, b->size, g.heap, b->type, g.props.memoryTypes[b->type].propertyFlags,
            r.budget, r.usage, r.global, r.temp, r.ac, g.live);
    uint64_t need = ceil_mib(b->size);
    if (ceil_mib(r.usage) + 512 + need > r.budget / MIB ||
        ceil_mib(r.global) + need > 4800) fail("insufficient allocation margin");
    check_stop();
    if (now() - r.start > FRESH_NS) fail("stale allocation guard");
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VK(vkAllocateMemory(g.device, &ai, NULL, &memory));
    b->memory = memory;
    g.live += b->size;
    ++g.allocated;
    fprintf(stderr, U " ALLOC bytes=" U " live=" U "\n", now(), b->size, g.live);
    VK(vkBindBufferMemory(g.device, b->buffer, b->memory, 0));
    fill(b);
}

static void sample(unsigned i, const char *phase, unsigned count, uint64_t changed,
                   int type) {
    struct timespec pause = {.tv_nsec = 200000000};
    if (nanosleep(&pause, NULL)) fail("sample wait interrupted");
    Reading r = read_now();
    printf("%u,%s," U "," U ",%u," U "," U ",%u,%d,%u," U "," U "," U "," U
           "," U ",%u,%d,%u,%u\n",
           i, phase, r.start, r.end, count, g.live, changed, g.heap, type,
           type < 0 ? 0 : g.props.memoryTypes[type].propertyFlags, r.budget, r.usage,
           r.global, r.reserved, r.free_bytes, r.temp, r.ac, g.allocated, g.freed);
}

int main(int argc, char **argv) {
    if (argc != 3 || (strcmp(argv[1], "pilot") && strcmp(argv[1], "full"))) {
        fputs("usage: pressure-probe pilot|full AC_online_path\n", stderr);
        return EXIT_FAILURE;
    }
    bool pilot = !strcmp(argv[1], "pilot");
    g.limit = pilot ? 1 : MAX_BLOCKS;
    g.ac_path = argv[2];
    setvbuf(stdout, NULL, _IOLBF, 0);
    struct sigaction action = {.sa_handler = signal_stop};
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGTERM, &action, NULL) || sigaction(SIGINT, &action, NULL)) fail("sigaction");
    identify();
    (void)read_now();
    setup_queue();
    puts("sample,phase,start_ns,end_ns,blocks,live_bytes,changed_bytes,heap,memory_type,"
         "type_flags,budget_bytes,usage_bytes,global_bytes,reserved_bytes,free_bytes,"
         "temperature_c,ac_online,allocated,freed");
    unsigned i = 0, count = 0;
    for (unsigned j = 0; j < (pilot ? 1u : 6u); ++j) sample(i++, "baseline", 0, 0, -1);
    while (count < g.limit) {
        Block *b = &g.blocks[count];
        add(b);
        ++count;
        sample(i++, "up", count, b->size, (int)b->type);
    }
    for (unsigned j = 0; j < (pilot ? 0u : 3u); ++j) sample(i++, "plateau", count, 0, -1);
    while (count) {
        Block b = g.blocks[count - 1];
        release(&g.blocks[--count]);
        sample(i++, "down", count, b.size, (int)b.type);
    }
    for (unsigned j = 0; j < (pilot ? 0u : 6u); ++j) sample(i++, "recovery", 0, 0, -1);
    check_stop();
    cleanup();
    return EXIT_SUCCESS;
}

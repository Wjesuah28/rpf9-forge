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
#include <poll.h>

#define MIB UINT64_C(1048576)
#define PHYSICAL (6144 * MIB)
#define BLOCK (256 * MIB)
#define MAX_BLOCKS 4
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
static const char *receipt_path;
static uint64_t session, tokens[MAX_BLOCKS];
static bool used_slots[MAX_BLOCKS];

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
    if (g.live || g.allocated != g.freed) _Exit(EXIT_FAILURE);
    FILE *receipt = fopen(receipt_path, "wx");
    if (!receipt || fprintf(receipt, "CLEAN " U " %u %u 0\n", session, g.allocated, g.freed) < 0 ||
        fclose(receipt)) _Exit(EXIT_FAILURE);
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
    if (strcmp(id, "00000000:01:00.0")) fail("unexpected PCI address");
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

static unsigned fill(Block *b, uint32_t pattern) {
    VK(vkResetCommandBuffer(g.cmd, 0));
    VkCommandBufferBeginInfo begin = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    VK(vkBeginCommandBuffer(g.cmd, &begin));
    vkCmdFillBuffer(g.cmd, b->buffer, 0, BLOCK, pattern);
    VkMemoryBarrier barrier = {.sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT, .dstAccessMask = VK_ACCESS_HOST_READ_BIT};
    vkCmdPipelineBarrier(g.cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_HOST_BIT, 0,
                         1, &barrier, 0, NULL, 0, NULL);
    VK(vkEndCommandBuffer(g.cmd));
    VK(vkResetFences(g.device, 1, &g.fence));
    VkSubmitInfo submit = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .commandBufferCount = 1, .pCommandBuffers = &g.cmd};
    VK(vkQueueSubmit(g.queue, 1, &submit, g.fence));
    g.busy = true;
    VK(vkWaitForFences(g.device, 1, &g.fence, VK_TRUE, GPU_NS));
    g.busy = false;
    if (!(g.props.memoryTypes[b->type].propertyFlags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT))
        return 0;
    // Only map the atom-aligned windows containing the selected words.
    VkPhysicalDeviceProperties props;
    vkGetPhysicalDeviceProperties(g.physical, &props);
    VkDeviceSize alignment = props.limits.nonCoherentAtomSize;
    if (alignment < props.limits.minMemoryMapAlignment) alignment = props.limits.minMemoryMapAlignment;
    const VkDeviceSize offsets[] = {0, BLOCK / 2, BLOCK - sizeof(uint32_t)};
    for (unsigned i = 0; i < 3; ++i) {
        VkDeviceSize base = offsets[i] / alignment * alignment;
        VkDeviceSize len = alignment < b->size - base ? alignment : b->size - base;
        void *ptr;
        VK(vkMapMemory(g.device, b->memory, base, len, 0, &ptr));
        VkMappedMemoryRange range = {.sType = VK_STRUCTURE_TYPE_MAPPED_MEMORY_RANGE,
            .memory = b->memory, .offset = base, .size = len};
        VK(vkInvalidateMappedMemoryRanges(g.device, 1, &range));
        uint32_t actual;
        memcpy(&actual, (const char *)ptr + (offsets[i] - base), sizeof(actual));
        vkUnmapMemory(g.device, b->memory);
        fprintf(stderr, U " READBACK ticket=%u offset=" U " actual=%u\n", now(),
                pattern - UINT32_C(0x84b00000), (uint64_t)offsets[i], actual);
        if (actual != pattern) fail("partial readback mismatch");
    }
    return 3;
}


// Wire requests are sequence, operation, resource, ticket, bytes, aggregate logical charge.
// Replies echo the identity and include post-operation physical and observational counters.
static void prepare(Block *b) {
    VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = BLOCK,
        .usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT, .sharingMode = VK_SHARING_MODE_EXCLUSIVE};
    VK(vkCreateBuffer(g.device, &bi, NULL, &b->buffer));
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(g.device, b->buffer, &req);
    b->size = req.size;
    b->type = UINT32_MAX;
    for (uint32_t i = 0; i < g.props.memoryTypeCount; ++i) {
        VkMemoryType m = g.props.memoryTypes[i];
        if (!(req.memoryTypeBits & (1u << i)) || m.heapIndex != g.heap ||
            !(m.propertyFlags & VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) ||
            (m.propertyFlags & (VK_MEMORY_PROPERTY_LAZILY_ALLOCATED_BIT | VK_MEMORY_PROPERTY_PROTECTED_BIT))) continue;
        if (b->type == UINT32_MAX) b->type = i;
        if (m.propertyFlags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT) { b->type = i; break; }
    }
    if (req.size < BLOCK || b->type == UINT32_MAX) fail("incompatible requirements");
    fprintf(stderr, U " REQUIRE bytes=" U " heap=%u type=%u flags=%u\n", now(), b->size,
            g.heap, b->type, g.props.memoryTypes[b->type].propertyFlags);
}

static bool allocate(Block *b, uint64_t ticket, uint64_t amount, uint64_t charge, unsigned *words) {
    if (!ticket || !b->buffer || b->memory || amount != b->size || charge < amount)
        fail("allocation authorization mismatch");
    if (amount > g.limit * BLOCK - g.live || charge > g.limit * BLOCK) return false;
    VkMemoryAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = amount, .memoryTypeIndex = b->type};
    Reading r = read_now();
    fprintf(stderr, U " GUARD ticket=" U " charge=" U " budget=" U " local=" U
            " global=" U " temp=%u ac=%d start=" U "\n", r.end, ticket, charge,
            r.budget, r.usage, r.global, r.temp, r.ac, r.start);
    if (ceil_mib(r.usage) + 512 + ceil_mib(charge) > r.budget / MIB ||
        ceil_mib(r.global) + ceil_mib(charge) > 4800 || now() - r.start > FRESH_NS) return false;
    check_stop();
    VkDeviceMemory handle = VK_NULL_HANDLE;
    uint64_t start = now();
    VkResult result = vkAllocateMemory(g.device, &ai, NULL, &handle);
    fprintf(stderr, U " VK_ALLOC ticket=" U " result=%d ns=" U "\n", now(), ticket,
            (int)result, now() - start);
    if (result == VK_ERROR_OUT_OF_DEVICE_MEMORY || result == VK_ERROR_OUT_OF_HOST_MEMORY) return false;
    VK(result);
    b->memory = handle;
    g.live += amount;
    ++g.allocated;
    VK(vkBindBufferMemory(g.device, b->buffer, handle, 0));
    *words = fill(b, UINT32_C(0x84b00000) + (uint32_t)ticket);
    return true;
}

int main(int argc, char **argv) {
    if (argc != 5) return EXIT_FAILURE;
    if (!strcmp(argv[1],"1")) g.limit=1;
    else if (!strcmp(argv[1],"2")) g.limit=2;
    else if (!strcmp(argv[1],"4")) g.limit=4;
    else return EXIT_FAILURE;
    g.ac_path=argv[2]; receipt_path=argv[3]; session=strtoull(argv[4],NULL,10);
    setvbuf(stdout,NULL,_IOLBF,0);
    setvbuf(stdin,NULL,_IONBF,0);
    struct sigaction act = {.sa_handler=signal_stop};
    sigemptyset(&act.sa_mask);
    if (sigaction(SIGTERM,&act,NULL) || sigaction(SIGINT,&act,NULL) || signal(SIGPIPE,SIG_IGN)==SIG_ERR)
        fail("signal setup");
    identify();
    (void)read_now();
    setup_queue();
    puts("READY");
    for (uint64_t expected=1; ; ++expected) {
        struct pollfd p = {.fd=STDIN_FILENO, .events=POLLIN};
        if (poll(&p,1,8000)<=0) fail("command idle timeout or interruption");
        char line[192], verb[12], extra;
        if (!fgets(line,sizeof(line),stdin)) break;
        uint64_t seq, rid, ticket, amount, charge;
        if (sscanf(line,"%" SCNu64 " %11s %" SCNu64 " %" SCNu64 " %" SCNu64 " %" SCNu64 " %c",
                &seq,verb,&rid,&ticket,&amount,&charge,&extra)!=6 || seq!=expected ||
                rid>g.limit || !strchr(line,'\n')) fail("invalid command");
        uint64_t begin=now(), value=0;
        unsigned words=0;
        const char *reply=verb;
        Block *b=rid ? &g.blocks[rid-1] : NULL;
        if (!strcmp(verb,"SAMPLE") && !rid && !ticket && !amount && !charge) {
            // Telemetry is attached to every reply.
        } else if (!strcmp(verb,"PREP") && b && !used_slots[rid-1] && !ticket && !amount) {
            prepare(b); used_slots[rid-1]=true; value=b->size;
        } else if (!strcmp(verb,"ALLOC") && b && !tokens[rid-1] && ticket) {
            for (unsigned i=0;i<g.limit;++i) if (tokens[i]==ticket) fail("duplicate ticket");
            tokens[rid-1]=ticket;
            if (allocate(b,ticket,amount,charge,&words)) value=b->size;
            else { release(b); reply="DENIED"; }
        } else if (!strcmp(verb,"FREE") && b && b->memory && ticket && tokens[rid-1]==ticket && amount==b->size) {
            value=b->size; release(b);
        } else fail("invalid lifecycle command");
        uint64_t end=now();
        Reading r=read_now();
        if (printf(U " %s " U " " U " " U " " U " %u " U " " U " " U " " U " " U
                   " %u %d " U " " U "\n",seq,reply,rid,ticket,value,g.live,words,begin,end,
                   r.budget,r.usage,r.global,r.temp,r.ac,r.start,r.end)<0) fail("reply write");
    }
    cleanup();
    return EXIT_SUCCESS;
}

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
#define FRESH_NS UINT64_C(500000000)
#define GPU_NS UINT64_C(2000000000)
#define U "%" PRIu64

#define CAP (256 * MIB)
#define SLOTS 64
#define READBACK (1024 * 1024)
typedef struct {
    VkBuffer handle;
    VkMemoryRequirements req;
    bool required, preferred, bound;
    uint32_t pattern;
    uint64_t nominal;
} Buffer;
typedef struct {
    VkDeviceMemory handle;
    uint64_t bytes, dedicated;
    uint32_t type;
} Memory;
static Buffer buffers[SLOTS];
static Memory memories[SLOTS];
static uint64_t owner, generation, batch, in_use, read_mem;
static uint64_t created, destroyed, allocations, frees, staged_bytes;
static uint32_t local_type;
static bool unsafe_submit;


typedef struct {
    uint64_t start, end, budget, usage, global, reserved, free_bytes, nonlocal;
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

static void cleanup(void) {
    if (unsafe_submit || g.busy) {
        fprintf(stderr, U " QUARANTINE driver teardown at process exit\n",now());
        _Exit(EXIT_FAILURE);
    }
    if (g.fence) vkDestroyFence(g.device,g.fence,NULL);
    for (size_t i=0;i<SLOTS;i++) if (buffers[i].handle) vkDestroyBuffer(g.device,buffers[i].handle,NULL);
    for (size_t i=1;i<SLOTS;i++) if (memories[i].handle) vkFreeMemory(g.device,memories[i].handle,NULL);
    if (g.pool) vkDestroyCommandPool(g.device,g.pool,NULL);
    if (g.device) vkDestroyDevice(g.device,NULL);
    if (g.instance) vkDestroyInstance(g.instance,NULL);
    if (g.nvml && nvmlShutdown()!=NVML_SUCCESS) _Exit(EXIT_FAILURE);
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
    for (uint32_t i=0;i<props.memoryProperties.memoryHeapCount;i++)
        if (i!=g.heap) {
            if (budget.heapUsage[i]>props.memoryProperties.memoryHeaps[i].size ||
                UINT64_MAX-r.nonlocal<budget.heapUsage[i]) fail("invalid nonlocal usage");
            r.nonlocal+=budget.heapUsage[i];
        }
    r.end = now();
    if (!r.budget || r.budget > PHYSICAL || r.usage > PHYSICAL) fail("invalid Vulkan telemetry");
    if (r.end - r.start > FRESH_NS) fail("stale telemetry");
    return r;
}

static uint64_t ceil_mib(uint64_t bytes) { return (bytes + MIB - 1) / MIB; }


static void prep(uint64_t id,uint64_t size,uint64_t pattern) {
    if (id>=SLOTS || !size || size>READBACK || size%4 || buffers[id].handle || pattern>UINT32_MAX)
        fail("invalid PREP");
    Buffer *b=&buffers[id];
    VkBufferCreateInfo ci={.sType=VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,.size=size,
        .usage=id ? VK_BUFFER_USAGE_TRANSFER_DST_BIT|VK_BUFFER_USAGE_TRANSFER_SRC_BIT :
        VK_BUFFER_USAGE_TRANSFER_DST_BIT,.sharingMode=VK_SHARING_MODE_EXCLUSIVE};
    uint64_t start=now();
    VK(vkCreateBuffer(g.device,&ci,NULL,&b->handle));
    ++created;
    fprintf(stderr,U " CREATE " U " " U "\n",now(),id,now()-start);
    VkBufferMemoryRequirementsInfo2 info={.sType=VK_STRUCTURE_TYPE_BUFFER_MEMORY_REQUIREMENTS_INFO_2,
        .buffer=b->handle};
    VkMemoryDedicatedRequirements d={.sType=VK_STRUCTURE_TYPE_MEMORY_DEDICATED_REQUIREMENTS};
    VkMemoryRequirements2 mr={.sType=VK_STRUCTURE_TYPE_MEMORY_REQUIREMENTS_2,.pNext=&d};
    vkGetBufferMemoryRequirements2(g.device,&info,&mr);
    b->nominal=size; b->req=mr.memoryRequirements; b->required=d.requiresDedicatedAllocation;
    b->preferred=d.prefersDedicatedAllocation;b->pattern=(uint32_t)pattern;
    uint32_t type=local_type;
    if (!id) {
        type=UINT32_MAX;
        for (uint32_t i=0;i<g.props.memoryTypeCount;i++) {
            if (!(b->req.memoryTypeBits & (1u<<i)) ||
                !(g.props.memoryTypes[i].propertyFlags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT)) continue;
            if (type==UINT32_MAX || g.props.memoryTypes[i].heapIndex!=g.heap) type=i;
        }
    }
    if (type>=g.props.memoryTypeCount || !(b->req.memoryTypeBits & (1u<<type))) fail("incompatible memory type");
    printf("REQ " U " " U " " U " %u %u %u %u %u\n",id,(uint64_t)b->req.size,
           (uint64_t)b->req.alignment,b->req.memoryTypeBits,type,g.props.memoryTypes[type].heapIndex,
           (unsigned)b->required,(unsigned)b->preferred);
}
static void alloc(uint64_t id,uint64_t size,uint64_t type,uint64_t binding,uint64_t charge) {
    if (!id || id>=SLOTS || !size || size>CAP-g.live || charge>CAP || charge<g.live+size ||
        type>=g.props.memoryTypeCount || memories[id].handle) fail("invalid ALLOC");
    VkPhysicalDeviceProperties p;
    vkGetPhysicalDeviceProperties(g.physical,&p);
    if (allocations-frees>=p.limits.maxMemoryAllocationCount) fail("allocation count limit");
    VkMemoryDedicatedAllocateInfo d={.sType=VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO};
    if (binding) {
        uint64_t rid=binding-1;
        if (rid>=SLOTS || !buffers[rid].handle || buffers[rid].bound ||
            size!=buffers[rid].req.size || !(buffers[rid].req.memoryTypeBits&(1u<<type))) fail("invalid dedicated target");
        d.buffer=buffers[rid].handle;
    }
    VkMemoryAllocateInfo info={.sType=VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,.pNext=binding?&d:NULL,
        .allocationSize=size,.memoryTypeIndex=(uint32_t)type};
    Reading r=read_now();
    if (ceil_mib(charge)+ceil_mib(r.global)>4800 ||
        ceil_mib(charge)+ceil_mib(r.usage)+512 > r.budget/MIB ||
        now()-r.start>FRESH_NS) fail("allocation budget guard");
    Memory *m=&memories[id];
    uint64_t start=now();
    VK(vkAllocateMemory(g.device,&info,NULL,&m->handle));
    ++allocations; g.live+=size; m->bytes=size; m->type=(uint32_t)type;m->dedicated=binding;
    fprintf(stderr,U " ALLOC " U " " U " " U "\n",now(),id,size,now()-start);
    printf("ALLOC " U "\n",id);
}
static uint64_t bindings[SLOTS];
static uint64_t check_size[SLOTS], offsets[SLOTS];
static void bind(uint64_t rid,uint64_t mid,uint64_t offset,uint64_t nominal) {
    if (rid>=SLOTS || !mid || mid>=SLOTS) fail("bad BIND");
    Buffer *b=&buffers[rid]; Memory *m=&memories[mid];
    if (!b->handle || b->bound || !m->handle || offset>m->bytes || b->req.size>m->bytes-offset ||
        offset%b->req.alignment || !(b->req.memoryTypeBits&(1u<<m->type)) ||
        (m->dedicated && (m->dedicated!=rid+1 || offset)) ||
        (b->required && !m->dedicated) || nominal!=b->nominal)
        fail("bind requirements");
    for (size_t i=0;i<SLOTS;i++)
        if (bindings[i]==mid && offset<offsets[i]+buffers[i].req.size &&
            offsets[i]<offset+b->req.size) fail("overlapping buffer bindings");
    VK(vkBindBufferMemory(g.device,b->handle,m->handle,offset));
    offsets[rid]=offset;
    bindings[rid]=mid; check_size[rid]=nominal;b->bound=true;
    if (!rid) read_mem=mid;
    fprintf(stderr,U " BIND " U " " U " " U "\n",now(),rid,mid,offset);
    printf("BIND " U "\n",rid);
}
static void emit(const char *verb,uint64_t b) {
    printf("%s " U " " U " 0 " U " " U "\n",verb,owner,generation,b,b);
}
static void run(uint64_t b,uint64_t rid,uint64_t fill,uint64_t fence) {
    if (g.fence || b!=batch+1 || b!=fence || !rid || rid>=SLOTS || !buffers[rid].bound ||
        !read_mem || fill>1) fail("bad batch");
    (void)read_now();
    VkFenceCreateInfo fi={.sType=VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VK(vkCreateFence(g.device,&fi,NULL,&g.fence));
    VK(vkResetCommandBuffer(g.cmd,0));
    VkCommandBufferBeginInfo bi={.sType=VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags=VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    VK(vkBeginCommandBuffer(g.cmd,&bi));
    Buffer *src=&buffers[rid];
    VkMemoryBarrier mb={.sType=VK_STRUCTURE_TYPE_MEMORY_BARRIER,.srcAccessMask=VK_ACCESS_TRANSFER_WRITE_BIT,
        .dstAccessMask=VK_ACCESS_TRANSFER_READ_BIT};
    if (fill) vkCmdFillBuffer(g.cmd,src->handle,0,check_size[rid],src->pattern);
    vkCmdPipelineBarrier(g.cmd,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_TRANSFER_BIT,
        0,1,&mb,0,NULL,0,NULL);
    VkBufferCopy cp={.size=check_size[rid]};
    vkCmdCopyBuffer(g.cmd,src->handle,buffers[0].handle,1,&cp);
    mb.dstAccessMask=VK_ACCESS_HOST_READ_BIT;
    vkCmdPipelineBarrier(g.cmd,VK_PIPELINE_STAGE_TRANSFER_BIT,VK_PIPELINE_STAGE_HOST_BIT,
        0,1,&mb,0,NULL,0,NULL);
    VK(vkEndCommandBuffer(g.cmd));
    VkSubmitInfo sub={.sType=VK_STRUCTURE_TYPE_SUBMIT_INFO,.commandBufferCount=1,.pCommandBuffers=&g.cmd};
    unsafe_submit=true;
    VK(vkQueueSubmit(g.queue,1,&sub,g.fence));
    unsafe_submit=false;g.busy=true; batch=b;in_use=rid;
    fprintf(stderr,U " SENT " U " resource=" U "\n",now(),b,rid);
    emit("SENT",b);
}
static void wait_batch(uint64_t b) {
    if (b!=batch || !g.busy || !in_use) fail("invalid wait");
    uint64_t start=now();
    VK(vkWaitForFences(g.device,1,&g.fence,VK_TRUE,GPU_NS));
    g.busy=false;
    fprintf(stderr,U " WAIT " U " " U "\n",now(),b,now()-start);
    Memory *dst=&memories[read_mem];
    void *mapped;
    VK(vkMapMemory(g.device,dst->handle,0,VK_WHOLE_SIZE,0,&mapped));
    VkMappedMemoryRange range={.sType=VK_STRUCTURE_TYPE_MAPPED_MEMORY_RANGE,
        .memory=dst->handle,.offset=0,.size=VK_WHOLE_SIZE};
    VK(vkInvalidateMappedMemoryRanges(g.device,1,&range));
    uint64_t bytes=check_size[in_use];
    const uint32_t *words=mapped;
    for (uint64_t i=0;i<bytes/4;i++) if (words[i]!=buffers[in_use].pattern) {
        vkUnmapMemory(g.device,dst->handle); fail("exhaustive readback mismatch");
    }
    vkUnmapMemory(g.device,dst->handle);staged_bytes+=bytes;
    fprintf(stderr,U " READBACK " U " " U " " U " %u\n",now(),b,in_use,bytes,buffers[in_use].pattern);
    emit("DONE",b);
}
static void destroy(uint64_t id) {
    if (id>=SLOTS || !buffers[id].handle || (id==0 && g.fence) || (id!=0 && id==in_use)) fail("unsafe destruction");
    uint64_t start=now();
    vkDestroyBuffer(g.device,buffers[id].handle,NULL); ++destroyed;
    buffers[id]=(Buffer){0}; bindings[id]=0;
    fprintf(stderr,U " DESTROY " U " " U "\n",now(),id,now()-start);
    printf("DESTROY " U "\n",id);
}
static void release_memory(uint64_t id) {
    if (!id || id>=SLOTS || !memories[id].handle) fail("unknown memory");
    for (size_t i=0;i<SLOTS;i++) if (bindings[i]==id) fail("parent has live bindings");
    uint64_t start=now();
    vkFreeMemory(g.device,memories[id].handle,NULL);++frees;
    g.live-=memories[id].bytes; memories[id]=(Memory){0};
    fprintf(stderr,U " FREE " U " " U "\n",now(),id,now()-start);
    printf("FREE " U "\n",id);
}
int main(int argc,char **argv) {
    if (argc!=4) return EXIT_FAILURE;
    owner=strtoull(argv[1],NULL,10);generation=strtoull(argv[2],NULL,10);g.ac_path=argv[3];
    setvbuf(stdout,NULL,_IOLBF,0);setvbuf(stdin,NULL,_IONBF,0);
    struct sigaction act={.sa_handler=signal_stop};
    sigemptyset(&act.sa_mask);
    if (sigaction(SIGTERM,&act,NULL)||sigaction(SIGINT,&act,NULL)||signal(SIGPIPE,SIG_IGN)==SIG_ERR)
        fail("signal setup");
    identify();(void)read_now();setup_queue();
    local_type=UINT32_MAX;
    for (uint32_t i=0;i<g.props.memoryTypeCount;i++)
        if (g.props.memoryTypes[i].heapIndex==g.heap &&
            (g.props.memoryTypes[i].propertyFlags & (VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT |
             VK_MEMORY_PROPERTY_PROTECTED_BIT | VK_MEMORY_PROPERTY_LAZILY_ALLOCATED_BIT))
             ==VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) { local_type=i;break; }
    if (local_type==UINT32_MAX) fail("no local memory type");
    VkPhysicalDeviceProperties prop;
    vkGetPhysicalDeviceProperties(g.physical,&prop);
    printf("READY " U " " U " %u %u " U " %u\n",owner,generation,local_type,g.heap,
           (uint64_t)prop.limits.bufferImageGranularity,prop.limits.maxMemoryAllocationCount);
    for (;;) {
        struct pollfd pollfd={.fd=STDIN_FILENO,.events=POLLIN};
        if (poll(&pollfd,1,10000)<=0) fail("owner idle timeout");
        char line[256],op[16],extra;
        uint64_t x,y,z,w,v;
        if (!fgets(line,sizeof(line),stdin)) fail("owner IPC disconnected");
        if (sscanf(line,"%15s %" SCNu64 " %" SCNu64 " %" SCNu64 " %" SCNu64 " %" SCNu64 " %c",
            op,&x,&y,&z,&w,&v,&extra)!=6) fail("invalid command");
        check_stop();
        if (!strcmp(op,"STAT")) {
            Reading r=read_now();
            printf("STAT " U " " U " " U " " U " %u " U "\n",r.budget,r.usage,r.nonlocal,r.global,r.temp,g.live);
        } else if (!strcmp(op,"PREP")) prep(x,y,z);
        else if (!strcmp(op,"ALLOC")) alloc(x,y,z,w,v);
        else if (!strcmp(op,"BIND")) bind(x,y,z,w);
        else if (!strcmp(op,"RUN")) run(x,y,z,w);
        else if (!strcmp(op,"WAIT")) wait_batch(x);
        else if (!strcmp(op,"CONSUME")) {
            if (x!=batch || g.busy || !g.fence || !in_use) fail("invalid consume");
            vkDestroyFence(g.device,g.fence,NULL);g.fence=VK_NULL_HANDLE;in_use=0;emit("CONSUMED",x);
        } else if (!strcmp(op,"DESTROY")) destroy(x);
        else if (!strcmp(op,"FREE")) release_memory(x);
        else if (!strcmp(op,"CLOSE")) {
            if (g.fence || g.live || created!=destroyed || allocations!=frees) fail("residual owner state");
            cleanup();
            printf("CLEAN " U " " U " " U " " U " " U "\n",allocations,frees,created,destroyed,staged_bytes);
            return EXIT_SUCCESS;
        } else fail("unknown command");
    }
}

#define _GNU_SOURCE
#include <fcntl.h>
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

#define PHYSICAL (6144 * MIB)
#define GPU_NS UINT64_C(2000000000)
#define U "%" PRIu64

#define SLOTS 512
#define READBACK (10 * 1024 * 1024)
#include "flight.h"
#include "owner-transport.h"
#include "safety.h"
#include "telemetry.h"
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
static Flight flight;
static bool validation,sealed,safety_fault;
static Capture cache;
static unsigned next_source;
static int source_code,source_errno;
static uint64_t prepared,completed,consumed,fences,receipt_seq;
static bool diagnostic, presend_pilot, device_requested;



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

static void fail(const char *why) {
    fprintf(stderr, U " ERROR %s\n", now(), why);
    fprintf(stderr,U " QUARANTINE uncertain cleanup; no receipt\n",now());
    _Exit(EXIT_FAILURE);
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

static unsigned cleanup(void) {
    unsigned receipts=0;
    if (unsafe_submit || g.busy || g.fence || flight!=FLIGHT_IDLE) fail("active cleanup");
    uint64_t start=now();
    if (g.pool){vkDestroyCommandPool(g.device,g.pool,NULL);receipts|=1;}
    if (g.device){vkDestroyDevice(g.device,NULL);receipts|=2;}
    if (g.instance){
        vkDestroyInstance(g.instance,NULL);receipts|=4;
        fprintf(stderr,"VK_INSTANCE_DESTROYED " U "\n",now());
    }
    if (g.nvml){
        NV(nvmlShutdown());receipts|=8;
        fprintf(stderr,"NVML_SHUTDOWN " U " 0\n",now());
    }
    fprintf(stderr,"ADMIN_CLEAN " U " " U " %u\n",start,now(),receipts);
    return receipts;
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

static void measured(unsigned i,uint64_t start,uint64_t end,int code,int error,
                     const char *state,const char *value){
    source_code=code;source_errno=error;
    cache.src[i]=(Source){start,end,!strcmp(state,"Valid") || !strcmp(state,"ConfirmedOnline")};
    fprintf(stderr,"SOURCE " U " " U " %u " U " " U " %d %d %s %s\n",
        generation,cache.seq,i,start,end,code,error,state,value);
}
static void close_without_exposure(const char *tag,unsigned mask) {
    printf("%s " U " " U " %ld %s %u\n",tag,owner,generation,(long)getpid(),
           getenv("RETENTION_SESSION"),mask);
    fprintf(stderr,"%s " U " %u\n",tag,now(),mask);
}
static bool wait_coordinator(void){
    char line[64];
    struct pollfd p={.fd=STDIN_FILENO,.events=POLLIN};
    if(poll(&p,1,10000)<=0||!fgets(line,sizeof(line),stdin))fail("missing administrative startup order");
    if(!strcmp(line,"CONSULT_CLOSE 0 0 0 0 0\n")){
        close_without_exposure("CONSULT_CLOSED",0);
        return false;
    }
    if(strcmp(line,"CONTINUE 0 0 0 0 0\n"))fail("invalid administrative startup order");
    return true;
}
static bool measure_temp(void){
    fprintf(stderr,"SOURCE_BEGIN " U " " U " temp " U "\n",generation,cache.seq,now());
    nvmlTemperature_t v={.version=nvmlTemperature_v1,.sensorType=NVML_TEMPERATURE_GPU};
    uint64_t start=now();
    nvmlReturn_t r=nvmlDeviceGetTemperatureV(g.gpu,&v);
    uint64_t end=now();
    char value[40];snprintf(value,sizeof(value),"%d",v.temperature);
    const char *state=r!=NVML_SUCCESS?"ApiError":v.temperature<0?"InvalidValue":
                      v.temperature>=85?"TemperatureLimit":"Valid";
    if(v.temperature>=0)cache.temp=(unsigned)v.temperature;
    measured(1,start,end,r,0,state,value);
    return cache.src[1].valid && end-start<=NS500;
}
static bool measure_memory(void){
    fprintf(stderr,"SOURCE_BEGIN " U " " U " memory " U "\n",generation,cache.seq,now());
    nvmlMemory_v2_t v={.version=nvmlMemory_v2};
    uint64_t start=now();
    nvmlReturn_t r=nvmlDeviceGetMemoryInfo_v2(g.gpu,&v);
    uint64_t end=now();
    char value[128];snprintf(value,sizeof(value),"%llu:%llu:%llu:%llu",v.total,v.used,v.free,v.reserved);
    bool valid=r==NVML_SUCCESS && v.total==PHYSICAL && v.used<=PHYSICAL &&
        v.free<=PHYSICAL && v.reserved<=PHYSICAL;
    cache.global=v.used;
    measured(2,start,end,r,0,r!=NVML_SUCCESS?"ApiError":valid?"Valid":"InvalidValue",value);
    return valid && end-start<=NS500;
}
static bool measure_budget(void){
    fprintf(stderr,"SOURCE_BEGIN " U " " U " budget " U "\n",generation,cache.seq,now());
    VkPhysicalDeviceMemoryBudgetPropertiesEXT b={.sType=VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_BUDGET_PROPERTIES_EXT};
    VkPhysicalDeviceMemoryProperties2 p={.sType=VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_PROPERTIES_2,.pNext=&b};
    uint64_t start=now();
    vkGetPhysicalDeviceMemoryProperties2(g.physical,&p);
    uint64_t end=now();
    cache.budget=b.heapBudget[g.heap];cache.usage=b.heapUsage[g.heap];
    bool valid=cache.budget && cache.budget<=PHYSICAL && cache.usage<=PHYSICAL;
    for(uint32_t h=0;h<p.memoryProperties.memoryHeapCount;h++){
        if(h==g.heap) continue;
        if(b.heapUsage[h]>p.memoryProperties.memoryHeaps[h].size || UINT64_MAX-cache.nonlocal<b.heapUsage[h]){
            valid=false;continue;
        }
        cache.nonlocal+=b.heapUsage[h];
    }
    char value[128];snprintf(value,sizeof(value),U ":" U ":" U,cache.budget,cache.usage,cache.nonlocal);
    measured(3,start,end,0,0,valid?"Valid":"InvalidValue",value);
    return valid && end-start<=NS500;
}
static void telemetry_control(const char *line){
    Telemetry s={0};
    if(!telemetry_parse(line,&s)||s.generation!=generation||
       strcmp(s.token,getenv("RETENTION_SESSION"))||safety_fault||flight!=FLIGHT_IDLE)
        fail("invalid telemetry command");
    uint64_t at=now();
    if(s.type=='E'){
        if(s.source!=AC_POWER||s.complete!=1||s.state!=TEL_OK||s.code!=2||s.error||
           s.value[0]!=0x310a||s.value[1]||s.value[2]||!s.begin||s.end<s.begin||
           s.end>at||s.end-s.begin>NS500||at-s.begin>NS500||
           cache.seq==UINT64_MAX||s.seq!=cache.seq+1||next_source)
            fail("stale or invalid AC authority");
        cache=(Capture){.seq=s.seq,.generation=generation,.online=true};
        fprintf(stderr,"SAMPLE_BEGIN " U " " U " " U " %ld %s\n",generation,s.seq,s.begin,(long)getpid(),g.ac_path);
        fprintf(stderr,"SOURCE_BEGIN " U " " U " ac " U "\n",generation,s.seq,s.begin);
        measured(0,s.begin,s.end,2,0,"ConfirmedOnline","310a");
        next_source=NVML_TEMP;
        s.type='A';
    } else if(s.source==TELEMETRY_PUBLICATION){
        if(next_source!=TELEMETRY_PUBLICATION||
           !telemetry_request(&s,generation,cache.seq,TELEMETRY_PUBLICATION)||s.begin>at)
            fail("capture publication out of sequence");
        at=now();
        bool ok=fresh(cache,at,generation);
        next_source=0;
        if(!ok){safety_fault=true;sealed=true;cache.online=false;}
        fprintf(stderr,"SAMPLE_END " U " " U " " U " " U " %u\n",
            generation,cache.seq,cache.src[0].start,at,(unsigned)ok);
        s.type='R';s.begin=cache.src[0].start;s.end=at;s.state=ok?TEL_OK:TEL_LATE;
        s.value[0]=g.live;s.complete=1;
    } else {
        if(next_source<NVML_TEMP||next_source>VULKAN_BUDGET||
           !telemetry_request(&s,generation,cache.seq,next_source)||s.begin>at)
            fail("unordered telemetry request");
        bool valid=false;
        if(next_source==NVML_TEMP){valid=measure_temp();s.value[0]=cache.temp;}
        if(next_source==NVML_MEMORY){valid=measure_memory();s.value[0]=cache.global;}
        if(next_source==VULKAN_BUDGET){
            valid=measure_budget();s.value[0]=cache.budget;s.value[1]=cache.usage;s.value[2]=cache.nonlocal;
        }
        Source actual=cache.src[next_source-1];
        s.type='R';s.begin=actual.start;s.end=actual.end;s.state=valid?TEL_OK:TEL_ERROR;
        s.code=source_code;s.error=source_errno;s.complete=1;
        if(!valid){safety_fault=true;sealed=true;}
        ++next_source;
    }
    char reply[384];
    if(telemetry_line(reply,sizeof(reply),&s)<0)fail("telemetry serialization");
    fputs(reply,stdout);
}
static void report_auth(uint64_t add,uint64_t at,bool ok){
    fprintf(stderr,"AUTH " U " " U " " U " " U " %u " U "\n",at,cache.seq,g.live,add,
        (unsigned)ok,cache.src[0].start?at-cache.src[0].start:0);
}
static bool exposure(uint64_t add,uint64_t simulated){
    uint64_t at=now();
    bool ok=permits(cache,at,generation,g.live,add,simulated,sealed);
    report_auth(add,at,ok);
    if(!ok)puts("DENIED 2");
    return ok;
}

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
    Memory *m=&memories[id];
    uint64_t auth=now();
    if(!permits(cache,auth,generation,g.live,size,0,sealed)){
        report_auth(size,auth,false);puts("DENIED 2");return;
    }
    uint64_t start=now();
    VkResult result=vkAllocateMemory(g.device,&info,NULL,&m->handle);
    uint64_t end=now();
    report_auth(size,auth,true);
    fprintf(stderr,"AUTH_GAP ALLOC " U " " U " " U "\n",id,auth,start);
    VK(result);
    ++allocations; g.live+=size; m->bytes=size; m->type=(uint32_t)type;m->dedicated=binding;
    fprintf(stderr,U " ALLOC " U " " U " " U "\n",end,id,size,end-start);
    fprintf(stderr,U " HEAP_ALLOC " U " %u " U "\n",now(),id,g.props.memoryTypes[type].heapIndex,size);
    fprintf(stderr,"ALLOC_STAGE " U " " U " " U "\n",id,start,end);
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
static void cancel_unsubmitted(uint64_t b,bool invoked,bool injected) {
    if(prepared!=b || b<=batch || !can_cancel_unsubmitted(flight,invoked || unsafe_submit,
       g.busy,g.fence!=VK_NULL_HANDLE))fail("unsafe unsubmitted cancellation");
    sealed=true;
    printf("CANCELLED_UNSUBMITTED " U " " U " %ld %s " U " 0 1%s\n",
        owner,generation,(long)getpid(),getenv("RETENTION_SESSION"),b,injected?" INJECTED_SECOND":"");
    fprintf(stderr,"CANCELLED_UNSUBMITTED " U " " U "\n",b,now());
}
static void run(uint64_t b,uint64_t rid,uint64_t fill,uint64_t fence,uint64_t simulated) {
    if (flight!=FLIGHT_IDLE || g.fence || b!=batch+1 || b<=prepared || b!=fence || !rid || rid>=SLOTS || !buffers[rid].bound ||
        !read_mem || fill>1) fail("bad batch");
    if(presend_pilot && (b!=1 || rid!=1 || fill!=1 || simulated))fail("out-of-scope pre-SENT pilot");
    prepared=b;
    uint64_t preliminary=now();
    bool available=permits(cache,preliminary,generation,g.live,0,simulated,sealed);
    report_auth(0,preliminary,available);
    if(presend_pilot)fprintf(stderr,"PRESEND_FIRST " U " " U " %u\n",b,preliminary,(unsigned)available);
    if(!available){cancel_unsubmitted(b,false,false);return;}
    uint64_t prep_start=now();
    VkFenceCreateInfo fi={.sType=VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VK(vkCreateFence(g.device,&fi,NULL,&g.fence));
    if(presend_pilot)fprintf(stderr,"PRESEND_FENCE_CREATED " U " " U "\n",b,now());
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
    fprintf(stderr,"CMD_PREP " U " " U " " U "\n",b,prep_start,now());
    uint64_t authorized=now();
    bool real_permission=permits(cache,authorized,generation,g.live,0,simulated,sealed);
    bool injected=real_permission && presend_pilot && b==1;
    if(!real_permission || injected){
        report_auth(0,authorized,false);
        if(presend_pilot)fprintf(stderr,"PRESEND_SECOND " U " " U " %u %u SUBMIT_NOT_INVOKED\n",
            b,authorized,(unsigned)real_permission,(unsigned)injected);
        vkDestroyFence(g.device,g.fence,NULL);g.fence=VK_NULL_HANDLE;
        fprintf(stderr,"UNSENT_FENCE_DESTROYED " U " " U "\n",b,now());
        VK(vkResetCommandBuffer(g.cmd,0));
        if(presend_pilot)fprintf(stderr,"PRESEND_CMD_RESET " U " " U "\n",b,now());
        cancel_unsubmitted(b,false,injected);
        return;
    }
    unsafe_submit=true;
    uint64_t submit_start=now();
    VkResult result=vkQueueSubmit(g.queue,1,&sub,g.fence);
    uint64_t submit_end=now();
    report_auth(0,authorized,true);
    fprintf(stderr,"AUTH_GAP RUN " U " " U " " U "\n",b,authorized,submit_start);
    VK(result);
    fprintf(stderr,"QUEUE_SUBMIT " U " " U " " U "\n",b,submit_start,submit_end);
    unsafe_submit=false;g.busy=true; batch=b;in_use=rid;flight=FLIGHT_SUBMITTED;
    fprintf(stderr,U " SENT " U " resource=" U "\n",now(),b,rid);
    emit("SENT",b);
}
static void wait_batch(uint64_t b) {
    if (b!=batch || flight!=FLIGHT_SUBMITTED || !g.busy || !in_use) fail("invalid wait");
    uint64_t start=now();
    VK(vkWaitForFences(g.device,1,&g.fence,VK_TRUE,GPU_NS));
    g.busy=false;
    fprintf(stderr,"FENCE_WAIT " U " " U " " U "\n",b,start,now());
    fprintf(stderr,U " WAIT " U " " U "\n",now(),b,now()-start);
    uint64_t readback_start=now();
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
    fprintf(stderr,"READBACK_STAGE " U " " U " " U "\n",b,readback_start,now());
    completed=b; flight=FLIGHT_OBSERVED;
    emit("DONE",b);
}
static void destroy(uint64_t id) {
    if (id>=SLOTS || !buffers[id].handle || blocks_destruction(flight,id,in_use)) fail("unsafe destruction");
    uint64_t start=now();
    vkDestroyBuffer(g.device,buffers[id].handle,NULL); ++destroyed;
    buffers[id]=(Buffer){0}; bindings[id]=0;
    fprintf(stderr,U " DESTROY " U " " U "\n",now(),id,now()-start);
    fprintf(stderr,"DESTROY_STAGE " U " " U " " U "\n",id,start,now());
    printf("DESTROY " U " " U " " U " %ld " U "\n",id,owner,generation,(long)getpid(),++receipt_seq);
}
static void release_memory(uint64_t id) {
    if (!id || id>=SLOTS || !memories[id].handle) fail("unknown memory");
    for (size_t i=0;i<SLOTS;i++) if (bindings[i]==id) fail("parent has live bindings");
    uint64_t start=now();
    vkFreeMemory(g.device,memories[id].handle,NULL);++frees;
    g.live-=memories[id].bytes; memories[id]=(Memory){0};
    fprintf(stderr,U " FREE " U " " U "\n",now(),id,now()-start);
    fprintf(stderr,"FREE_STAGE " U " " U " " U "\n",id,start,now());
    printf("FREE " U " " U " " U " %ld " U "\n",id,owner,generation,(long)getpid(),++receipt_seq);
}
int main(int argc,char **argv) {
    if (argc==2 && !strcmp(argv[1],"--layers")) {
        VkLayerProperties layers[128];
        uint32_t count=128;
        if (vkEnumerateInstanceLayerProperties(&count,layers)!=VK_SUCCESS) return EXIT_FAILURE;
        for (uint32_t i=0;i<count;i++) puts(layers[i].layerName);
        return EXIT_SUCCESS;
    }
    if (argc!=5) return EXIT_FAILURE;
    diagnostic=!strcmp(argv[4],"diagnostic");
    presend_pilot=!strcmp(argv[4],"presend-pilot");
    if(!diagnostic && !presend_pilot && strcmp(argv[4],"pilot"))return EXIT_FAILURE;
    validation=getenv("RETENTION_VALIDATE")!=NULL;
    owner=strtoull(argv[1],NULL,10);generation=strtoull(argv[2],NULL,10);g.ac_path=argv[3];
    setvbuf(stdout,NULL,_IOLBF,0);setvbuf(stdin,NULL,_IONBF,0);
    struct sigaction act={.sa_handler=signal_stop};
    sigemptyset(&act.sa_mask);
    if (sigaction(SIGTERM,&act,NULL)||sigaction(SIGINT,&act,NULL)||signal(SIGPIPE,SIG_IGN)==SIG_ERR)
        fail("signal setup");
    if(owner_bootstrap()<0)fail("session lock or launch protocol");
    fprintf(stderr,"IDENTITY " U " " U " %ld %ld %s\n",owner,generation,(long)getpid(),(long)gettid(),g.ac_path);
    if(!wait_coordinator())return EXIT_SUCCESS;
    identify();
    if(presend_pilot)fprintf(stderr,"PRESEND_ARMED 1 " U "\n",now());
    local_type=UINT32_MAX;
    for (uint32_t i=0;i<g.props.memoryTypeCount;i++)
        if (g.props.memoryTypes[i].heapIndex==g.heap &&
            (g.props.memoryTypes[i].propertyFlags & (VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT |
             VK_MEMORY_PROPERTY_PROTECTED_BIT | VK_MEMORY_PROPERTY_LAZILY_ALLOCATED_BIT))
             ==VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) { local_type=i;break; }
    if (local_type==UINT32_MAX) fail("no local memory type");
    VkPhysicalDeviceProperties prop;
    vkGetPhysicalDeviceProperties(g.physical,&prop);
    printf("READY " U " " U " %ld %u %u " U " %u\n",owner,generation,(long)getpid(),local_type,g.heap,
           (uint64_t)prop.limits.bufferImageGranularity,prop.limits.maxMemoryAllocationCount);
    for (;;) {
        struct pollfd pollfd={.fd=STDIN_FILENO,.events=POLLIN};
        if (poll(&pollfd,1,10000)<=0) fail("owner idle timeout");
        char line[384],op[16],extra;
        uint64_t x,y,z,w,v;
        if (!fgets(line,sizeof(line),stdin)) fail("owner IPC disconnected");
        if(!strncmp(line,"TEL1 ",5)){telemetry_control(line);continue;}
        if (sscanf(line,"%15s %" SCNu64 " %" SCNu64 " %" SCNu64 " %" SCNu64 " %" SCNu64 " %c",
            op,&x,&y,&z,&w,&v,&extra)!=6) fail("invalid command");
        check_stop();
        uint64_t service_start=now();
        fprintf(stderr,"SERVICE_BEGIN %s " U " " U "\n",op,x,service_start);
        if (!strcmp(op,"ADMIN_CLOSE")){
            if(device_requested || g.device || g.pool || g.fence || g.busy || g.live ||
               prepared || created || allocations || !g.instance || !g.nvml || x || y || z || w || v)
                fail("administrative close not authorized");
            unsigned mask=cleanup();
            if(mask!=12)fail("partial administrative closure");
            close_without_exposure("ADMIN_CLOSED",mask);
            return EXIT_SUCCESS;
        }
        else if (!strcmp(op,"STOP")) {sealed=true;puts("STOP 1");}
        else if (!strcmp(op,"CHECK")) {
            bool ok=permits(cache,now(),generation,g.live,0,0,sealed);
            printf("CHECK %u\n",(unsigned)ok);
        }
        else if (diagnostic && strcmp(op,"CLOSE") && strcmp(op,"DRAIN")) fail("diagnostic forbidden command");
        else if (!strcmp(op,"OPEN_DEVICE")){
            if(device_requested || g.device || x || y || z || w || v)fail("invalid device opening");
            device_requested=true;
            if(exposure(0,0)){setup_queue();puts("OPEN_DEVICE 1");}
        }
        else if (!g.device)fail("device not authorized and initialized");
        else if (!strcmp(op,"PREP")) {if(exposure(0,0))prep(x,y,z);}
        else if (!strcmp(op,"ALLOC")) alloc(x,y,z,w,v);
        else if (!strcmp(op,"BIND")) bind(x,y,z,w);
        else if (!strcmp(op,"RUN")) run(x,y,z,w,v);
        else if (!strcmp(op,"RETRACT")){
            if(!sealed||flight!=FLIGHT_IDLE||g.fence||g.busy||x!=batch+1||x<=prepared)fail("not safe to retract");
            prepared=x;
            cancel_unsubmitted(x,false,false);
        }
        else if (!strcmp(op,"WAIT")) wait_batch(x);
        else if (!strcmp(op,"CAN_DESTROY")) printf("CAN_DESTROY " U " %u\n",x,(unsigned)!blocks_destruction(flight,x,in_use));
        else if (!strcmp(op,"CONSUME")) {
            if (x!=batch || flight!=FLIGHT_OBSERVED || g.busy || !g.fence || !in_use) fail("invalid consume");
            vkDestroyFence(g.device,g.fence,NULL);g.fence=VK_NULL_HANDLE;in_use=0;flight=FLIGHT_IDLE;
            consumed=x;++fences;fprintf(stderr,"FENCE_DESTROYED " U " " U "\n",x,now());emit("CONSUMED",x);
        } else if (!strcmp(op,"DESTROY")) destroy(x);
        else if (!strcmp(op,"FREE")) release_memory(x);
        else if (!strcmp(op,"CLOSE") || !strcmp(op,"DRAIN") || !strcmp(op,"RETIRE_CLOSE")) {
            if(!strcmp(op,"RETIRE_CLOSE")&&!sealed)fail("retirement before exposure freeze");
            sealed=true;
            uint64_t start=now();
            fprintf(stderr,"CLEANUP_BEGIN " U " %s\n",start,op);
            if(flight!=FLIGHT_IDLE || g.busy || g.fence || unsafe_submit) fail("unresolved queue on cleanup");
            if(!strcmp(op,"DRAIN")){
                for(size_t i=0;i<SLOTS;i++)if(buffers[i].handle)destroy(i);
                for(size_t i=1;i<SLOTS;i++)if(memories[i].handle)release_memory(i);
                if(g.live || created!=destroyed || allocations!=frees)fail("residual drain state");
                fprintf(stderr,"CLEANUP_END " U " " U "\n",start,now());
                printf("DRAINED " U " " U " %ld\n",owner,generation,(long)getpid());
                fprintf(stderr,"SERVICE_END %s " U " " U " " U "\n",op,x,service_start,now());
                continue;
            }
            if(g.live || created!=destroyed || allocations!=frees)fail("residual owner state");
            unsigned mask=cleanup();
            fprintf(stderr,"CLEANUP_END " U " " U "\n",start,now());
            printf("%s " U " " U " " U " " U " " U " " U " " U " %ld 0 " U " " U
                   " " U " " U " " U " " U " %u " U "\n",
                   !strcmp(op,"RETIRE_CLOSE")?"PHYSICAL_CLOSED":"CLEAN",allocations,frees,created,destroyed,staged_bytes,
                   owner,generation,(long)getpid(),prepared,batch,completed,consumed,fences,receipt_seq,mask,g.live);
            fprintf(stderr,"SERVICE_END %s " U " " U " " U "\n",op,x,service_start,now());
            return EXIT_SUCCESS;
        } else fail("unknown command");
        fprintf(stderr,"SERVICE_END %s " U " " U " " U "\n",op,x,service_start,now());
    }
}

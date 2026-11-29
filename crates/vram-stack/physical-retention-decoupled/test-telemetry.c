#define main real_owner_main
#include "owner.c"
#undef main
#include <assert.h>

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceMemoryProperties2(
        VkPhysicalDevice physical,VkPhysicalDeviceMemoryProperties2 *out) {
    (void)physical;
    out->memoryProperties.memoryHeapCount=1;
    out->memoryProperties.memoryHeaps[0].size=PHYSICAL;
    VkPhysicalDeviceMemoryBudgetPropertiesEXT *b=out->pNext;
    b->heapBudget[0]=6010000000;
    b->heapUsage[0]=0;
}
nvmlReturn_t nvmlDeviceGetTemperatureV(nvmlDevice_t gpu,nvmlTemperature_t *v){
    (void)gpu;v->temperature=40;return NVML_SUCCESS;
}
nvmlReturn_t nvmlDeviceGetMemoryInfo_v2(nvmlDevice_t gpu,nvmlMemory_v2_t *v){
    (void)gpu;v->total=PHYSICAL;v->free=PHYSICAL;v->used=0;v->reserved=0;return NVML_SUCCESS;
}
static void exchange(const Telemetry *p){
    char frame[384];
    assert(telemetry_line(frame,sizeof(frame),p)>0);
    telemetry_control(frame);
}
int main(void){
    const char token[]="00000000000000000000000000000001";
    assert(!setenv("RETENTION_SESSION",token,1));
    g.ac_path="/sys/class/power_supply/ADP1/online";g.heap=0;owner=501;generation=31;
    fprintf(stderr,"SESSION %s 10000000-0000-0000-0000-000000000000 %ld\n",token,(long)getpid());
    fprintf(stderr,"IDENTITY 501 31 %ld %ld %s\n",(long)getpid(),(long)getpid(),g.ac_path);
    uint64_t at=now();
    Telemetry p={.type='E',.generation=31,.seq=1,.source=AC_POWER,.begin=at,
                 .end=at,.state=TEL_OK,.code=2,.value={0x310a,0,0},.complete=1};
    memcpy(p.token,token,sizeof(token));
    exchange(&p);
    assert(!permits(cache,now(),generation,0,0,0,false));
    p=(Telemetry){.type='Q',.generation=31,.seq=1,.begin=at};
    memcpy(p.token,token,sizeof(token));
    for(unsigned n=NVML_TEMP;n<=TELEMETRY_PUBLICATION;n++){p.source=n;exchange(&p);}
    assert(permits(cache,now(),generation,0,0,0,false));
    assert(!permits(cache,at+NS500+1,generation,0,0,0,false));
    assert(!permits(cache,now(),generation,0,0,0,true));
    Telemetry parsed={0};
    assert(!telemetry_parse("TEL1 R invalid request\n",&parsed));
    assert(!telemetry_parse("TEL1 Q 00000000000000000000000000000001 18446744073709551616 1 1 1 0 0 0 0 0 0 0 0\n",&parsed));
    puts("C_OWNER_TELEMETRY_OFFLINE_PASS");
}


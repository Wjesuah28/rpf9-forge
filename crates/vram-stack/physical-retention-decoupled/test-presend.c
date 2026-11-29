#define main real_owner_main
#include "owner.c"
#undef main
#include <assert.h>

static unsigned made, destroyed_stub, begin, ended, resets, submits;
static bool invalidate_on_end;

VKAPI_ATTR VkResult VKAPI_CALL vkCreateFence(VkDevice d,const VkFenceCreateInfo *i,
                                              const VkAllocationCallbacks *a,VkFence *out) {
    (void)d;(void)i;(void)a;
    ++made;*out=(VkFence)(uintptr_t)1;return VK_SUCCESS;
}
VKAPI_ATTR void VKAPI_CALL vkDestroyFence(VkDevice d,VkFence f,const VkAllocationCallbacks *a) {
    (void)d;(void)a;
    assert(f==(VkFence)(uintptr_t)1 && !submits);
    ++destroyed_stub;
}
VKAPI_ATTR VkResult VKAPI_CALL vkResetCommandBuffer(VkCommandBuffer c,VkCommandBufferResetFlags flags) {
    (void)c;(void)flags;
    if(resets)assert(ended && destroyed_stub);
    ++resets;return VK_SUCCESS;
}
VKAPI_ATTR VkResult VKAPI_CALL vkBeginCommandBuffer(VkCommandBuffer c,const VkCommandBufferBeginInfo *i) {
    (void)c;(void)i;
    assert(made==1 && resets==1);++begin;return VK_SUCCESS;
}
VKAPI_ATTR VkResult VKAPI_CALL vkEndCommandBuffer(VkCommandBuffer c) {
    (void)c;assert(begin==1);++ended;
    if(invalidate_on_end)cache.online=false;
    return VK_SUCCESS;
}
VKAPI_ATTR void VKAPI_CALL vkCmdFillBuffer(VkCommandBuffer c,VkBuffer b,VkDeviceSize off,VkDeviceSize n,uint32_t v) {
    (void)c;(void)b;(void)off;(void)n;(void)v;
}
VKAPI_ATTR void VKAPI_CALL vkCmdCopyBuffer(VkCommandBuffer c,VkBuffer a,VkBuffer b,uint32_t n,const VkBufferCopy *i) {
    (void)c;(void)a;(void)b;(void)n;(void)i;
}
VKAPI_ATTR void VKAPI_CALL vkCmdPipelineBarrier(VkCommandBuffer c,VkPipelineStageFlags a,VkPipelineStageFlags b,
                                               VkDependencyFlags f,uint32_t mn,const VkMemoryBarrier *m,
                                               uint32_t bn,const VkBufferMemoryBarrier *mb,
                                               uint32_t in,const VkImageMemoryBarrier *mi) {
    (void)c;(void)a;(void)b;(void)f;(void)mn;(void)m;(void)bn;(void)mb;(void)in;(void)mi;
}
VKAPI_ATTR VkResult VKAPI_CALL vkQueueSubmit(VkQueue q,uint32_t n,const VkSubmitInfo *i,VkFence f) {
    (void)q;(void)n;(void)i;(void)f;
    assert(!presend_pilot && ended==1);
    ++submits;return VK_SUCCESS;
}
static void fixture(bool armed,bool online,bool invalidate) {
    made=destroyed_stub=begin=ended=resets=submits=0;
    invalidate_on_end=invalidate;
    memset(&g,0,sizeof(g));memset(buffers,0,sizeof(buffers));
    generation=707;owner=77;prepared=batch=in_use=0;read_mem=1;
    sealed=unsafe_submit=false;presend_pilot=armed;flight=FLIGHT_IDLE;
    buffers[1].bound=true;check_size[1]=4;
    uint64_t t=now();
    cache=(Capture){.seq=1,.generation=generation,.budget=6010000000,.temp=39,.online=online};
    for(unsigned i=0;i<4;i++)cache.src[i]=(Source){t,t,true};
}
int main(void) {
    assert(!setenv("RETENTION_SESSION","0123456789abcdef0123456789abcdef",1));
    fixture(true,true,false);
    run(1,1,1,1,0);
    assert(prepared==1 && !batch && sealed && !g.busy && !unsafe_submit && flight==FLIGHT_IDLE);
    assert(made==1 && ended==1 && destroyed_stub==1 && resets==2 && !g.fence && !submits);
    fprintf(stderr,"CASE_PASS authorized first and second real checks, restrictive override\n");

    fixture(true,false,false);
    run(1,1,1,1,0);
    assert(!made && !ended && !resets && !submits && sealed);
    fprintf(stderr,"CASE_PASS real denial before preparation\n");

    fixture(true,true,true);
    run(1,1,1,1,0);
    assert(made==1 && ended==1 && destroyed_stub==1 && resets==2 && !submits && sealed);
    fprintf(stderr,"CASE_PASS real denial at revalidation cannot be overridden\n");

    fixture(false,true,false);
    run(1,1,1,1,0);
    assert(made==1 && ended==1 && !destroyed_stub && resets==1 && submits==1 && !sealed);
    assert(batch==1 && flight==FLIGHT_SUBMITTED &&
           !can_cancel_unsubmitted(flight,true,g.busy,g.fence!=VK_NULL_HANDLE));
    fprintf(stderr,"CASE_PASS normal mode and no post-SENT cancellation\n");
}


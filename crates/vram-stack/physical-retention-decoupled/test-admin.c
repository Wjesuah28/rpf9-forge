#define main real_owner_main
#include "owner.c"
#undef main
#include <assert.h>
#include <sys/wait.h>

static unsigned destroyed_instances, shutdown_calls;
static bool partial;

VKAPI_ATTR void VKAPI_CALL vkDestroyInstance(VkInstance instance,const VkAllocationCallbacks *callbacks) {
    (void)callbacks;
    assert(instance==(VkInstance)(uintptr_t)1);
    ++destroyed_instances;
}
nvmlReturn_t nvmlShutdown(void) {
    ++shutdown_calls;
    return partial?NVML_ERROR_UNKNOWN:NVML_SUCCESS;
}
const char *nvmlErrorString(nvmlReturn_t r) {
    (void)r;
    return "simulated administrative fault";
}
int main(void) {
    g.instance=(VkInstance)(uintptr_t)1;g.nvml=true;
    assert(cleanup()==12);
    assert(destroyed_instances==1 && shutdown_calls==1);
    pid_t pid=fork();
    assert(pid>=0);
    if(!pid){partial=true;cleanup();_Exit(90);}
    int status;
    assert(waitpid(pid,&status,0)==pid && WIFEXITED(status) && WEXITSTATUS(status)==1);
    puts("ADMIN_TEST complete=12 partial=refused");
}


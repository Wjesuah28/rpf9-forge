#ifndef SAFETY_H
#define SAFETY_H
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#define NS500 UINT64_C(500000000)
#define NS1S UINT64_C(1000000000)
#define MIB UINT64_C(1048576)
#define CAP (256*MIB)
typedef struct {
    uint64_t start,end;
    bool valid;
} Source;
typedef struct {
    Source src[4];
    uint64_t seq, generation, budget, usage, global, nonlocal;
    unsigned temp;
    bool online;
} Capture;
static inline const char *ac_state(int n,const char *value){
    if(n<0)return "ReadError";
    if(n==2 && value[1]=='\n'){
        if(value[0]=='1')return "ConfirmedOnline";
        if(value[0]=='0')return "ConfirmedOffline";
    }
    return "InvalidValue";
}
static inline uint64_t ceil_mib(uint64_t n) {
    return n/MIB+(n%MIB!=0);
}
static inline bool fresh(Capture s,uint64_t now,uint64_t generation){
    if(!s.online || s.temp>=85 || !s.seq || s.generation!=generation) return false;
    uint64_t prior=0;
    for(unsigned i=0;i<4;i++){
        Source p=s.src[i];
        if(!p.valid || p.start<prior || p.start>p.end || p.end>now ||
           p.end-p.start>NS500 || now-p.start>NS500) return false;
        prior=p.end;
    }
    return true;
}
static inline bool permits(Capture s,uint64_t now,uint64_t generation,
                           uint64_t charged,uint64_t staged,uint64_t simulated_global,bool sealed){
    if(sealed || !fresh(s,now,generation) || charged>CAP || staged>CAP-charged) return false;
    uint64_t local=ceil_mib(s.usage), global=ceil_mib(s.global), all=ceil_mib(charged+staged);
    if(simulated_global>global)global=simulated_global;
    return global<=4800 && all<=4800-global && s.budget/MIB>=local+512+all;
}
#endif

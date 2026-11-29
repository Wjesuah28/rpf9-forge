#include <assert.h>
#include "safety.h"
#include "flight.h"
int main(void) {
    assert(!strcmp(ac_state(2,"1\n"),"ConfirmedOnline"));
    assert(!strcmp(ac_state(2,"0\n"),"ConfirmedOffline"));
    assert(!strcmp(ac_state(0,""),"InvalidValue"));
    assert(!strcmp(ac_state(-1,""),"ReadError"));
    Capture s={.generation=1,.seq=1,.online=true,.budget=5739*MIB,.global=4400*MIB,.temp=40};
    for(unsigned i=0;i<4;i++)s.src[i]=(Source){i+1,i+1,true};
    assert(permits(s,10,1,100*MIB,100*MIB,0,false));
    assert(!permits(s,10,1,200*MIB,100*MIB,0,false));
    assert(!permits(s,10,1,100*MIB,100*MIB,4700,false));
    assert(permits(s,10,1,100*MIB,100*MIB,100,false));
    assert(!permits(s,10,2,100*MIB,100*MIB,0,false));
    assert(!permits(s,10,1,100*MIB,100*MIB,0,true));
    assert(!permits(s,NS500+2,1,100*MIB,100*MIB,0,false));
    s.src[3].valid=false;
    assert(!permits(s,10,1,0,0,0,false));
    assert(can_cancel_unsubmitted(FLIGHT_IDLE,false,false,false));
    assert(!can_cancel_unsubmitted(FLIGHT_IDLE,true,false,false));
    assert(!can_cancel_unsubmitted(FLIGHT_IDLE,false,true,false));
    assert(!can_cancel_unsubmitted(FLIGHT_IDLE,false,false,true));
    assert(!can_cancel_unsubmitted(FLIGHT_SUBMITTED,false,false,false));
    assert(blocks_destruction(FLIGHT_SUBMITTED,0,7));
    assert(blocks_destruction(FLIGHT_OBSERVED,0,7));
    assert(!blocks_destruction(FLIGHT_IDLE,0,0));
}

#define _GNU_SOURCE
#include <stdbool.h>
#include <stdint.h>
#include <time.h>
#include "../owner-transport.h"
#include "../safety.h"
#include "../flight.h"
#include "../telemetry.h"
#define U "%" PRIu64
static uint64_t ns(void) {
    struct timespec t;
    if(clock_gettime(CLOCK_MONOTONIC,&t))exit(90);
    return (uint64_t)t.tv_sec*UINT64_C(1000000000)+(uint64_t)t.tv_nsec;
}
static void pause_ms(long ms) {
    struct timespec t={.tv_sec=ms/1000,.tv_nsec=(ms%1000)*1000000};
    if(nanosleep(&t,0))exit(91);
}
int main(int argc,char **argv) {
    if(argc!=5 || owner_bootstrap()<0)return 2;
    const char *mode=getenv("RETENTION_FIXTURE");
    if(!mode)return 3;
    uint64_t oid=strtoull(argv[1],0,10),gen=strtoull(argv[2],0,10);
    long pid=(long)getpid();
    uint64_t prepared=0,sent=0,done=0,consumed=0,seq=0,receipt=0,bytes=0,live=0;
    bool buffer=false,allocated=false,sealed=false;
    unsigned made=0,used=0,freed=0,killed=0;
    if(!strncmp(mode,"consult_",8)) {
        char request[128];
        if(!fgets(request,sizeof(request),stdin) || strcmp(request,"CONSULT 0 0 0 0 0\n"))return 20;
        if(!strcmp(mode,"consult_blocked")) {
            pause_ms(850);
            fprintf(stderr,"MOCK_EXIT %ld 19\n",pid);
            return 19;
        }
        bool offline=!strcmp(mode,"consult_offline"),error=!strcmp(mode,"consult_error");
        const char *result=offline?"ConfirmedOffline 2 0 300a":
            error?"ReadError -1 5 -":"ConfirmedOnline 2 0 310a";
        uint64_t t=ns();
        printf("CONSULT_RESULT " U " " U " %ld %s " U " " U " %s\n",
               oid,gen,pid,getenv("RETENTION_SESSION"),t,t,result);
        if(offline || error) {
            printf("CONSULT_CLOSED " U " " U " %ld %s 0\n",oid,gen,pid,getenv("RETENTION_SESSION"));
            fprintf(stderr,"MOCK_EXIT %ld 0\n",pid);
            return 0;
        }
        if(!fgets(request,sizeof(request),stdin) || strcmp(request,"CONTINUE 0 0 0 0 0\n"))return 21;
    }
    bool decoupled=!strncmp(mode,"decoupled_",10);
    if(decoupled){
        char startup[128];
        if(!fgets(startup,sizeof(startup),stdin))return 24;
        if(!strcmp(startup,"CONSULT_CLOSE 0 0 0 0 0\n")){
            printf("CONSULT_CLOSED " U " " U " %ld %s 0\n",oid,gen,pid,getenv("RETENTION_SESSION"));
            return 0;
        }
        if(strcmp(startup,"CONTINUE 0 0 0 0 0\n"))return 25;
    }
    uint64_t ac_begin=0;
    printf("READY " U " " U " %ld 1 0 64 4096\n",oid,gen,pid);
    char line[256],op[16];
    while(fgets(line,sizeof(line),stdin)){
        if(decoupled && !strncmp(line,"TEL1 ",5)){
            Telemetry v={0};
            if(!telemetry_parse(line,&v) || v.generation!=gen || strcmp(v.token,getenv("RETENTION_SESSION")))return 26;
            if(v.type=='E'){
                ac_begin=v.begin;v.type='A';
            }else{
                if((v.source==NVML_TEMP&&!strcmp(mode,"decoupled_timeout_temp")) ||
                   (v.source==VULKAN_BUDGET&&!strcmp(mode,"decoupled_timeout_budget"))){
                    pause_ms(650);fprintf(stderr,"MOCK_EXIT %ld 26\n",pid);return 26;
                }
                if(v.source==VULKAN_BUDGET&&!strcmp(mode,"decoupled_slow_budget")){
                    fprintf(stderr,"BUDGET_BEGIN\n");
                    pause_ms(120);
                    fprintf(stderr,"BUDGET_END\n");
                }
                v.type='R';v.begin=ns();v.state=TEL_OK;v.complete=1;
                if(v.source==NVML_TEMP)v.value[0]=39;
                if(v.source==NVML_MEMORY)v.value[0]=0;
                if(v.source==VULKAN_BUDGET)v.value[0]=6010000000;
                if(v.source==TELEMETRY_PUBLICATION){v.value[0]=live;v.begin=ac_begin;}
                v.end=ns();
            }
            char framed[384];
            telemetry_line(framed,sizeof(framed),&v);
            fputs(framed,stdout);
            continue;
        }
        uint64_t a,b,c,d,e;
        if(sscanf(line,"%15s %" SCNu64 " %" SCNu64 " %" SCNu64 " %" SCNu64 " %" SCNu64,
                  op,&a,&b,&c,&d,&e)!=6)return 4;
        fprintf(stderr,"MOCK_COMMAND %s " U "\n",op,a);
        if(!strcmp(op,"ADMIN_CLOSE")){
            const char *token=!strcmp(mode,"consult_forged")?"00000000000000000000000000000000":getenv("RETENTION_SESSION");
            unsigned mask=!strcmp(mode,"consult_partial")?4:12;
            printf("ADMIN_CLOSED " U " " U " %ld %s %u\n",oid,gen,pid,token,mask);
            fprintf(stderr,"MOCK_EXIT %ld 0\n",pid);
            return 0;
        } else if(!strcmp(op,"OPEN_DEVICE") && (!strncmp(mode,"consult_",8)||decoupled)){
            if(!strcmp(mode,"consult_timeout_open")) {
                pause_ms(650);
                fprintf(stderr,"MOCK_EXIT %ld 23\n",pid);
                return 23;
            }
            puts("OPEN_DEVICE 1");
        } else if(!strcmp(op,"PREP")){buffer=true;++made;bytes=b;
            printf("REQ " U " " U " 4 2 1 0 0 0\n",a,b);}
        else if(!strcmp(op,"ALLOC")){allocated=true;++used;live=b;printf("ALLOC " U "\n",a);}
        else if(!strcmp(op,"BIND")){printf("BIND " U "\n",a);}
        else if(!strcmp(op,"SAMPLE")){
            if(!strcmp(mode,"late"))pause_ms(350);
            if(!strcmp(mode,"silent")){pause_ms(850);fprintf(stderr,"MOCK_EXIT %ld 19\n",pid);return 19;}
            uint64_t t=ns();
            printf("SAMPLE " U " " U " " U " " U " 1 6010000000 0 0 50000000 39 " U "\n",gen,++seq,t,t,live);
        } else if(!strcmp(op,"RETRACT")&&decoupled){
            if(!sealed || sent!=consumed || a<=prepared)return 27;
            prepared=a;
            printf("CANCELLED_UNSUBMITTED " U " " U " %ld %s " U " 0 1\n",
                   oid,gen,pid,getenv("RETENTION_SESSION"),a);
        } else if(!strcmp(op,"RUN")){
            prepared=a;
            if(!strcmp(mode,"no_run_reply")){
                pause_ms(650);
                fprintf(stderr,"MOCK_EXIT %ld 23\n",pid);return 23;
            }
            bool deny=!strcmp(mode,"deny") || !strcmp(mode,"forged") || !strcmp(mode,"wrong_generation") ||
                      !strcmp(mode,"wrong_batch") || !strcmp(mode,"fence_present") || !strcmp(mode,"pause_revalidate") ||
                      !strcmp(mode,"presend") || !strcmp(mode,"presend_real_denied") || !strcmp(mode,"unarmed_injected");
            if(deny){
                if(!strcmp(mode,"pause_revalidate")){
                    uint64_t begin=ns(),t=begin-(NS500-50000000);
                    Capture sample={.generation=gen,.seq=1,.online=true,.temp=39,.budget=6010000000};
                    for(unsigned i=0;i<4;i++)sample.src[i]=(Source){t,t,true};
                    if(!permits(sample,begin,gen,0,0,0,false))return 10;
                    pause_ms(100);
                    uint64_t check=ns();
                    if(permits(sample,check,gen,0,0,0,false))return 11;
                    fprintf(stderr,"MOCK_REVALIDATION " U " " U " " U " DENIED\n",t,begin,check);
                }
                if(!can_cancel_unsubmitted(FLIGHT_IDLE,false,false,false))return 12;
                const char *tag=!strcmp(mode,"forged")?"00000000000000000000000000000000":getenv("RETENTION_SESSION");
                printf("CANCELLED_UNSUBMITTED " U " " U " %ld %s " U " 0 %d%s\n",
                       oid,gen+(!strcmp(mode,"wrong_generation")),pid,tag,a+(!strcmp(mode,"wrong_batch")),
                       strcmp(mode,"fence_present")!=0,
                       (!strcmp(mode,"presend") || !strcmp(mode,"unarmed_injected"))?" INJECTED_SECOND":"");
                sealed=true;
            } else {
                if(sealed)return 5;
                sent=a;printf("SENT " U " " U " 0 " U " " U "\n",oid,gen,a,a);
            }
        } else if(!strcmp(op,"WAIT")){
            if(!strcmp(mode,"disconnect")){fprintf(stderr,"MOCK_EXIT %ld 17\n",pid);return 17;}
            if(!strcmp(mode,"after_sent")){
                printf("CANCELLED_UNSUBMITTED " U " " U " %ld %s " U " 0 1\n",
                       oid,gen,pid,getenv("RETENTION_SESSION"),a);
            } else {
                done=a;printf("DONE " U " " U " 0 " U " " U "\n",oid,gen,a,a);
            }
        } else if(!strcmp(op,"CONSUME")){
            consumed=a;printf("CONSUMED " U " " U " 0 " U " " U "\n",oid,gen,a,a);
        } else if(!strcmp(op,"STOP")){sealed=true;puts("STOP 1");}
        else if(!strcmp(op,"DRAIN")){
            if(sent!=consumed)return 6;
            sealed=true;
            if(buffer){
                printf("DESTROY 2 " U " " U " %ld " U "\n",oid,gen,pid,++receipt);
                ++killed;buffer=false;
            }
            if(!strcmp(mode,"decoupled_partial"))return 28;
            if(allocated){
                printf("FREE 7 " U " " U " %ld " U "\n",oid,gen,pid,++receipt);
                ++freed;allocated=false;live=0;
            }
            printf("DRAINED " U " " U " %ld\n",oid,gen,pid);
        } else if(!strcmp(op,"CLOSE")||!strcmp(op,"RETIRE_CLOSE")){
            if(!strcmp(mode,"decoupled_no_receipt"))return 0;
            if(!strcmp(mode,"no_receipt")){fprintf(stderr,"MOCK_EXIT %ld 0\n",pid);return 0;}
            printf("%s %u %u %u %u " U " " U " " U " %ld 0 " U " " U " " U " " U " " U " " U " %u " U "\n",
                   !strcmp(op,"RETIRE_CLOSE")?"PHYSICAL_CLOSED":"CLEAN",
                   used,freed,made,killed,(done?bytes:0),oid,gen,pid,prepared,sent,done,consumed,consumed,receipt,
                   !strcmp(mode,"partial")?7:15,live);
            if(!strcmp(mode,"decoupled_stuck_exit"))pause_ms(700);
            fprintf(stderr,"MOCK_EXIT %ld 0\n",pid);return 0;
        } else if(!strcmp(op,"EXIT")){
            fprintf(stderr,"MOCK_EXIT %ld 0\n",pid);return 0;
        } else return 7;
    }
    fprintf(stderr,"MOCK_EXIT %ld 0 EOF\n",pid);
    return 0;
}


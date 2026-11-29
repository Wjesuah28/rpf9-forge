#ifndef RETENTION_TELEMETRY_H
#define RETENTION_TELEMETRY_H
#include <inttypes.h>
#include <errno.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
enum {AC_POWER=1,NVML_TEMP,NVML_MEMORY,VULKAN_BUDGET,TELEMETRY_PUBLICATION};
enum {TEL_PENDING=0,TEL_OK,TEL_OFFLINE,TEL_LATE,TEL_OPEN_ERROR,TEL_READ_ERROR,TEL_INVALID,TEL_ERROR};
typedef struct {
    char type,token[33];
    uint64_t generation,seq,source,begin,end,state,error,value[3],complete;
    int64_t code;
} Telemetry;
static inline int telemetry_line(char *line,size_t n,const Telemetry *s){
    return snprintf(line,n,"TEL1 %c %s %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64
                    " %" PRIu64 " %" PRId64 " %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64 "\n",
            s->type,s->token,s->generation,s->seq,s->source,s->begin,s->end,s->state,s->code,s->error,
            s->value[0],s->value[1],s->value[2],s->complete);
}
static inline bool telemetry_parse(const char *line,Telemetry *s){
    char exact[384],copy[384],*fields[15],*save=NULL;
    size_t n=strlen(line);
    if(n>=sizeof(copy)||!n||line[n-1]!='\n')return false;
    memcpy(copy,line,n+1);
    unsigned count=0;
    for(char *word=strtok_r(copy," \n",&save);word;word=strtok_r(NULL," \n",&save)){
        if(count==15)return false;
        fields[count++]=word;
    }
    if(count!=15||strcmp(fields[0],"TEL1")||strlen(fields[1])!=1||
       strlen(fields[2])!=32||strspn(fields[2],"0123456789abcdef")!=32)return false;
    uint64_t *slots[]={&s->generation,&s->seq,&s->source,&s->begin,&s->end,&s->state,
                       NULL,&s->error,&s->value[0],&s->value[1],&s->value[2],&s->complete};
    s->type=fields[1][0];
    memcpy(s->token,fields[2],33);
    for(unsigned i=0;i<12;i++){
        char *end=NULL;
        errno=0;
        if(slots[i]){
            if(*fields[i+3]<'0'||*fields[i+3]>'9')return false;
            uintmax_t value=strtoumax(fields[i+3],&end,10);
            if(errno||*end||value>UINT64_MAX)return false;
            *slots[i]=value;
        }else{
            intmax_t value=strtoimax(fields[i+3],&end,10);
            if(errno||*end||value<INT64_MIN||value>INT64_MAX)return false;
            s->code=value;
        }
    }
    return telemetry_line(exact,sizeof(exact),s)>0 && !strcmp(exact,line);
}
static inline uint64_t mono_ns(void){
    struct timespec t;
    if(clock_gettime(CLOCK_MONOTONIC,&t))return 0;
    return (uint64_t)t.tv_sec*UINT64_C(1000000000)+(uint64_t)t.tv_nsec;
}
static inline bool telemetry_request(const Telemetry *s,uint64_t generation,uint64_t seq,uint64_t source){
    return s->type=='Q' && !strcmp(s->token,getenv("RETENTION_SESSION")) &&
           s->generation==generation && s->seq==seq && s->source==source && s->begin && !s->end &&
           !s->state && !s->code && !s->error && !s->value[0] && !s->value[1] && !s->value[2] && !s->complete;
}
#endif


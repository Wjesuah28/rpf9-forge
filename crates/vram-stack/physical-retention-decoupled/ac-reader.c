#define _GNU_SOURCE
#include <signal.h>
#include <limits.h>
#include <poll.h>
#include <stdint.h>
#include "owner-transport.h"
#include "telemetry.h"
#include "safety.h"

static void measure(Telemetry *s,const char *path){
    s->type='R';s->begin=mono_ns();s->code=-1;s->state=TEL_OPEN_ERROR;
    int fd=open(path,O_RDONLY|O_CLOEXEC);
    if(fd<0)s->error=(uint64_t)errno;
    else {
        unsigned char bytes[8];
        ssize_t n=read(fd,bytes,sizeof(bytes));
        s->code=n;
        if(n<0){s->state=TEL_READ_ERROR;s->error=(uint64_t)errno;}
        else {
            s->state=TEL_INVALID;
            for(ssize_t i=0;i<n;i++)s->value[0]=(s->value[0]<<8)|bytes[i];
            if(n==2 && bytes[1]=='\n'){
                if(bytes[0]=='1')s->state=TEL_OK;
                if(bytes[0]=='0')s->state=TEL_OFFLINE;
            }
        }
        close(fd);
    }
    s->end=mono_ns();s->complete=1;
    if(s->end<s->begin || s->end-s->begin>NS500)s->state=TEL_LATE;
}
int main(int argc,char **argv){
    if(argc!=3 || close_range(3,UINT_MAX,0))return 10;
    struct stat channel,errors;
    if(fstat(STDOUT_FILENO,&channel)||!S_ISSOCK(channel.st_mode)||
       fstat(STDERR_FILENO,&errors)||!S_ISREG(errors.st_mode))return 11;
    if(signal(SIGPIPE,SIG_IGN)==SIG_ERR)return 12;
#ifdef AC_TEST_IGNORE_TERM
    if(signal(SIGTERM,SIG_IGN)==SIG_ERR)return 13;
#endif
    int hold=owner_bootstrap();
    if(hold!=3 || fcntl(4,F_GETFD)!=-1 || errno!=EBADF)return 14;
    uint64_t generation=strtoull(argv[1],NULL,10),issued=mono_ns(),seq=0;
    if(!generation||!issued)return 15;
    printf("AC_READY %" PRIu64 "\n",issued);
    fprintf(stderr,"AC_DESCRIPTOR_BOUNDARY fd=0:socket fd=1:socket fd=2:log fd=3:lock closed=4+\n");
    char line[384],reply[384];
    for(;;){
        if(!fgets(line,sizeof(line),stdin))return 16;
        if(!strcmp(line,"FINISH\n")){
            puts("AC_EXIT 0");
            return 0;
        }
        Telemetry packet={0};
        uint64_t seen=mono_ns();
        if(!telemetry_parse(line,&packet)||!telemetry_request(&packet,generation,seq,AC_POWER)||
           seen<issued||seen-issued<NS1S||packet.begin>seen||seq==UINT64_MAX){
            fprintf(stderr,"AC_REQUEST_REJECTED\n");
            return 17;
        }
        measure(&packet,argv[2]);
        issued=packet.end;++seq;
        if(telemetry_line(reply,sizeof(reply),&packet)<0)return 18;
        const char *states[]={"Pending","ConfirmedOnline","ConfirmedOffline","DeadlineExceeded",
                              "OpenError","ReadError","InvalidValue","ApiError"};
        fprintf(stderr,"AC_RESULT %s\n%s",states[packet.state],reply);
#ifdef AC_TEST_WRONG_FRAMES
        Telemetry foreign=packet;
        foreign.generation++;
        char injected[384];
        telemetry_line(injected,sizeof(injected),&foreign);
        fputs(injected,stdout);
        foreign=packet;foreign.token[0]=foreign.token[0]=='0'?'1':'0';
        telemetry_line(injected,sizeof(injected),&foreign);
        fputs(injected,stdout);
        if(packet.seq){
            foreign=packet;foreign.seq--;
            telemetry_line(injected,sizeof(injected),&foreign);
            fputs(injected,stdout);
        }
        puts("TEL1 R truncated");
#endif
        fputs(reply,stdout);
        if(fflush(stdout)==EOF)return 19;
    }
}


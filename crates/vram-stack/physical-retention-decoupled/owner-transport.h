#ifndef OWNER_TRANSPORT_H
#define OWNER_TRANSPORT_H
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

/* stdin inherits the coordinator's locked open file description. stdout
   inherits the bidirectional socket. Do not call LOCK_UN on the inherited OFD. */
static int owner_bootstrap(void) {
    const char *path=getenv("RETENTION_LOCK_PATH");
    const char *session=getenv("RETENTION_SESSION");
    const char *boot=getenv("RETENTION_BOOT");
    struct stat fd, named;
    if(!path || !session || strlen(session)!=32 || !boot || strlen(boot)!=36 ||
       fstat(STDIN_FILENO,&fd) || lstat(path,&named) || !S_ISREG(fd.st_mode) ||
       fd.st_dev!=named.st_dev || fd.st_ino!=named.st_ino || fd.st_uid!=geteuid() ||
       fd.st_nlink!=1 || (fd.st_mode&07777)!=0600)
        return -1;
    /* An independent open must be blocked, and the inherited OFD must own it. */
    int other=open(path,O_RDONLY|O_CLOEXEC|O_NOFOLLOW);
    if(other<0)return -1;
    int result=flock(other,LOCK_EX|LOCK_NB), problem=errno;
    close(other);
    if(result==0 || (problem!=EAGAIN && problem!=EWOULDBLOCK))return -1;
    if(flock(STDIN_FILENO,LOCK_EX|LOCK_NB))return -1;
    int hold=fcntl(STDIN_FILENO,F_DUPFD_CLOEXEC,3);
    if(hold<0 || fcntl(hold,F_GETFD)!=FD_CLOEXEC || dup2(STDOUT_FILENO,STDIN_FILENO)<0)return -1;
    fprintf(stderr,"LOCK_INHERITED %d CLOEXEC 1\n",hold);
    fprintf(stderr,"LOCK_DOMAIN %" PRIuMAX " %" PRIuMAX "\n",(uintmax_t)fd.st_dev,(uintmax_t)fd.st_ino);
    setvbuf(stdin,NULL,_IONBF,0);
    setvbuf(stdout,NULL,_IOLBF,0);
    printf("HELLO %ld\n",(long)getpid());
    fprintf(stderr,"SESSION %s %s %ld\n",session,boot,(long)getpid());
    char line[128];
    if(!fgets(line,sizeof(line),stdin) || strcmp(line,"START 0 0 0 0 0\n"))return -1;
    /* Keep hold open until process exit, including when the coordinator dies. */
    return hold;
}
#endif


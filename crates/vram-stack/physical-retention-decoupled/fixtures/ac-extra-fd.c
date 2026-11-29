#define main reader_entry
#include "../ac-reader.c"
#undef main
#include <assert.h>
int main(int argc,char **argv){
    int extra=open("/dev/null",O_RDONLY);
    assert(extra>=3 && dup2(extra,42)==42);
    int result=reader_entry(argc,argv);
    assert(fcntl(42,F_GETFD)==-1&&errno==EBADF);
    return result;
}

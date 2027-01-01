// Signed console file server. The parent has already authenticated and
// indexed one release. There is no socket pathname, command or filesystem API.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

#if defined(__x86_64__)
#define ARCH AUDIT_ARCH_X86_64
#elif defined(__aarch64__)
#define ARCH AUDIT_ARCH_AARCH64
#else
#error Unsupported console worker architecture
#endif

static int confine(void) {
    struct sock_filter rules[] = {
        BPF_STMT(BPF_LD+BPF_W+BPF_ABS, offsetof(struct seccomp_data, arch)),
        BPF_JUMP(BPF_JMP+BPF_JEQ+BPF_K, ARCH, 1, 0),
        BPF_STMT(BPF_RET+BPF_K, SECCOMP_RET_KILL_PROCESS),
        BPF_STMT(BPF_LD+BPF_W+BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP+BPF_JEQ+BPF_K, SYS_exit_group, 3, 0),
        BPF_JUMP(BPF_JMP+BPF_JEQ+BPF_K, SYS_exit, 2, 0),
        BPF_JUMP(BPF_JMP+BPF_JEQ+BPF_K, SYS_read, 3, 0),
        BPF_JUMP(BPF_JMP+BPF_JEQ+BPF_K, SYS_write, 2, 1),
        BPF_STMT(BPF_RET+BPF_K, SECCOMP_RET_ALLOW),
        BPF_STMT(BPF_RET+BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_STMT(BPF_LD+BPF_W+BPF_ABS, offsetof(struct seccomp_data, args[0])),
        BPF_JUMP(BPF_JMP+BPF_JEQ+BPF_K, 0, 0, 1),
        BPF_STMT(BPF_RET+BPF_K, SECCOMP_RET_ALLOW),
        BPF_STMT(BPF_RET+BPF_K, SECCOMP_RET_ERRNO | EPERM)
    };
    struct sock_fprog filter = {sizeof(rules)/sizeof(*rules), rules};
    if (!getuid() || getuid()!=geteuid() || !getgid() || getgid()!=getegid()
        || prctl(PR_GET_NO_NEW_PRIVS,0,0,0,0)!=1
        || prctl(PR_SET_DUMPABLE,0,0,0,0)
        || prctl(PR_SET_SECCOMP,SECCOMP_MODE_FILTER,&filter)) return -1;
    // Fail closed if this process can open even a harmless file or socket.
    if (open("/dev/null",O_RDONLY)!=-1 || errno!=EPERM) return -1;
    if (socket(AF_UNIX,SOCK_STREAM,0)!=-1 || errno!=EPERM) return -1;
    return 0;
}

static int transfer(void *ptr, size_t n, int sending) {
    unsigned char *p=ptr;
    while (n) {
        ssize_t done=sending ? write(0,p,n) : read(0,p,n);
        if (done<=0) return -1;
        p+=done;
        n-=(size_t)done;
    }
    return 0;
}

static unsigned char data[32u<<20];
static struct asset { uint32_t offset, size; } assets[4096];

int main(void) {
    if (confine()) _exit(1);
    uint32_t ready=1, count=0, used=0;
    if (transfer(&ready,4,1) || transfer(&count,4,0) || count==0 || count>4096) _exit(2);
    for (uint32_t i=0;i<count;i++) {
        uint32_t size=0;
        if (transfer(&size,4,0) || !size || size>sizeof(data)-used ||
            transfer(data+used,size,0)) _exit(3);
        assets[i]=(struct asset){used,size};
        used+=size;
    }
    if (transfer(&count,4,1)) _exit(4);
    uint32_t slot;
    while (!transfer(&slot,4,0)) {
        if (slot>=count || transfer(data+assets[slot].offset,assets[slot].size,1)) _exit(5);
    }
    _exit(0);
}

#include <errno.h>
#include <signal.h>
#include <stddef.h>
#include <sys/proc.h>
#include <sys/sysctl.h>

// Rust libc does not expose Darwin's kinfo_proc. Use the target SDK layout.
int cublet_darwin_pid_gone(pid_t pid) {
    if (pid <= 0) {
        return 0;
    }
    int mib[] = { CTL_KERN, KERN_PROC, KERN_PROC_PID, pid };
    struct kinfo_proc info = {0};
    size_t size = sizeof(info);
    if (sysctl(mib, 4, &info, &size, NULL, 0) != 0) {
        return 0;
    }
    if (size == 0) {
        // A reaped PID should now report ESRCH. An empty enumeration alone
        // can miss a PID in transition, so don't exempt a live replacement.
        return kill(pid, 0) == -1 && errno == ESRCH;
    }
    return size == sizeof(info) && info.kp_proc.p_pid == pid
        && info.kp_proc.p_stat == SZOMB;
}

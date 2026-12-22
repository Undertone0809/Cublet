#include <errno.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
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

#include <dispatch/dispatch.h>
#include <stdatomic.h>
#include <libproc.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include <sys/proc_info.h>
#include <unistd.h>

static int inaccessible_or_gone(int error) {
    return error == EPERM || error == EACCES || error == ESRCH;
}

// Each bit identifies one independently guarded root on the selected volume.
// Multiple roots can match the same vnode, including nested preview targets.
struct open_roots {
    const char *const *paths;
    size_t lengths[64];
    uint32_t dev;
    size_t count;
    uint64_t all;
    _Atomic uint64_t found;
};

static int record_vnode(const struct vnode_info_path *node, struct open_roots *roots) {
    if (node->vip_vi.vi_stat.vst_dev != roots->dev) return 0;
    const char *path = node->vip_path;
    uint64_t mask = 0;
    for (size_t i = 0; i < roots->count; i++) {
        size_t len = roots->lengths[i];
        if (!strncmp(path, roots->paths[i], len) &&
            (len == 1 || path[len] == '\0' || path[len] == '/')) {
            mask |= UINT64_C(1) << i;
        }
    }
    return mask && (atomic_fetch_or(&roots->found, mask) | mask) == roots->all;
}

// XNU's PROC_PIDREGIONPATHINFO2 returns the next vnode-backed region,
// skipping anonymous memory in the kernel. Probe the executable mapping
// before using this optional flavor; older systems use the public iterator.
static int mapped_region_flavor(pid_t self) {
    enum { mapped_vnodes_only = 22 };
    struct proc_regionwithpathinfo probe;
    int size = proc_pidinfo(self, mapped_vnodes_only, 0, &probe, sizeof(probe));
    return size == sizeof(probe) && probe.prp_vip.vip_path[0]
        ? mapped_vnodes_only : PROC_PIDREGIONPATHINFO;
}

struct region_scan {
    const pid_t *pids;
    int count;
    pid_t self;
    int flavor;
    struct open_roots *roots;
    atomic_int next_pid;
    atomic_int result;
};

static void inspect_regions(void *context, size_t worker) {
    (void)worker;
    struct region_scan *scan = context;
    for (;;) {
        int i = atomic_fetch_add(&scan->next_pid, 1);
        if (i >= scan->count) return;
        pid_t pid = scan->pids[i];
        if (pid <= 0 || pid == scan->self) continue;
        // A file mapping survives close(2). Walk the process's regions even
        // when its descriptor list is empty.
        uint64_t addr = 0;
        for (;;) {
            if (atomic_load(&scan->result)) return;
            struct proc_regionwithpathinfo region;
            errno = 0;
            int size = proc_pidinfo(pid, addr ? scan->flavor : PROC_PIDREGIONPATHINFO,
                                    addr, &region, sizeof(region));
            if (size != sizeof(region)) {
                if (size <= 0 && (inaccessible_or_gone(errno) || errno == EINVAL ||
                                  errno == ENOENT || errno == EOPNOTSUPP)) break;
                atomic_store(&scan->result, -(errno ? errno : EIO));
                return;
            }
            if (region.prp_vip.vip_path[0] &&
                record_vnode(&region.prp_vip, scan->roots)) {
                atomic_store(&scan->result, 1);
                return;
            }
            uint64_t start = region.prp_prinfo.pri_address;
            uint64_t length = region.prp_prinfo.pri_size;
            if (length > UINT64_MAX - start || start + length <= addr) break;
            addr = start + length;
        }
    }
}

// Found bits remain positive evidence on failure. A negative errno means
// every unmatched root must be retained as inspection unavailable.
// Reuse the descriptor buffer across processes. Both lists can grow between
// calls, so retry a full buffer rather than accepting a truncated snapshot.
int cublet_darwin_open_paths(const char *const *paths, size_t n, uint32_t dev, uint64_t *found) {
    if (n == 0 || n > 64) return -EINVAL;
    struct open_roots roots = {
        .paths = paths, .count = n, .dev = dev, .all = UINT64_MAX >> (64 - n),
    };
    for (size_t i = 0; i < n; i++) {
        roots.lengths[i] = strlen(paths[i]);
        if (roots.lengths[i] >= MAXPATHLEN) return -ENAMETOOLONG;
    }
    const pid_t self = getpid();
    const int region_flavor = mapped_region_flavor(self);
    pid_t *pids = NULL;
    struct proc_fdinfo *fds = NULL;
    int capacity = 1024, fd_capacity = 256, count, result = 0;
    for (;;) {
        if (capacity > INT_MAX / (int)sizeof(*pids)) {
            result = -EOVERFLOW;
            goto done;
        }
        void *next = realloc(pids, capacity * sizeof(*pids));
        if (!next) {
            result = -ENOMEM;
            goto done;
        }
        pids = next;
        errno = 0;
        count = proc_listallpids(pids, capacity * sizeof(*pids));
        if (count <= 0) {
            result = -(errno ? errno : EIO);
            goto done;
        }
        if (count < capacity) break;
        capacity *= 2;
    }
    for (int i = 0; i < count; i++) {
        pid_t pid = pids[i];
        if (pid <= 0 || pid == self) continue;
        // A process can keep its working directory without an open descriptor.
        struct proc_vnodepathinfo vpi;
        errno = 0;
        int size = proc_pidinfo(pid, PROC_PIDVNODEPATHINFO, 0, &vpi, sizeof(vpi));
        if (size == sizeof(vpi)) {
            if (record_vnode(&vpi.pvi_cdir, &roots) ||
                (vpi.pvi_rdir.vip_path[0] && record_vnode(&vpi.pvi_rdir, &roots))) {
                result = 1;
                goto done;
            }
        } else if (size > 0 || !(inaccessible_or_gone(errno) || errno == ENOENT ||
                                 errno == EOPNOTSUPP)) {
            result = -(errno ? errno : EIO);
            goto done;
        }

        int bytes;
        for (;;) {
            if (!fds) {
                if (fd_capacity > INT_MAX / (int)sizeof(*fds)) {
                    result = -EOVERFLOW;
                    goto done;
                }
                fds = malloc(fd_capacity * sizeof(*fds));
                if (!fds) {
                    result = -ENOMEM;
                    goto done;
                }
            }
            errno = 0;
            bytes = proc_pidinfo(pid, PROC_PIDLISTFDS, 0, fds, fd_capacity * sizeof(*fds));
            if (bytes <= 0) {
                if (errno && !inaccessible_or_gone(errno)) {
                    result = -errno;
                    goto done;
                }
                break;
            }
            if (bytes % sizeof(*fds)) {
                result = -EIO;
                goto done;
            }
            if (bytes < fd_capacity * (int)sizeof(*fds)) break;
            free(fds);
            fds = NULL;
            fd_capacity *= 2;
        }
        for (int j = 0; j < bytes / (int)sizeof(*fds); j++) {
            if (fds[j].proc_fdtype != PROX_FDTYPE_VNODE) continue;
            struct vnode_fdinfowithpath info;
            errno = 0;
            size = proc_pidfdinfo(pid, fds[j].proc_fd, PROC_PIDFDVNODEPATHINFO,
                                  &info, sizeof(info));
            if (size != sizeof(info)) {
                // A descriptor can close or change type after enumeration.
                if (size <= 0 && (inaccessible_or_gone(errno) || errno == EBADF ||
                                  errno == ENOENT || errno == EOPNOTSUPP)) continue;
                result = -(errno ? errno : EIO);
                goto done;
            }
            if (record_vnode(&info.pvip, &roots)) {
                result = 1;
                goto done;
            }
        }
    }
    // Walk independent address spaces concurrently, after the cheaper FD
    // checks. dispatch_apply_f joins all workers before pids is released.
    struct region_scan scan = {
        .pids = pids, .count = count, .self = self, .flavor = region_flavor,
        .roots = &roots,
    };
    dispatch_apply_f(8, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0),
                     &scan, inspect_regions);
    result = atomic_load(&scan.result);
done:
    *found = atomic_load(&roots.found);
    free(fds);
    free(pids);
    return result;
}

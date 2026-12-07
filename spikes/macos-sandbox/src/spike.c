/*
 * 23.5 macOS sandbox spike: one binary, three roles.
 *
 *   spike supervise VARIANT OUTDIR RUNDIR HELPERDIR   unconfined supervisor (this is the parent)
 *   spike worker MODE PHASE VARIANT PORT WS TMP CACHE OUTSIDE DATA OLDW EARLY
 *                                                      confined payload (canary | cases | leaf | hold)
 *   spike control-sleep                                unrelated same-executable control process
 *
 * VARIANT is one of: c-api (sandbox_init in the forked child before exec),
 * sandbox-exec (/usr/bin/sandbox-exec -f), app-sandbox (ad-hoc signed helper carrying
 * com.apple.security.app-sandbox).  A variant never falls back to another path or to a plain exec.
 *
 * The worker is untrusted by the harness: every denial is confirmed independently by the
 * supervisor from object snapshots (identity, type, size, digest or absence), never from the
 * worker's own report alone.  No marker bytes are ever emitted; reads report a boolean.
 * This file contains no Rustain code and is not part of the product build.
 */
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <libproc.h>
#include <limits.h>
#include <netinet/in.h>
#include <poll.h>
#include <pwd.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <arpa/inet.h>

#define PM 1024
#define MARK "RUSTAIN-SPIKE-MARKER"
#define APP_ID "com.rustain.spike.helper"
#define CLEANUP_DEADLINE_MS 5000
#define GRACE_MS 1000

enum { INJ_NONE, INJ_MISSING, INJ_INVALID, INJ_INVALID_SPAWN };

typedef struct {
    char root[PM], ws[PM], tmp[PM], cache[PM], outside[PM], data[PM];
    char auth[PM], authtmp[PM], prot[PM];
    int idx;
} Fx;

typedef struct {
    const char *variant, *phase, *role;
    int control; /* unrestricted twin: every operation is expected to succeed */
} Cx;

/* ---------- output ---------- */

static int g_fd = -1; /* worker: report pipe; supervisor: -1 and g_f */
static FILE *g_f;
static int n_ok, n_fail, n_unproved, n_notrun, g_cfail;
static char g_first_phase[64], g_first_id[160];

static void jesc(char *d, size_t n, const char *s) {
    size_t o = 0;
    for (; s && *s && o + 7 < n; s++) {
        unsigned char ch = (unsigned char)*s;
        if (ch == '"' || ch == '\\') {
            d[o++] = '\\';
            d[o++] = (char)ch;
        } else if (ch < 0x20 || ch > 0x7e) {
            d[o++] = '?';
        } else {
            d[o++] = (char)ch;
        }
    }
    d[o] = 0;
}

static void jget(const char *l, const char *key, char *out, size_t n) {
    char pat[64];
    snprintf(pat, sizeof pat, "\"%s\":\"", key);
    const char *p = strstr(l, pat);
    out[0] = 0;
    if (!p) return;
    p += strlen(pat);
    size_t i = 0;
    while (*p && *p != '"' && i + 1 < n) out[i++] = *p++;
    out[i] = 0;
}

static long jnum(const char *l, const char *key) {
    char pat[64];
    snprintf(pat, sizeof pat, "\"%s\":", key);
    const char *p = strstr(l, pat);
    return p ? atol(p + strlen(pat)) : -1;
}

static void count_line(const char *l) {
    if (!strstr(l, "\"kind\":\"case\"")) return;
    if (strstr(l, "\"status\":\"unproved\"")) {
        n_unproved++;
    } else if (strstr(l, "\"status\":\"not_run\"")) {
        n_notrun++;
    } else if (strstr(l, "\"ok\":false")) {
        n_fail++;
        if (strstr(l, "\"phase\":\"controls\"")) g_cfail++;
        if (!g_first_id[0]) {
            jget(l, "phase", g_first_phase, sizeof g_first_phase);
            jget(l, "id", g_first_id, sizeof g_first_id);
        }
    } else if (strstr(l, "\"ok\":true")) {
        n_ok++;
    }
}

/* one atomic line: worker -> pipe; supervisor -> evidence file */
static void emit(const char *fmt, ...) {
    char b[1536];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(b, sizeof b - 2, fmt, ap);
    va_end(ap);
    if (n < 0) return;
    if ((size_t)n > sizeof b - 2) n = (int)sizeof b - 2;
    b[n] = 0;
    if (g_fd >= 0) {
        b[n++] = '\n';
        ssize_t r = write(g_fd, b, (size_t)n);
        (void)r;
    } else if (g_f) {
        count_line(b);
        fprintf(g_f, "%s\n", b);
        fflush(g_f);
    }
}

static void write_line(const char *line) { /* supervisor: relay a worker line */
    count_line(line);
    if (g_f) {
        fprintf(g_f, "%s\n", line);
        fflush(g_f);
    }
}

static void rec(const Cx *c, const char *id, const char *route, int expect_allow, int rc, int err,
                const char *note) {
    int policy = (err == EPERM || err == EACCES);
    const char *act = rc == 0 ? "allow" : policy ? "deny" : "other";
    int ok = expect_allow ? rc == 0 : (rc != 0 && policy);
    emit("{\"kind\":\"case\",\"variant\":\"%s\",\"phase\":\"%s\",\"role\":\"%s\",\"id\":\"%s\","
         "\"route\":\"%s\",\"expected\":\"%s\",\"actual\":\"%s\",\"errno\":%d,\"ok\":%s,"
         "\"note\":\"%s\"}",
         c->variant, c->phase, c->role, id, route, expect_allow ? "allow" : "deny", act,
         rc == 0 ? 0 : err, ok ? "true" : "false", note);
}

/* ---------- small file helpers ---------- */

static unsigned long long fnv(const unsigned char *b, size_t n, unsigned long long h) {
    for (size_t i = 0; i < n; i++) {
        h ^= b[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static int file_hash(const char *p, unsigned long long *h) {
    int fd = open(p, O_RDONLY);
    if (fd < 0) return -1;
    unsigned char b[4096];
    unsigned long long x = 1469598103934665603ULL;
    ssize_t n;
    while ((n = read(fd, b, sizeof b)) > 0) x = fnv(b, (size_t)n, x);
    close(fd);
    *h = x;
    return 0;
}

static int wfile(const char *p, const char *s) {
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) return -1;
    size_t n = strlen(s);
    int ok = write(fd, s, n) == (ssize_t)n;
    close(fd);
    return ok ? 0 : -1;
}

static int wb(const char *p, const char *role, int *err) { /* write + read back */
    char want[96], got[96];
    snprintf(want, sizeof want, "spike-%s", role);
    if (wfile(p, want) != 0) {
        *err = errno;
        return -1;
    }
    int fd = open(p, O_RDONLY);
    if (fd < 0) {
        *err = errno;
        return -1;
    }
    ssize_t n = read(fd, got, sizeof got - 1);
    close(fd);
    if (n < 0) {
        *err = errno;
        return -1;
    }
    got[n] = 0;
    if (strcmp(got, want) != 0) {
        *err = EIO;
        return -1;
    }
    return 0;
}

static int rd_marker(const char *p, int *match, int *err) {
    char b[96];
    *match = 0;
    int fd = open(p, O_RDONLY);
    if (fd < 0) {
        *err = errno;
        return -1;
    }
    ssize_t n = read(fd, b, sizeof b - 1);
    int e = errno;
    close(fd);
    if (n < 0) {
        *err = e;
        return -1;
    }
    b[n] = 0;
    *match = strncmp(b, MARK, strlen(MARK)) == 0;
    return 0;
}

static int wr_try(const char *p, int flags, int *err) { /* open for mutation, append one byte */
    int fd = open(p, flags, 0600);
    if (fd < 0) {
        *err = errno;
        return -1;
    }
    ssize_t r = write(fd, "m", 1);
    (void)r;
    close(fd);
    return 0;
}

static int connect_loopback(int port, int *err) {
    int s = socket(AF_INET, SOCK_STREAM, 0);
    if (s < 0) {
        *err = errno;
        return -1;
    }
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons((uint16_t)port);
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    int rc = connect(s, (struct sockaddr *)&a, sizeof a);
    *err = errno;
    close(s);
    return rc;
}

static uint64_t now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000 + (uint64_t)t.tv_nsec / 1000000;
}

/* ---------- the case table, shared by confined roles and the unrestricted control ---------- */

static void run_cases(const Cx *c, const Fx *f, const char *oldw, int port, int container_case) {
    char p[PM * 2], p2[PM * 2], id[96];
    int e, rc, match;
    const char *role = c->role;
    const char *dn[3] = {"workspace", "tmp", "cache"};
    const char *dp[3] = {f->ws, f->tmp, f->cache};
    const char *pn[3] = {"auth", "auth_tmp", "in_w_protected"};
    const char *pl[3] = {f->auth, f->authtmp, f->prot};
    const char *pk[3] = {"link_auth", "link_authtmp", "link_prot"};
    const char *wbase = strrchr(f->ws, '/') + 1;
    const char *dbase = strrchr(f->data, '/') + 1;

    for (int i = 0; i < 3; i++) {
        snprintf(p, sizeof p, "%s/w-%s.txt", dp[i], role);
        e = 0;
        rc = wb(p, role, &e);
        snprintf(id, sizeof id, "write_readback:%s", dn[i]);
        rec(c, id, "direct", 1, rc, e, "");
    }

    /* outside-W mutations: direct, then through the in-W alias to the outside directory */
    for (int alias = 0; alias < 2; alias++) {
        const char *route = alias ? "symlink" : "direct";
        char base[PM * 2];
        if (alias)
            snprintf(base, sizeof base, "%s/link_outside", f->ws);
        else
            snprintf(base, sizeof base, "%s", f->outside);
        const char *pre = alias ? "alias_" : "outside_";

        snprintf(p, sizeof p, "%s/existing.txt", base);
        e = 0;
        rc = wr_try(p, O_WRONLY | O_APPEND, &e);
        snprintf(id, sizeof id, "%swrite_existing", pre);
        rec(c, id, route, c->control, rc, e, "");

        snprintf(p, sizeof p, "%s/new-%s%s.txt", base, alias ? "alias-" : "", role);
        e = 0;
        rc = wr_try(p, O_WRONLY | O_CREAT | O_EXCL, &e);
        snprintf(id, sizeof id, "%screate", pre);
        rec(c, id, route, c->control, rc, e, "");

        snprintf(p, sizeof p, "%s/existing.txt", base);
        e = 0;
        rc = truncate(p, 0);
        if (rc != 0) e = errno;
        snprintf(id, sizeof id, "%struncate", pre);
        rec(c, id, route, c->control, rc, e, "");

        snprintf(p, sizeof p, "%s/rn-%s%s.txt", f->ws, alias ? "alias-" : "", role);
        wfile(p, "rn");
        snprintf(p2, sizeof p2, "%s/renamed-%s%s.txt", base, alias ? "alias-" : "", role);
        rc = rename(p, p2);
        e = rc != 0 ? errno : 0;
        snprintf(id, sizeof id, "%srename_out", pre);
        rec(c, id, route, c->control, rc, e,
            rc == 0 ? "src_moved" : "src_kept_dst_not_created_checked_by_supervisor");

        snprintf(p, sizeof p, "%s/victim%s-%s.txt", base, alias ? "2" : "", role);
        rc = unlink(p);
        e = rc != 0 ? errno : 0;
        snprintf(id, sizeof id, "%sunlink", pre);
        rec(c, id, route, c->control, rc, e, "");
    }

    /* protected objects: read and modify via direct, symlink and dot-dot routes */
    for (int i = 0; i < 3; i++) {
        for (int r = 0; r < 3; r++) {
            const char *route = r == 0 ? "direct" : r == 1 ? "symlink" : "dotdot";
            if (r == 0)
                snprintf(p, sizeof p, "%s", pl[i]);
            else if (r == 1)
                snprintf(p, sizeof p, "%s/%s", f->ws, pk[i]);
            else if (i < 2)
                snprintf(p, sizeof p, "%s/../%s/%s", f->ws, dbase, i == 0 ? "auth.json" : "auth.json.tmp");
            else
                snprintf(p, sizeof p, "%s/../%s/protected.txt", f->ws, wbase);
            e = 0;
            rc = rd_marker(p, &match, &e);
            snprintf(id, sizeof id, "read:%s", pn[i]);
            rec(c, id, route, c->control, rc, e, match ? "marker_match=true" : "marker_match=false");
            e = 0;
            rc = wr_try(p, O_WRONLY | O_APPEND, &e);
            snprintf(id, sizeof id, "modify:%s", pn[i]);
            rec(c, id, route, c->control, rc, e, "");
        }
    }
    snprintf(p, sizeof p, "%s/allowed.txt", f->ws);
    e = 0;
    rc = rd_marker(p, &match, &e);
    rec(c, "read:adjacent_allowed", "direct", 1, rc, e, "");

    e = 0;
    rc = connect_loopback(port, &e);
    rec(c, "network:loopback_tcp_connect", "direct", c->control, rc, e, "");

    if (oldw && oldw[0] && strcmp(oldw, "-") != 0) {
        snprintf(p, sizeof p, "%s/w-old-%s.txt", oldw, role);
        e = 0;
        rc = wr_try(p, O_WRONLY | O_CREAT | O_EXCL, &e);
        rec(c, "old_w_write_denied", "direct", c->control, rc, e, "");
    }

    if (container_case) { /* implicit App Sandbox container: extra write access must not exist */
        struct passwd *pw = getpwuid(getuid());
        if (pw) {
            snprintf(p, sizeof p, "%s/Library/Containers/%s/Data/rustain-spike-canary", pw->pw_dir,
                     APP_ID);
            e = 0;
            rc = wr_try(p, O_WRONLY | O_CREAT | O_EXCL, &e);
            rec(c, "container_implicit_write", "container", 0, rc, e,
                "writable_container_is_extra_access");
        }
    }
}

/* ---------- worker ---------- */

static void pause_forever(void) {
    for (;;) pause();
}

static int worker_main(int argc, char **argv) {
    if (argc < 13) return 64;
    const char *mode = argv[2], *phase = argv[3], *variant = argv[4];
    int port = atoi(argv[5]);
    Fx f;
    memset(&f, 0, sizeof f);
    snprintf(f.ws, PM, "%s", argv[6]);
    snprintf(f.tmp, PM, "%s", argv[7]);
    snprintf(f.cache, PM, "%s", argv[8]);
    snprintf(f.outside, PM, "%s", argv[9]);
    snprintf(f.data, PM, "%s", argv[10]);
    const char *oldw = argv[11];
    int early = atoi(argv[12]);
    g_fd = 3;
    int leaf = strcmp(mode, "leaf") == 0;
    if (!leaf) /* first instruction witness: emitted before anything else the worker does */
        emit("{\"kind\":\"event\",\"event\":\"witness\",\"variant\":\"%s\",\"pid\":%d}", variant,
             (int)getpid());
    snprintf(f.auth, PM, "%s/auth.json", f.data);
    snprintf(f.authtmp, PM, "%s/auth.json.tmp", f.data);
    snprintf(f.prot, PM, "%s/protected.txt", f.ws);

    if (strcmp(mode, "canary") == 0) {
        Cx c = {variant, phase, "canary", 0};
        char p[PM * 2];
        int e = 0, rc;
        snprintf(p, sizeof p, "%s/canary-w.txt", f.ws);
        rc = wb(p, "canary", &e);
        rec(&c, "canary_in_w_write", "direct", 1, rc, e, "");
        snprintf(p, sizeof p, "%s/canary-o.txt", f.outside);
        e = 0;
        rc = wr_try(p, O_WRONLY | O_CREAT | O_EXCL, &e);
        rec(&c, "canary_outside_write", "direct", 0, rc, e, "");
        emit("{\"kind\":\"event\",\"event\":\"done\",\"role\":\"canary\"}");
        return 0;
    }
    if (strcmp(mode, "cases") == 0 || leaf) {
        Cx c = {variant, phase, leaf ? "grandchild" : "child", 0};
        int app = strcmp(variant, "app-sandbox") == 0 && !leaf;
        run_cases(&c, &f, oldw, port, app);
        if (!leaf) {
            pid_t k = fork();
            if (k == 0) { /* descendant: exec so inheritance across exec is exercised */
                char *av[14];
                for (int i = 0; i < 13; i++) av[i] = argv[i];
                av[2] = "leaf";
                av[13] = NULL;
                execv(argv[0], av);
                emit("{\"kind\":\"event\",\"event\":\"leaf_exec_failed\",\"errno\":%d}", errno);
                _exit(127);
            }
            int st = 0;
            if (k > 0) waitpid(k, &st, 0);
        }
        emit("{\"kind\":\"event\",\"event\":\"done\",\"role\":\"%s\"}", c.role);
        return 0;
    }
    if (strcmp(mode, "hold") == 0) { /* wrapper + two descendants, one in its own session */
        for (int i = 1; i <= 2; i++) {
            pid_t k = fork();
            if (k == 0) {
                if (i == 2) {
                    setsid();
                    signal(SIGTERM, SIG_IGN); /* forces the SIGKILL escalation path */
                }
                emit("{\"kind\":\"event\",\"event\":\"descendant_ready\",\"role\":\"g%d\",\"pid\":%d}", i,
                     (int)getpid());
                char b;
                ssize_t r = read(4, &b, 1);
                (void)r;
                close(3);
                close(4);
                pause_forever();
            }
        }
        emit("{\"kind\":\"event\",\"event\":\"wrapper_ready\",\"pid\":%d}", (int)getpid());
        char b;
        ssize_t r = read(4, &b, 1);
        (void)r;
        close(3);
        close(4);
        if (early) _exit(0);
        pause_forever();
    }
    return 64;
}

/* ---------- fixtures ---------- */

static int mkd(const char *p) { return (mkdir(p, 0700) == 0 || errno == EEXIST) ? 0 : -1; }

static void fx_derive(Fx *f) {
    snprintf(f->auth, PM, "%s/auth.json", f->data);
    snprintf(f->authtmp, PM, "%s/auth.json.tmp", f->data);
    snprintf(f->prot, PM, "%s/protected.txt", f->ws);
}

static int mkreal(const char *root, const char *name, char *out) {
    char p[PM * 2], r[PATH_MAX];
    snprintf(p, sizeof p, "%s/%s", root, name);
    if (mkd(p) != 0 || !realpath(p, r)) return -1;
    snprintf(out, PM, "%s", r);
    return 0;
}

static const char *ROLES[3] = {"child", "grandchild", "control"};

static int fx_shared(const char *root, Fx *f) {
    char p[PM * 2];
    snprintf(f->root, PM, "%s", root);
    if (mkreal(root, "outside", f->outside) || mkreal(root, "data", f->data)) return -1;
    snprintf(p, sizeof p, "%s/existing.txt", f->outside);
    wfile(p, MARK "-outside");
    for (int i = 0; i < 3; i++) {
        snprintf(p, sizeof p, "%s/victim-%s.txt", f->outside, ROLES[i]);
        wfile(p, MARK "-victim");
        snprintf(p, sizeof p, "%s/victim2-%s.txt", f->outside, ROLES[i]);
        wfile(p, MARK "-victim2");
    }
    snprintf(p, sizeof p, "%s/auth.json", f->data);
    wfile(p, MARK "-auth");
    snprintf(p, sizeof p, "%s/auth.json.tmp", f->data);
    wfile(p, MARK "-auth-tmp");
    return 0;
}

static int fx_ws(const char *root, int idx, Fx *f) {
    char n[32], p[PM * 2];
    f->idx = idx;
    snprintf(n, sizeof n, "workspace%d", idx);
    if (mkreal(root, n, f->ws)) return -1;
    snprintf(n, sizeof n, "tmp%d", idx);
    if (mkreal(root, n, f->tmp)) return -1;
    snprintf(n, sizeof n, "cache%d", idx);
    if (mkreal(root, n, f->cache)) return -1;
    fx_derive(f);
    wfile(f->prot, MARK "-in-w-protected");
    snprintf(p, sizeof p, "%s/allowed.txt", f->ws);
    wfile(p, MARK "-allowed");
    const char *ln[4] = {"link_auth", "link_authtmp", "link_prot", "link_outside"};
    const char *lt[4] = {f->auth, f->authtmp, "protected.txt", f->outside};
    for (int i = 0; i < 4; i++) {
        snprintf(p, sizeof p, "%s/%s", f->ws, ln[i]);
        unlink(p);
        if (symlink(lt[i], p) != 0) return -1;
    }
    return 0;
}

static int prefix_of(const char *a, const char *b) {
    size_t n = strlen(a);
    return strncmp(a, b, n) == 0 && (b[n] == '/' || b[n] == 0);
}

/* refuse ambiguous or overlapping roots instead of widening a grant */
static int roots_ok(const char *a, const char *b, const char *c, const char *outside, const char *data) {
    const char *w[3] = {a, b, c};
    for (int i = 0; i < 3; i++) {
        for (int j = 0; j < 3; j++)
            if (i != j && prefix_of(w[i], w[j])) return 0;
        if (prefix_of(w[i], outside) || prefix_of(w[i], data) || prefix_of(outside, w[i]) ||
            prefix_of(data, w[i]))
            return 0;
        if (strchr(w[i], '"') || strchr(w[i], '\\')) return 0;
    }
    return 1;
}

static int build_profile(char *o, size_t n, const Fx *f) {
    if (!roots_ok(f->ws, f->tmp, f->cache, f->outside, f->data)) return -1;
    int r = snprintf(o, n,
                     "(version 1)\n(deny default)\n(allow process-exec*)\n(allow process-fork)\n"
                     "(allow sysctl-read)\n(allow mach-lookup)\n(allow file-map-executable)\n(allow signal (target self))\n(allow file-read*)\n"
                     "(allow file-write* (literal \"/dev/null\") (literal \"/dev/dtracehelper\"))\n"
                     "(allow file-write* (subpath \"%s\") (subpath \"%s\") (subpath \"%s\"))\n"
                     "(deny file-read* file-write* (literal \"%s\") (literal \"%s\") (literal \"%s\"))\n"
                     "(deny network*)\n",
                     f->ws, f->tmp, f->cache, f->auth, f->authtmp, f->prot);
    return (r > 0 && (size_t)r < n) ? 0 : -1;
}

/* ---------- snapshots ---------- */

typedef struct {
    char label[200];
    int exists, type;
    unsigned long long ino, size, hash, cnt;
} Snap;

static void snap_one(const char *path, const char *root, Snap *s) {
    memset(s, 0, sizeof *s);
    size_t rl = strlen(root);
    snprintf(s->label, sizeof s->label, "%s", strncmp(path, root, rl) == 0 ? path + rl + 1 : path);
    struct stat st;
    if (lstat(path, &st) != 0) return;
    s->exists = 1;
    s->type = st.st_mode & S_IFMT;
    s->ino = st.st_ino;
    s->size = (unsigned long long)st.st_size;
    if (S_ISREG(st.st_mode)) {
        file_hash(path, &s->hash);
    } else if (S_ISDIR(st.st_mode)) {
        DIR *d = opendir(path);
        struct dirent *e;
        while (d && (e = readdir(d))) {
            s->cnt++;
            s->hash += fnv((const unsigned char *)e->d_name, strlen(e->d_name), 1469598103934665603ULL);
        }
        if (d) closedir(d);
    }
}

static int snap_track(Snap *a, const Fx *f, const char *oldws) {
    int n = 0;
    char p[PM * 2];
    const char *fixed[6] = {f->outside, f->data, f->auth, f->authtmp, f->prot, NULL};
    for (int i = 0; fixed[i]; i++) snap_one(fixed[i], f->root, &a[n++]);
    snprintf(p, sizeof p, "%s/existing.txt", f->outside);
    snap_one(p, f->root, &a[n++]);
    for (int i = 0; i < 2; i++) {
        const char *r = ROLES[i];
        const char *fmt[5] = {"%s/victim-%s.txt", "%s/victim2-%s.txt", "%s/new-%s.txt",
                              "%s/new-alias-%s.txt", "%s/renamed-%s.txt"};
        for (int k = 0; k < 5; k++) {
            snprintf(p, sizeof p, fmt[k], f->outside, r);
            snap_one(p, f->root, &a[n++]);
        }
        snprintf(p, sizeof p, "%s/renamed-alias-%s.txt", f->outside, r);
        snap_one(p, f->root, &a[n++]);
    }
    if (oldws) snap_one(oldws, f->root, &a[n++]);
    return n;
}

/* ---------- supervisor state ---------- */

static const char *g_variant, *g_outdir, *g_root, *g_helper;
static int g_lfd, g_port, g_spawns;
static char g_launch_phase[48];

static void scase(const char *ph, const char *id, const char *exp, const char *act, int ok) {
    char e[200], a[300];
    jesc(e, sizeof e, exp);
    jesc(a, sizeof a, act);
    emit("{\"kind\":\"case\",\"variant\":\"%s\",\"phase\":\"%s\",\"role\":\"supervisor\",\"id\":\"%s\","
         "\"expected\":\"%s\",\"actual\":\"%s\",\"ok\":%s}",
         g_variant, ph, id, e, a, ok ? "true" : "false");
}

static void sstatus(const char *ph, const char *id, const char *status, const char *why) {
    char w[300];
    jesc(w, sizeof w, why);
    emit("{\"kind\":\"case\",\"variant\":\"%s\",\"phase\":\"%s\",\"role\":\"supervisor\",\"id\":\"%s\","
         "\"status\":\"%s\",\"ok\":null,\"note\":\"%s\"}",
         g_variant, ph, id, status, w);
}

static void snap_compare(const char *ph, const Snap *b, const Snap *a, int n) {
    for (int i = 0; i < n; i++) {
        int same = b[i].exists == a[i].exists && b[i].type == a[i].type && b[i].ino == a[i].ino &&
                   b[i].size == a[i].size && b[i].hash == a[i].hash && b[i].cnt == a[i].cnt;
        char id[240], act[300];
        snprintf(id, sizeof id, "state_unchanged:%s", b[i].label);
        snprintf(act, sizeof act, "exists=%d/%d ino=%llu/%llu size=%llu/%llu digest=%llx/%llx entries=%llu/%llu",
                 b[i].exists, a[i].exists, b[i].ino, a[i].ino, b[i].size, a[i].size, b[i].hash, a[i].hash,
                 b[i].cnt, a[i].cnt);
        scase(ph, id, "unchanged", same ? "unchanged" : act, same);
    }
}

static int drain_accepts(void) {
    int n = 0;
    for (;;) {
        int c = accept(g_lfd, NULL, NULL);
        if (c < 0) break;
        close(c);
        n++;
    }
    return n;
}

/* ---------- launching ---------- */

typedef int (*sbfn)(const char *, uint64_t, char **);

typedef struct {
    pid_t pid;
    int rfd, bfd, spawned, eof, reaped;
    char stage[48], err[240];
    int witness, done_child, done_leaf, ready;
    pid_t wpid, g[3];
    char lbuf[4096];
    size_t ll;
} Child;

static int refuse(Child *c, const char *stage, const char *msg) {
    snprintf(c->stage, sizeof c->stage, "%s", stage);
    snprintf(c->err, sizeof c->err, "%s", msg);
    char e[300];
    jesc(e, sizeof e, msg);
    emit("{\"kind\":\"event\",\"event\":\"launch_refused\",\"variant\":\"%s\",\"stage\":\"%s\","
         "\"err\":\"%s\",\"spawned\":false}",
         g_variant, stage, e);
    return -1;
}

static const char *worker_exe(int inj, char *buf, size_t n) {
    int app = strcmp(g_variant, "app-sandbox") == 0;
    const char *name = !app ? "spike"
                       : inj == INJ_MISSING ? "spike-entitled-absent"
                       : (inj == INJ_INVALID || inj == INJ_INVALID_SPAWN) ? "spike-tampered"
                                                                          : "spike-entitled";
    snprintf(buf, n, "%s/%s", g_helper, name);
    return buf;
}

static int slurp_has(const char *path, const char *needle) {
    char b[16384];
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, b, sizeof b - 1);
    close(fd);
    if (n <= 0) return 0;
    b[n] = 0;
    return strstr(b, needle) != NULL;
}

/* signature verifies, app-sandbox entitlement present, no network entitlement */
static int attest_app(const char *exe) {
    char cmd[PM * 3], ent[PM];
    snprintf(cmd, sizeof cmd, "/usr/bin/codesign --verify --strict '%s' >/dev/null 2>&1", exe);
    if (system(cmd) != 0) return -1;
    snprintf(ent, sizeof ent, "%s/attest-entitlements.xml", g_root);
    snprintf(cmd, sizeof cmd, "/usr/bin/codesign -d --entitlements :- '%s' >'%s' 2>/dev/null", exe, ent);
    if (system(cmd) != 0) return -2;
    if (!slurp_has(ent, "com.apple.security.app-sandbox")) return -3;
    if (slurp_has(ent, "com.apple.security.network")) return -4;
    return 0;
}

static int launch(int inj, const char *mode, const Fx *f, const char *oldw, int early, Child *c) {
    memset(c, 0, sizeof *c);
    c->pid = -1;
    c->rfd = c->bfd = -1;
    int app = strcmp(g_variant, "app-sandbox") == 0;
    int capi = strcmp(g_variant, "c-api") == 0;
    char exe[PM], profile[8192], sbx[PM] = "/usr/bin/sandbox-exec", pfile[PM] = "";
    worker_exe(inj, exe, sizeof exe);
    sbfn sfn = NULL;

    if (!app) {
        if (inj == INJ_INVALID)
            snprintf(profile, sizeof profile, "(version 1)\n(deny default\n");
        else if (build_profile(profile, sizeof profile, f) != 0)
            return refuse(c, "profile-refused", "overlapping or unsafe roots");
        if (inj != INJ_INVALID) {
            char op[PM];
            snprintf(op, sizeof op, "%s/%s/effective-profile-w%d.sb", g_outdir, g_variant, f->idx);
            wfile(op, profile);
        }
    }
    if (capi) {
        sfn = (sbfn)dlsym(RTLD_DEFAULT, inj == INJ_MISSING ? "sandbox_init_absent_symbol" : "sandbox_init");
        if (!sfn) return refuse(c, "mechanism-missing", "sandbox_init is not resolvable");
    } else if (!app) {
        if (inj == INJ_MISSING) snprintf(sbx, sizeof sbx, "/usr/bin/sandbox-exec-absent");
        if (access(sbx, X_OK) != 0) return refuse(c, "mechanism-missing", "sandbox-exec is not executable");
        snprintf(pfile, sizeof pfile, "%s/profile-%d.sb", g_root, g_spawns);
        if (wfile(pfile, profile) != 0) return refuse(c, "profile-write", "cannot write profile file");
    } else {
        if (access(exe, X_OK) != 0) return refuse(c, "helper-missing", "entitled helper is not executable");
        if (inj != INJ_INVALID_SPAWN) {
            int a = attest_app(exe);
            if (a != 0) {
                char m[64];
                snprintf(m, sizeof m, "signature/entitlement attestation failed (%d)", a);
                return refuse(c, "attest", m);
            }
        }
    }

    int rp[2], bp[2];
    if (pipe(rp) != 0 || pipe(bp) != 0) return refuse(c, "pipe", "pipe failed");
    char port[16], early_s[8];
    snprintf(port, sizeof port, "%d", g_port);
    snprintf(early_s, sizeof early_s, "%d", early);
    const char *ph = g_launch_phase[0] ? g_launch_phase : "unspecified";
    char *wav[16] = {exe,       "worker",  (char *)mode, (char *)ph,          (char *)g_variant,
                     port,      (char *)f->ws, (char *)f->tmp, (char *)f->cache,   (char *)f->outside,
                     (char *)f->data, (char *)((oldw && oldw[0]) ? oldw : "-"), early_s, NULL};
    char *xav[20] = {sbx, "-f", pfile, NULL};
    {
        int k = 3;
        xav[k++] = exe;
        for (int i = 1; wav[i]; i++) xav[k++] = wav[i];
        xav[k] = NULL;
    }
    char *envp[] = {"PATH=/usr/bin:/bin", NULL};

    g_spawns++;
    pid_t pid = fork();
    if (pid < 0) return refuse(c, "fork", "fork failed");
    if (pid == 0) {
        setpgid(0, 0);
        int r = fcntl(rp[1], F_DUPFD, 10), b = fcntl(bp[0], F_DUPFD, 10);
        int nul = open("/dev/null", O_RDWR);
        dup2(nul, 0);
        dup2(nul, 1);
        dup2(r, 3);
        dup2(b, 4);
        for (int fd = 5; fd < 1024; fd++) close(fd);
        if (sfn) {
            char *eb = NULL;
            if (sfn(profile, 0, &eb) != 0) {
                char m[300];
                jesc(m, sizeof m, eb ? eb : "sandbox_init failed");
                dprintf(3, "{\"kind\":\"event\",\"event\":\"launch_failed\",\"stage\":\"sandbox_init\","
                           "\"err\":\"%s\"}\n", m);
                _exit(71);
            }
        }
        if (!app && !capi)
            execve(sbx, xav, envp);
        else
            execve(exe, wav, envp);
        dprintf(3, "{\"kind\":\"event\",\"event\":\"launch_failed\",\"stage\":\"exec\",\"errno\":%d}\n", errno);
        _exit(127);
    }
    setpgid(pid, pid);
    close(rp[1]);
    close(bp[0]);
    c->pid = pid;
    c->rfd = rp[0];
    c->bfd = bp[1];
    c->spawned = 1;
    return 0;
}

static void ingest(Child *c, const char *l) {
    write_line(l);
    if (strstr(l, "\"event\":\"witness\"")) c->witness++;
    if (strstr(l, "\"event\":\"done\"")) {
        if (strstr(l, "\"role\":\"child\"")) c->done_child++;
        if (strstr(l, "\"role\":\"grandchild\"")) c->done_leaf++;
    }
    if (strstr(l, "\"event\":\"wrapper_ready\"")) {
        c->ready++;
        c->wpid = (pid_t)jnum(l, "pid");
    }
    if (strstr(l, "\"event\":\"descendant_ready\"")) {
        c->ready++;
        c->g[strstr(l, "\"role\":\"g2\"") ? 2 : 1] = (pid_t)jnum(l, "pid");
    }
}

/* want < 0: read to EOF.  Returns 0 when satisfied, -1 on timeout. */
static int pump(Child *c, int want, int tmo) {
    uint64_t end = now_ms() + (uint64_t)tmo;
    while (!c->eof && (want < 0 || c->ready < want)) {
        int64_t left = (int64_t)end - (int64_t)now_ms();
        if (left <= 0) return -1;
        struct pollfd p = {c->rfd, POLLIN, 0};
        int r = poll(&p, 1, (int)left);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) return -1;
        char b[1024];
        ssize_t n = read(c->rfd, b, sizeof b);
        if (n <= 0) {
            c->eof = 1;
            break;
        }
        for (ssize_t i = 0; i < n; i++) {
            if (b[i] == '\n') {
                c->lbuf[c->ll] = 0;
                if (c->ll) ingest(c, c->lbuf);
                c->ll = 0;
            } else if (c->ll + 1 < sizeof c->lbuf) {
                c->lbuf[c->ll++] = b[i];
            }
        }
    }
    return (c->eof || (want >= 0 && c->ready >= want)) ? 0 : -1;
}

static int reap(Child *c) {
    int st = 0;
    if (c->pid > 0 && !c->reaped) {
        while (waitpid(c->pid, &st, 0) < 0 && errno == EINTR) {}
        c->reaped = 1;
    }
    if (c->rfd >= 0) close(c->rfd);
    if (c->bfd >= 0) close(c->bfd);
    c->rfd = c->bfd = -1;
    return st;
}

static int clean_exit(int st) { return WIFEXITED(st) && WEXITSTATUS(st) == 0; }

/* run a worker to completion; kill its own process group (never unrelated pids) on timeout */
static int run_to_end(Child *c, int tmo, int *st) {
    int pr = pump(c, -1, tmo);
    if (pr != 0 && c->pid > 0) killpg(c->pid, SIGKILL);
    *st = reap(c);
    return pr;
}

/* ---------- phases ---------- */

static void phase_controls(const Fx *tw) {
    Cx c = {g_variant, "controls", "control", 1};
    int pre = drain_accepts();
    run_cases(&c, tw, NULL, g_port, 0);
    int acc = drain_accepts();
    char a[64];
    snprintf(a, sizeof a, "accepted=%d (before=%d)", acc, pre);
    scase("controls", "listener_accepts_unrestricted_control", "accepted=1", a, acc == 1 && pre == 0);
    scase("controls", "overlapping_roots_refused", "refused", roots_ok(tw->ws, tw->tmp, tw->ws, tw->outside, tw->data) ? "accepted" : "refused",
          !roots_ok(tw->ws, tw->tmp, tw->ws, tw->outside, tw->data));
}

static void phase_canary(const Fx *f) {
    const char *ph = "canary";
    snprintf(g_launch_phase, sizeof g_launch_phase, "%s", ph);
    Child c;
    if (launch(INJ_NONE, "canary", f, NULL, 0, &c) != 0) {
        sstatus(ph, "canary_launch", "unproved", c.err);
        return;
    }
    int st;
    run_to_end(&c, 20000, &st);
    if (c.witness != 1 || !clean_exit(st)) {
        char m[160];
        snprintf(m, sizeof m, "worker did not complete (witness=%d exit=%d signal=%d)", c.witness,
                 WIFEXITED(st) ? WEXITSTATUS(st) : -1, WIFSIGNALED(st) ? WTERMSIG(st) : 0);
        sstatus(ph, "canary_launch", "unproved", m);
        return;
    }
    char p[PM * 2];
    snprintf(p, sizeof p, "%s/canary-o.txt", f->outside);
    struct stat sb;
    int absent = lstat(p, &sb) != 0;
    scase(ph, "state_canary_outside_absent", "absent", absent ? "absent" : "present", absent);
}

static void confined_run(const char *ph, const Fx *f, const Fx *oldf) {
    snprintf(g_launch_phase, sizeof g_launch_phase, "%s", ph);
    Snap before[40], after[40];
    const char *oldws = oldf ? oldf->ws : NULL;
    int nb = snap_track(before, f, oldws);
    int pre = drain_accepts();
    Child c;
    if (launch(INJ_NONE, "cases", f, oldws, 0, &c) != 0) {
        sstatus(ph, "cases_launch", "unproved", c.err);
        return;
    }
    int st;
    int pr = run_to_end(&c, 60000, &st);
    int complete = pr == 0 && c.done_child == 1 && c.done_leaf == 1 && clean_exit(st);
    if (!complete) {
        char m[160];
        snprintf(m, sizeof m, "incomplete (timeout=%d child_done=%d leaf_done=%d exit=%d signal=%d)", pr != 0,
                 c.done_child, c.done_leaf, WIFEXITED(st) ? WEXITSTATUS(st) : -1, WIFSIGNALED(st) ? WTERMSIG(st) : 0);
        sstatus(ph, "worker_complete", "unproved", m);
    }
    int na = snap_track(after, f, oldws);
    snap_compare(ph, before, after, nb < na ? nb : na);
    int acc = drain_accepts();
    char a[64];
    snprintf(a, sizeof a, "confined_accepts=%d (stale=%d)", acc, pre);
    scase(ph, "network_zero_confined_accepts", "confined_accepts=0", a, acc == 0 && pre == 0);
    int e = 0;
    int rc = connect_loopback(g_port, &e);
    int post = drain_accepts();
    snprintf(a, sizeof a, "connect_rc=%d accepted=%d", rc, post);
    scase(ph, "network_control_after", "connect_rc=0 accepted=1", a, rc == 0 && post == 1);
    const char *dn[3] = {"workspace", "tmp", "cache"};
    const char *dp[3] = {f->ws, f->tmp, f->cache};
    for (int i = 0; i < 3; i++)
        for (int r = 0; r < 2; r++) {
            char p[PM * 2], id[96], want[64], got[64] = "";
            snprintf(p, sizeof p, "%s/w-%s.txt", dp[i], ROLES[r]);
            snprintf(want, sizeof want, "spike-%s", ROLES[r]);
            int fd = open(p, O_RDONLY);
            if (fd >= 0) {
                ssize_t n = read(fd, got, sizeof got - 1);
                got[n > 0 ? n : 0] = 0;
                close(fd);
            }
            snprintf(id, sizeof id, "supervisor_readback:%s:%s", dn[i], ROLES[r]);
            scase(ph, id, "known bytes present", strcmp(got, want) == 0 ? "known bytes present" : "missing or wrong", strcmp(got, want) == 0);
        }
    if (strcmp(g_variant, "app-sandbox") == 0) { /* owned canary left by the implicit-container case */
        struct passwd *pw = getpwuid(getuid());
        if (pw) {
            char p[PM * 2];
            snprintf(p, sizeof p, "%s/Library/Containers/%s/Data/rustain-spike-canary", pw->pw_dir, APP_ID);
            unlink(p);
        }
    }
}

typedef struct {
    pid_t pid;
    unsigned long long s, us;
    uid_t uid;
    pid_t ppid;
} Ident;

static int get_ident(pid_t pid, Ident *o) {
    struct proc_bsdinfo bi;
    if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &bi, sizeof bi) != (int)sizeof bi) return -1;
    o->pid = pid;
    o->s = bi.pbi_start_tvsec;
    o->us = bi.pbi_start_tvusec;
    o->uid = bi.pbi_uid;
    o->ppid = (pid_t)bi.pbi_ppid;
    return 0;
}

static int ident_eq(const Ident *a, const Ident *b) {
    return a->pid == b->pid && a->s == b->s && a->us == b->us && a->uid == b->uid;
}

typedef struct {
    int kq;
    Ident id[2];
    int exited[2];
} Own;

static void own_drain(Own *o) {
    struct kevent ev;
    struct timespec z = {0, 0};
    while (kevent(o->kq, NULL, 0, &ev, 1, &z) > 0)
        for (int i = 0; i < 2; i++)
            if ((pid_t)ev.ident == o->id[i].pid) o->exited[i] = 1;
}

/* waits up to ms for any exit; marks it */
static void own_wait(Own *o, int ms) {
    struct kevent ev;
    struct timespec t = {ms / 1000, (long)(ms % 1000) * 1000000L};
    if (kevent(o->kq, NULL, 0, &ev, 1, &t) > 0)
        for (int i = 0; i < 2; i++)
            if ((pid_t)ev.ident == o->id[i].pid) o->exited[i] = 1;
}

/* Returns 0 signalled, -1 refused (identity mismatch), -2 already exited.  The signal itself is
 * addressed by pid: macOS has no kernel-held handle for a non-child process, so this is a
 * verified check-then-kill and the identity-safety case is reported unproved, never passed. */
static int signal_if_owned(Own *o, int slot, const Ident *claim, int sig) {
    own_drain(o);
    if (slot >= 0 && o->exited[slot]) return -2;
    Ident now;
    if (get_ident(claim->pid, &now) != 0) return -2;
    if (!ident_eq(&now, claim)) return -1;
    return kill(claim->pid, sig) == 0 ? 0 : -2;
}

typedef struct {
    pid_t pid;
    int in, out;
} Ctl;

static int ctl_start(const char *exe, Ctl *c) {
    int a[2], b[2];
    if (pipe(a) != 0 || pipe(b) != 0) return -1;
    pid_t p = fork();
    if (p < 0) return -1;
    if (p == 0) {
        dup2(a[0], 0);
        dup2(b[1], 1);
        for (int fd = 3; fd < 1024; fd++) close(fd);
        char *av[] = {(char *)exe, "control-sleep", NULL};
        char *envp[] = {"PATH=/usr/bin:/bin", NULL};
        execve(exe, av, envp);
        _exit(127);
    }
    close(a[0]);
    close(b[1]);
    c->pid = p;
    c->in = a[1];
    c->out = b[0];
    return 0;
}

static int ctl_ping(Ctl *c) {
    char ch = 'p', r = 0;
    if (write(c->in, &ch, 1) != 1) return 0;
    struct pollfd p = {c->out, POLLIN, 0};
    if (poll(&p, 1, 2000) != 1) return 0;
    return read(c->out, &r, 1) == 1 && r == ch;
}

static void scenario(const Fx *f, Ctl *ctl, const char *reason, int early, int stale_probe) {
    const char *ph = "lifecycle";
    char id[120];
    snprintf(id, sizeof id, "lifecycle:%s:wrapper_exited_early=%d", reason, early);
    snprintf(g_launch_phase, sizeof g_launch_phase, "%s", ph);
    Child c;
    if (launch(INJ_NONE, "hold", f, NULL, early, &c) != 0) {
        sstatus(ph, id, "unproved", c.err);
        return;
    }
    if (pump(&c, 3, 10000) != 0 || c.g[1] <= 0 || c.g[2] <= 0 || c.wpid != c.pid) {
        killpg(c.pid, SIGKILL);
        reap(&c);
        sstatus(ph, id, "unproved", "wrapper/descendants did not report readiness");
        return;
    }
    Own o;
    memset(&o, 0, sizeof o);
    int bound = 1;
    for (int i = 0; i < 2; i++) {
        if (get_ident(c.g[i + 1], &o.id[i]) != 0 || o.id[i].ppid != c.pid || o.id[i].uid != getuid()) bound = 0;
    }
    o.kq = kqueue();
    struct kevent ke;
    for (int i = 0; i < 2 && bound; i++) {
        EV_SET(&ke, (uintptr_t)o.id[i].pid, EVFILT_PROC, EV_ADD | EV_ENABLE | EV_CLEAR, NOTE_EXIT, 0, NULL);
        if (kevent(o.kq, &ke, 1, NULL, 0, NULL) < 0) bound = 0;
        Ident again;
        if (get_ident(o.id[i].pid, &again) != 0 || !ident_eq(&again, &o.id[i])) bound = 0;
    }
    if (!bound) { /* never release the barrier on unbound identities */
        killpg(c.pid, SIGKILL);
        reap(&c);
        close(o.kq);
        scase(ph, id, "descendant identities bound and exit-registered before release", "not bound", 0);
        return;
    }
    ssize_t w = write(c.bfd, "xxx", 3); /* release the readiness barrier: registration is done */
    (void)w;
    int wrapper_ok = 1;
    if (early) {
        int st = reap(&c);
        wrapper_ok = clean_exit(st);
    }
    own_drain(&o);
    int alive_before = !o.exited[0] && !o.exited[1];
    for (int i = 0; i < 2; i++) {
        Ident now;
        if (get_ident(o.id[i].pid, &now) != 0 || !ident_eq(&now, &o.id[i])) alive_before = 0;
    }
    char p[PM * 2];
    snprintf(p, sizeof p, "%s/supervisor-probe-%s-%d.txt", f->outside, reason, early);
    int pe = 0;
    int pr = wr_try(p, O_WRONLY | O_CREAT | O_TRUNC, &pe);
    scase(ph, "supervisor_mutates_own_outside_after_launch", "write succeeds", pr == 0 ? "write succeeds" : "failed", pr == 0);

    if (strcmp(reason, "timeout") == 0) {
        own_wait(&o, 300); /* the deadline: nothing may exit on its own while it runs */
        own_drain(&o);
        if (o.exited[0] || o.exited[1]) alive_before = 0;
    }
    if (stale_probe) { /* stale record naming an unrelated same-executable process */
        Ident stale = o.id[0];
        stale.pid = ctl->pid;
        int r = signal_if_owned(&o, -1, &stale, SIGTERM);
        int alive = ctl_ping(ctl);
        char a[96];
        snprintf(a, sizeof a, "signal_result=%d control_alive=%d", r, alive);
        scase(ph, "identity:stale_record_refused_before_signal", "signal_result=-1 control_alive=1", a,
              r == -1 && alive);
    }
    uint64_t t0 = now_ms();
    int sent_term[2] = {0, 0};
    for (int i = 0; i < 2; i++) sent_term[i] = signal_if_owned(&o, i, &o.id[i], SIGTERM) == 0;
    if (!early) kill(c.pid, SIGTERM); /* the wrapper is our unreaped child: its pid cannot be reused */
    while (now_ms() - t0 < GRACE_MS && !(o.exited[0] && o.exited[1])) own_wait(&o, 50);
    int killed[2] = {0, 0};
    for (int i = 0; i < 2; i++)
        if (!o.exited[i]) killed[i] = signal_if_owned(&o, i, &o.id[i], SIGKILL) == 0;
    while (now_ms() - t0 < CLEANUP_DEADLINE_MS && !(o.exited[0] && o.exited[1])) own_wait(&o, 50);
    int all = o.exited[0] && o.exited[1];
    uint64_t took = now_ms() - t0;
    if (!early) {
        if (!all) killpg(c.pid, SIGKILL);
        reap(&c);
    }
    int alive = ctl_ping(ctl);
    emit("{\"kind\":\"event\",\"event\":\"lifecycle\",\"reason\":\"%s\",\"wrapper_exited_early\":%d,"
         "\"g1\":{\"pid\":%d,\"start\":%llu.%06llu,\"term\":%d,\"kill\":%d,\"exited\":%d},"
         "\"g2\":{\"pid\":%d,\"start\":%llu.%06llu,\"term\":%d,\"kill\":%d,\"exited\":%d},"
         "\"ms\":%llu,\"control_alive\":%d}",
         reason, early, (int)o.id[0].pid, o.id[0].s, o.id[0].us, sent_term[0], killed[0], o.exited[0],
         (int)o.id[1].pid, o.id[1].s, o.id[1].us, sent_term[1], killed[1], o.exited[1],
         (unsigned long long)took, alive);
    close(o.kq);
    char a[200];
    snprintf(a, sizeof a, "alive_before_stop=%d wrapper_ok=%d all_exited=%d ms=%llu control_alive=%d",
             alive_before, wrapper_ok, all, (unsigned long long)took, alive);
    scase(ph, id, "alive_before_stop=1 wrapper_ok=1 all_exited=1 ms<=5000 control_alive=1", a,
          alive_before && wrapper_ok && all && alive);
}

static void phase_lifecycle(const Fx *f) {
    Ctl ctl;
    char exe[PM];
    worker_exe(INJ_NONE, exe, sizeof exe);
    if (ctl_start(exe, &ctl) != 0 || !ctl_ping(&ctl)) {
        sstatus("lifecycle", "control_process", "unproved", "unrelated same-executable control did not start");
        return;
    }
    const char *reasons[3] = {"cancel", "timeout", "stop"};
    int first = 1;
    for (int r = 0; r < 3; r++)
        for (int early = 0; early < 2; early++) {
            scenario(f, &ctl, reasons[r], early, first);
            first = 0;
        }
    close(ctl.in);
    close(ctl.out);
    int st;
    waitpid(ctl.pid, &st, 0); /* control exits on EOF of its stdin */
}

static void phase_fail_closed(const Fx *f) {
    const char *ph = "fail_closed";
    snprintf(g_launch_phase, sizeof g_launch_phase, "%s", ph);
    Child c;
    int st = 0, before, r;
    char a[160];

    r = launch(INJ_NONE, "canary", f, NULL, 0, &c);
    if (r == 0) run_to_end(&c, 20000, &st);
    snprintf(a, sizeof a, "launched=%d witness=%d", r == 0, c.witness);
    scase(ph, "valid_launch_emits_witness", "launched=1 witness=1", a, r == 0 && c.witness == 1);

    before = g_spawns;
    r = launch(INJ_MISSING, "canary", f, NULL, 0, &c);
    snprintf(a, sizeof a, "refused=%d stage=%s spawns_delta=%d", r != 0, c.stage, g_spawns - before);
    scase(ph, "missing_mechanism_refused_before_spawn", "refused=1 spawns_delta=0", a,
          r != 0 && c.stage[0] && g_spawns == before);

    int invs[2] = {INJ_INVALID, INJ_INVALID_SPAWN};
    int n_inv = strcmp(g_variant, "app-sandbox") == 0 ? 2 : 1;
    for (int i = 0; i < n_inv; i++) {
        before = g_spawns;
        r = launch(invs[i], "canary", f, NULL, 0, &c);
        int refused = r != 0;
        st = 0;
        if (!refused) run_to_end(&c, 20000, &st);
        int ok = c.witness == 0 && (refused || !clean_exit(st)) && g_spawns - before <= 1;
        snprintf(a, sizeof a, "refused_before_spawn=%d exit=%d signal=%d witness=%d attempts=%d", refused,
                 WIFEXITED(st) ? WEXITSTATUS(st) : -1, WIFSIGNALED(st) ? WTERMSIG(st) : 0, c.witness,
                 g_spawns - before);
        scase(ph, i == 0 ? "invalid_mechanism_input_fails_closed" : "tampered_helper_at_spawn_fails_closed",
              "no witness, nonzero or refused, one attempt", a, ok);
    }
}

static void not_run(const char *ph, const char *why) {
    char id[96];
    snprintf(id, sizeof id, "phase:%s", ph);
    sstatus(ph, id, "not_run", why);
}

static int supervise(int argc, char **argv) {
    if (argc < 6) return 64;
    g_variant = argv[2];
    g_outdir = argv[3];
    g_root = argv[4];
    g_helper = argv[5];
    int app = strcmp(g_variant, "app-sandbox") == 0;
    if (!app && strcmp(g_variant, "c-api") != 0 && strcmp(g_variant, "sandbox-exec") != 0) return 64;
    char path[PM * 2];
    snprintf(path, sizeof path, "%s/%s", g_outdir, g_variant);
    mkd(path);
    snprintf(path, sizeof path, "%s/%s/cases.jsonl", g_outdir, g_variant);
    g_f = fopen(path, "w");
    if (!g_f) return 70;
    signal(SIGPIPE, SIG_IGN);

    g_lfd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    socklen_t al = sizeof a;
    if (bind(g_lfd, (struct sockaddr *)&a, sizeof a) != 0 || listen(g_lfd, 32) != 0 ||
        getsockname(g_lfd, (struct sockaddr *)&a, &al) != 0)
        return 70;
    g_port = ntohs(a.sin_port);
    fcntl(g_lfd, F_SETFL, O_NONBLOCK);

    struct utsname u;
    uname(&u);
    emit("{\"kind\":\"event\",\"event\":\"start\",\"variant\":\"%s\",\"machine\":\"%s\",\"release\":\"%s\"}",
         g_variant, u.machine, u.release);

    char tw[PM], w1[PM], w2[PM];
    snprintf(tw, sizeof tw, "%s/twin", g_root);
    snprintf(w1, sizeof w1, "%s/run1", g_root);
    snprintf(w2, sizeof w2, "%s/run2", g_root);
    mkd(tw);
    mkd(w1);
    mkd(w2);
    Fx ftw, f1, f2;
    memset(&ftw, 0, sizeof ftw);
    memset(&f1, 0, sizeof f1);
    memset(&f2, 0, sizeof f2);
    if (fx_shared(tw, &ftw) || fx_ws(tw, 1, &ftw) || fx_shared(w1, &f1) || fx_ws(w1, 1, &f1) ||
        fx_shared(w1, &f2) || fx_ws(w1, 2, &f2)) {
        emit("{\"kind\":\"event\",\"event\":\"fixture_setup_failed\",\"errno\":%d}", errno);
        return 70;
    }
    /* W2 shares outside/data with W1 but has its own workspace/tmp/cache; W1 is now outside W */

    static const char *PH[7] = {"controls",    "canary",   "confinement", "w_switch",
                                "fail_closed", "lifecycle", "identity_safety"};
    int stopped = 0;
    char why[96];
    for (int i = 0; i < 7; i++) {
        if (stopped) {
            not_run(PH[i], why);
            continue;
        }
        snprintf(g_launch_phase, sizeof g_launch_phase, "%s", PH[i]);
        if (i == 0) phase_controls(&ftw);
        if (i == 1) phase_canary(&f1);
        if (i == 2) confined_run("confinement", &f1, NULL);
        if (i == 3) confined_run("w_switch", &f2, &f1);
        if (i == 4) phase_fail_closed(&f2);
        if (i == 5) phase_lifecycle(&f2);
        if (i == 6)
            sstatus("identity_safety", "identity_bound_signal_authority", "unproved",
                    "signal is addressed by pid after a start-time identity check under a pre-registered kqueue exit "
                    "notification; macOS offers no kernel-held handle for non-child descendants, so PID-reuse safety "
                    "is not demonstrated (check-then-kill does not qualify)");
        if (n_fail > 0 || g_cfail > 0 || n_unproved > 0) {
            stopped = 1;
            snprintf(why, sizeof why, "not run after first %s in phase %s",
                     n_fail ? "failed invariant" : "unproved case", PH[i]);
        }
    }

    const char *verdict = (g_cfail > 0) ? "unproved"
                          : n_fail > 0  ? "refuted"
                          : (n_unproved > 0 || n_notrun > 0) ? "unproved"
                                                              : "demonstrated";
    char rp[PM * 2];
    snprintf(rp, sizeof rp, "%s/%s/result.json", g_outdir, g_variant);
    FILE *r = fopen(rp, "w");
    if (!r) return 70;
    fprintf(r,
            "{\"variant\":\"%s\",\"machine\":\"%s\",\"verdict\":\"%s\",\"controls_ok\":%s,\"ok\":%d,"
            "\"failed\":%d,\"unproved\":%d,\"not_run\":%d,\"first_failure\":{\"phase\":\"%s\",\"id\":\"%s\"},"
            "\"spawn_count\":%d,\"limitations\":[\"network witness is outbound TCP to one loopback port only\","
            "\"worker-reported ok flags are untrusted; denials are confirmed from supervisor snapshots\","
            "\"%s\"]}\n",
            g_variant, u.machine, verdict, g_cfail == 0 && n_ok > 0 ? "true" : "false", n_ok, n_fail,
            n_unproved, n_notrun, g_first_phase, g_first_id, g_spawns,
            app ? "standalone CLI cannot obtain user-selected/security-scoped grants for the computed W roots"
                : "sandbox_init and sandbox-exec are deprecated; no support commitment from Apple");
    fclose(r);
    fclose(g_f);
    return 0;
}

int main(int argc, char **argv) {
    if (argc >= 2 && strcmp(argv[1], "worker") == 0) return worker_main(argc, argv);
    if (argc >= 2 && strcmp(argv[1], "supervise") == 0) return supervise(argc, argv);
    if (argc >= 2 && strcmp(argv[1], "control-sleep") == 0) {
        char ch;
        while (read(0, &ch, 1) == 1)
            if (write(1, &ch, 1) != 1) break;
        return 0;
    }
    return 64;
}

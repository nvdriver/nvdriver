"""Offline checks for /proc/driver/nvidia/{suspend,suspend_depth} and the global
system PM coordinator in pci_driver.c, plus the opt-in RTD3/D3cold invariants.

The procfs handlers are compiled as written against a mock seq_file/user-copy
layer, matching stock 580.196.07 nv-procfs.c:
  suspend:       read "suspend hibernate resume\\n"; write suspend|hibernate|resume
  suspend_depth: read "default modeset uvm\\n";      write default|modeset|uvm
The global state machine (nv_rs_system_pm_suspend/resume) is compiled from
pci_driver.c against mock PM devices and checked for stock idempotency:
repeat suspend is a no-op, suspend while suspended is -EINVAL, repeat resume is
a no-op, failed suspend rolls back already-suspended GPUs.
"""

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
RMAPI = ROOT / "kernel-open/nvidia/rmapi_node.c"
PCI = ROOT / "kernel-open/nvidia/pci_driver.c"


def function(source, name):
    match = re.search(rf"(?m)^[^\n;{{}}]*\b{name}\(", source)
    if match is None:
        raise AssertionError(f"{name} not found")
    start = match.start()
    brace = source.index("{", match.end())
    depth = 0
    for i in range(brace, len(source)):
        if source[i] == "{":
            depth += 1
        elif source[i] == "}":
            depth -= 1
            if depth == 0:
                return source[start : i + 1]
    raise AssertionError(f"{name} has no closing brace")


PROCFS_PRELUDE = r"""
#include <stdarg.h>
#include <errno.h>
#define __user
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <strings.h>
#include <ctype.h>

typedef uint32_t u32;
typedef uint8_t u8;
typedef long long loff_t;
typedef long ssize_t;
typedef unsigned long size_t;

#define CAP_SYS_ADMIN 21
#define READ_ONCE(x) (*(const volatile __typeof__(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile __typeof__(x) *)&(x) = (v))
#define min(a, b) ((a) < (b) ? (a) : (b))

struct inode { int x; };
struct file { int x; };
struct seq_file { char buf[256]; size_t len; };

static void seq_puts(struct seq_file *m, const char *s)
{
    size_t n = strlen(s);
    memcpy(m->buf + m->len, s, n);
    m->len += n;
}

static int mock_capable;
static int capable(int cap) { return cap == CAP_SYS_ADMIN ? mock_capable : 0; }
static const char *mock_user_buf;
static size_t mock_user_len;
static int mock_copy_fail;
static int copy_from_user(void *to, const void *from, size_t n)
{
    (void)from;
    if (mock_copy_fail)
        return 1;
    if (n > mock_user_len) {
        memcpy(to, mock_user_buf, mock_user_len);
        return (int)(n - mock_user_len);
    }
    memcpy(to, mock_user_buf, n);
    return 0;
}

/* --- pci_driver.h constants (compiled below against the real header text is overkill; keep in sync) --- */
#define NV_RS_SYSTEM_PM_ACTION_HIBERNATE 0u
#define NV_RS_SYSTEM_PM_ACTION_STANDBY 1u
#define NV_RS_SYSTEM_PM_DEPTH_DEFAULT 0u
#define NV_RS_SYSTEM_PM_DEPTH_MODESET 1u
#define NV_RS_SYSTEM_PM_DEPTH_UVM 2u

static u32 nv_rs_proc_suspend_depth = NV_RS_SYSTEM_PM_DEPTH_DEFAULT;
static int mock_suspend_rc;
static int mock_resume_rc;
static int calls_suspend_action[8];
static u32 calls_suspend_depth[8];
static int calls_suspend;
static int calls_resume;

static int nv_rs_system_pm_suspend(u32 action, u32 depth)
{
    if (calls_suspend < 8) {
        calls_suspend_action[calls_suspend] = (int)action;
        calls_suspend_depth[calls_suspend] = depth;
    }
    calls_suspend++;
    return mock_suspend_rc;
}

static int nv_rs_system_pm_resume(void)
{
    calls_resume++;
    return mock_resume_rc;
}
"""

PROCFS_MAIN = r"""
static void reset_calls(void)
{
    calls_suspend = 0;
    calls_resume = 0;
}

static void try_write(ssize_t (*fn)(struct file *, const char __user *, size_t, loff_t *),
                      const char *text, size_t count, int cap)
{
    struct file f = {0};
    loff_t pos = 0;
    ssize_t rc;

    mock_user_buf = text;
    mock_user_len = strlen(text) + 1;
    mock_capable = cap;
    mock_copy_fail = 0;
    reset_calls();
    rc = fn(&f, (const char __user *)text, count, &pos);
    printf("write rc=%zd susp=%d act=%d depth=%u res=%d\n",
           rc, calls_suspend,
           calls_suspend ? calls_suspend_action[0] : -1,
           calls_suspend ? calls_suspend_depth[0] : 99u, calls_resume);

    mock_copy_fail = 1;
    rc = fn(&f, (const char __user *)text, count, &pos);
    printf("copyfail rc=%zd\n", rc);
    mock_copy_fail = 0;
}

int main(void)
{
    struct seq_file m = {0};
    mock_suspend_rc = 0;
    mock_resume_rc = 0;
    struct seq_file d = {0};

    nv_rs_proc_show_suspend(&m, NULL);
    nv_rs_proc_show_suspend_depth(&d, NULL);
    {
        size_t i;
        for (i = 0; i < m.len; i++)
            if (m.buf[i] == '\n')
                m.buf[i] = '|';
        for (i = 0; i < d.len; i++)
            if (d.buf[i] == '\n')
                d.buf[i] = '|';
    }
    printf("read=[%s][%s]\n", m.buf, d.buf);

    /* valid commands */
    try_write(nv_rs_proc_write_suspend, "suspend\n", 8, 1);
    try_write(nv_rs_proc_write_suspend, "hibernate\n", 10, 1);
    try_write(nv_rs_proc_write_suspend, "resume\n", 7, 1);
    try_write(nv_rs_proc_write_suspend, "Suspend\n", 8, 1);
    try_write(nv_rs_proc_write_suspend, "suspend ", 8, 1); /* stops alpha at space -> suspend */

    /* errors */
    try_write(nv_rs_proc_write_suspend, "resum", 5, 1);       /* too short -> -EINVAL */
    try_write(nv_rs_proc_write_suspend, "hibernate\n\n", 12, 1); /* too long -> -EINVAL */
    try_write(nv_rs_proc_write_suspend, "suspend\n", 8, 0);   /* no CAP_SYS_ADMIN -> -EPERM */
    try_write(nv_rs_proc_write_suspend, "bogus\n", 6, 1);     /* unknown -> -EINVAL */
    mock_suspend_rc = -5;
    try_write(nv_rs_proc_write_suspend, "suspend\n", 8, 1);   /* driver error -> -EIO */
    mock_resume_rc = -5;
    try_write(nv_rs_proc_write_suspend, "resume\n", 7, 1);    /* driver error -> -EIO */
    mock_suspend_rc = 0;
    mock_resume_rc = 0;

    /* depth */
    try_write(nv_rs_proc_write_suspend_depth, "modeset\n", 8, 1);
    printf("depth_now=%u\n", nv_rs_proc_suspend_depth);
    try_write(nv_rs_proc_write_suspend_depth, "UVM\n", 4, 1);
    printf("depth_now=%u\n", nv_rs_proc_suspend_depth);
    try_write(nv_rs_proc_write_suspend_depth, "default\n", 8, 1);
    printf("depth_now=%u\n", nv_rs_proc_suspend_depth);
    try_write(nv_rs_proc_write_suspend_depth, "uv", 3, 1);   /* too short */
    try_write(nv_rs_proc_write_suspend_depth, "modesetXX", 9, 1); /* too long */
    try_write(nv_rs_proc_write_suspend_depth, "uvm\n", 4, 0); /* EPERM */
    try_write(nv_rs_proc_write_suspend_depth, "fast\n", 5, 1); /* -EINVAL */
    printf("depth_final=%u\n", nv_rs_proc_suspend_depth);

    /* write suspend uses current depth */
    try_write(nv_rs_proc_write_suspend_depth, "uvm\n", 4, 1);
    try_write(nv_rs_proc_write_suspend, "suspend\n", 8, 1);
    return 0;
}
"""

PM_PRELUDE = r"""
#include <stdarg.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint32_t u32;
typedef long long loff_t;

struct mutex { int x; };
#define DEFINE_MUTEX(name) struct mutex name = {0}
static void mutex_lock(struct mutex *m) { (void)m; }
static void mutex_unlock(struct mutex *m) { (void)m; }

struct device { int id; };
struct pci_dev { struct device dev; };
struct nv_rs_gpu_owner { int x; int runtime_suspended; };

#define NV_RS_MAX_PM_DEVICES 32
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define dev_warn(dev, fmt, ...) ((void)(dev), (void)sizeof(fmt))
#define pr_warn(fmt, ...) ((void)sizeof(fmt))
#define NV_RS_GATE_DRAIN_MS 12000u
static int gate_closed;
static int nv_rs_gate_close(const void *closer, unsigned int timeout_ms)
{
    (void)closer; (void)timeout_ms;
    gate_closed = 1;
    return 0;
}
static void nv_rs_gate_open(const void *closer)
{
    (void)closer;
    gate_closed = 0;
}

/* pci_driver.h constants */
#define NV_RS_SYSTEM_PM_ACTION_HIBERNATE 0u
#define NV_RS_SYSTEM_PM_ACTION_STANDBY 1u
#define NV_RS_SYSTEM_PM_DEPTH_DEFAULT 0u
#define NV_RS_SYSTEM_PM_DEPTH_MODESET 1u
#define NV_RS_SYSTEM_PM_DEPTH_UVM 2u

/* pci_driver.c internals */
#define NV_RS_POWER_STATE_IN_HIBERNATE 0u
#define NV_RS_POWER_STATE_IN_STANDBY 1u
#define NV_RS_POWER_STATE_RUNNING 2u
static DEFINE_MUTEX(nv_rs_system_power_state_lock);
static u32 nv_rs_system_power_state = NV_RS_POWER_STATE_RUNNING;
static u32 nv_rs_system_pm_active_depth = NV_RS_SYSTEM_PM_DEPTH_DEFAULT;
static bool nv_rs_system_pm_recovery_pending;
static const char nv_rs_procfs_suspend_closer;

static struct pci_dev fake_devs[2];
static struct nv_rs_gpu_owner fake_owners[2];
static int mock_suspend_fail_id = -1;
static int mock_resume_fail_id = -1;
static int events_n;
static char events[64][48];

static void event(const char *what, int id, int arg)
{
    if (events_n < 64)
        snprintf(events[events_n], sizeof(events[0]), "%s:%d:%d", what, id, arg);
    events_n++;
}

static void dump_events(const char *tag)
{
    int i;
    printf("%s state=%u pending=%d events=", tag, nv_rs_system_power_state,
           nv_rs_system_pm_recovery_pending ? 1 : 0);
    for (i = 0; i < events_n; i++)
        printf("%s%s", i ? "," : "", events[i]);
    printf("\n");
    events_n = 0;
}

static int nv_rs_pm_snapshot_devices(struct pci_dev **out, int max)
{
    int n = max < 2 ? max : 2;
    int i;
    for (i = 0; i < n; i++)
        out[i] = &fake_devs[i];
    return n;
}
static void nv_rs_pm_snapshot_put(struct pci_dev **devs, int n) { (void)devs; (void)n; }
static u32 nv_rs_pdev_gpu_id(struct pci_dev *pdev) { return (u32)pdev->dev.id; }
static void device_lock(struct device *d) { (void)d; }
static void device_unlock(struct device *d) { (void)d; }
static struct nv_rs_gpu_owner *pci_get_drvdata(struct pci_dev *p)
{
    return p == &fake_devs[0] ? &fake_owners[0] : &fake_owners[1];
}
static void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *owner) { return owner; }
static bool nv_rs_gpu_pm_is_runtime_suspended(const void *gpu)
{
    const struct nv_rs_gpu_owner *owner = gpu;
    return owner->runtime_suspended;
}
static int nv_rs_pci_dev_power_get_if_active(struct pci_dev *p)
{
    return pci_get_drvdata(p)->runtime_suspended ? 0 : 1;
}
static void nv_rs_pci_dev_power_put_autosuspend(struct pci_dev *p) { (void)p; }
static int nv_rs_pm_do_suspend(struct device *dev, u32 action)
{
    event("susp", dev->id, (int)action);
    return dev->id == mock_suspend_fail_id ? -5 : 0;
}
static int nv_rs_pm_do_resume(struct device *dev)
{
    event("res", dev->id, 0);
    return dev->id == mock_resume_fail_id ? -5 : 0;
}
static void nv_rs_modeset_notify_suspend(u32 gpu_id) { event("ms_s", (int)gpu_id, 0); }
static void nv_rs_modeset_notify_resume(u32 gpu_id) { event("ms_r", (int)gpu_id, 0); }
static void nv_rs_rmapi_revoke_runtime_userd(u32 gpu_id, bool lost)
{
    event("rev", (int)gpu_id, lost ? 1 : 0);
}
static void nv_rs_rmapi_runtime_userd_ready(u32 gpu_id, bool verified)
{
    event("rdy", (int)gpu_id, verified ? 1 : 0);
}
"""

PM_MAIN = r"""
int main(void)
{
    fake_devs[0].dev.id = 2;
    fake_devs[1].dev.id = 3;

    /* 1. standby/default: full per-GPU suspend of both, repeat is a no-op */
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp1");
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp1_repeat");
    /* 2. different suspend while suspended -> -EINVAL, no driver calls */
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_HIBERNATE, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp_other");
    /* 3. resume: full resume of both, repeat is a no-op */
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume1");
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume1_repeat");
    /* 4. modeset depth: only modeset notify, no D3hot path */
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, NV_RS_SYSTEM_PM_DEPTH_MODESET));
    dump_events("susp_modeset");
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume_modeset");
    /* 5. uvm depth: modeset notify + runtime USERD revoke (not lost); resume restores */
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, NV_RS_SYSTEM_PM_DEPTH_UVM));
    dump_events("susp_uvm");
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume_uvm");
    /* 6. failure on the second GPU rolls back the first and keeps RUNNING */
    mock_suspend_fail_id = 3;
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp_fail");
    mock_suspend_fail_id = -1;
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_HIBERNATE, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp_after_fail");
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume_hibernate");
    /* 7. invalid action/depth */
    printf("r=%d\n", nv_rs_system_pm_suspend(7u, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, 9u));
    dump_events("invalid_depth");
    /* 8. rollback failure keeps recovery pending; public resume retries it */
    mock_suspend_fail_id = 3;
    mock_resume_fail_id = 2;
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp_rollback_fail");
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_HIBERNATE, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp_while_recovery");
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume_recovery_fail");
    mock_suspend_fail_id = -1;
    mock_resume_fail_id = -1;
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume_recovery_ok");
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume_recovery_repeat");
    /* 9. partial resume failure blocks same-state fast path until resume retry */
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp_partial_setup");
    mock_resume_fail_id = 3;
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume_partial_fail");
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp_after_partial");
    mock_resume_fail_id = -1;
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume_partial_ok");
    /* 10. runtime-suspended GPU is skipped by procfs default suspend/resume */
    fake_owners[0].runtime_suspended = 1;
    printf("r=%d\n", nv_rs_system_pm_suspend(NV_RS_SYSTEM_PM_ACTION_STANDBY, NV_RS_SYSTEM_PM_DEPTH_DEFAULT));
    dump_events("susp_rtd3_skip");
    printf("r=%d\n", nv_rs_system_pm_resume());
    dump_events("resume_rtd3_skip");
    fake_owners[0].runtime_suspended = 0;
    return 0;
}
"""


class ProcfsSuspendTest(unittest.TestCase):
    def test_procfs_suspend_interface_matches_stock(self):
        source = RMAPI.read_text()
        parts = [
            PROCFS_PRELUDE,
            function(source, "nv_rs_proc_show_suspend"),
            function(source, "nv_rs_proc_write_suspend"),
            function(source, "nv_rs_proc_show_suspend_depth"),
            function(source, "nv_rs_proc_write_suspend_depth"),
            PROCFS_MAIN,
        ]
        out = ROOT / "target/procfs-suspend"
        out.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=out) as work:
            src = Path(work) / "procfs-suspend.c"
            binary = Path(work) / "procfs-suspend"
            src.write_text("\n".join(parts))
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=gnu11", "-Wall", "-Wextra", "-Werror", src, "-o", binary],
                check=True,
            )
            lines = subprocess.run([binary], check=True, timeout=5, capture_output=True, text=True).stdout.splitlines()

        self.assertEqual(
            lines,
            [
                "read=[suspend hibernate resume|][default modeset uvm|]",
                "write rc=8 susp=1 act=1 depth=0 res=0",
                "copyfail rc=-14",
                "write rc=10 susp=1 act=0 depth=0 res=0",
                "copyfail rc=-14",
                "write rc=7 susp=0 act=-1 depth=99 res=1",
                "copyfail rc=-14",
                "write rc=8 susp=1 act=1 depth=0 res=0",
                "copyfail rc=-14",
                "write rc=8 susp=1 act=1 depth=0 res=0",
                "copyfail rc=-14",
                "write rc=-22 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-22",
                "write rc=-22 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-22",
                "write rc=-1 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-1",
                "write rc=-22 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-14",
                "write rc=-5 susp=1 act=1 depth=0 res=0",
                "copyfail rc=-14",
                "write rc=-5 susp=0 act=-1 depth=99 res=1",
                "copyfail rc=-14",
                "write rc=8 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-14",
                "depth_now=1",
                "write rc=4 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-14",
                "depth_now=2",
                "write rc=8 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-14",
                "depth_now=0",
                "write rc=-22 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-14",
                "write rc=-22 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-14",
                "write rc=-1 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-1",
                "write rc=-22 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-14",
                "depth_final=0",
                "write rc=4 susp=0 act=-1 depth=99 res=0",
                "copyfail rc=-14",
                "write rc=8 susp=1 act=1 depth=2 res=0",
                "copyfail rc=-14",
            ],
        )

    def test_global_pm_state_machine_is_idempotent(self):
        source = PCI.read_text()
        parts = [
            PM_PRELUDE,
            function(source, "nv_rs_system_pm_resume_depth"),
            function(source, "nv_rs_system_pm_suspend_depth"),
            function(source, "nv_rs_system_pm_suspend"),
            function(source, "nv_rs_system_pm_resume"),
            PM_MAIN,
        ]
        out = ROOT / "target/procfs-suspend"
        out.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=out) as work:
            src = Path(work) / "pm-state.c"
            binary = Path(work) / "pm-state"
            src.write_text("\n".join(parts))
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=gnu11", "-Wall", "-Wextra", "-Werror", src, "-o", binary],
                check=True,
            )
            lines = subprocess.run([binary], check=True, timeout=5, capture_output=True, text=True).stdout.splitlines()

        self.assertEqual(
            lines,
            [
                "r=0",
                "susp1 state=1 pending=0 events=susp:2:1,susp:3:1",
                "r=0",
                "susp1_repeat state=1 pending=0 events=",
                "r=-22",
                "susp_other state=1 pending=0 events=",
                "r=0",
                "resume1 state=2 pending=0 events=res:2:0,res:3:0",
                "r=0",
                "resume1_repeat state=2 pending=0 events=",
                "r=0",
                "susp_modeset state=1 pending=0 events=ms_s:2:0,ms_s:3:0",
                "r=0",
                "resume_modeset state=2 pending=0 events=ms_r:2:0,ms_r:3:0",
                "r=0",
                "susp_uvm state=1 pending=0 events=ms_s:2:0,rev:2:0,ms_s:3:0,rev:3:0",
                "r=0",
                "resume_uvm state=2 pending=0 events=rdy:2:0,ms_r:2:0,rdy:3:0,ms_r:3:0",
                "r=-5",
                "susp_fail state=2 pending=0 events=susp:2:1,susp:3:1,res:2:0,res:3:0",
                "r=0",
                "susp_after_fail state=0 pending=0 events=susp:2:0,susp:3:0",
                "r=0",
                "resume_hibernate state=2 pending=0 events=res:2:0,res:3:0",
                "r=-22",
                "r=-22",
                "invalid_depth state=2 pending=0 events=",
                "r=-5",
                "susp_rollback_fail state=2 pending=1 events=susp:2:1,susp:3:1,res:2:0,res:3:0",
                "r=-16",
                "susp_while_recovery state=2 pending=1 events=",
                "r=-5",
                "resume_recovery_fail state=2 pending=1 events=res:2:0,res:3:0",
                "r=0",
                "resume_recovery_ok state=2 pending=0 events=res:2:0,res:3:0",
                "r=0",
                "resume_recovery_repeat state=2 pending=0 events=",
                "r=0",
                "susp_partial_setup state=1 pending=0 events=susp:2:1,susp:3:1",
                "r=-5",
                "resume_partial_fail state=1 pending=1 events=res:2:0,res:3:0",
                "r=-16",
                "susp_after_partial state=1 pending=1 events=",
                "r=0",
                "resume_partial_ok state=2 pending=0 events=res:2:0,res:3:0",
                "r=0",
                "susp_rtd3_skip state=1 pending=0 events=susp:3:1",
                "r=0",
                "resume_rtd3_skip state=2 pending=0 events=res:3:0",
            ],
        )

    def test_rtd3_invariants(self):
        pci = PCI.read_text()
        rmapi = RMAPI.read_text()
        # Opt-in default off and read-only module parameters.
        self.assertRegex(pci, r"static bool rtd3_enable = false;")
        self.assertIn("module_param(rtd3_enable, bool, 0444);", pci)
        self.assertIn("module_param(rtd3_delay_ms, uint, 0444);", pci)
        # Runtime suspend leaves D3cold/D3hot to the PCI core; system suspend uses D3hot.
        system_path = function(pci, "nv_rs_pm_do_suspend")
        self.assertIn("nv_rs_pm_suspend_alive(pdev, owner, gpu_id, false)", system_path)
        self.assertIn("nv_rs_pm_suspend_lost(pdev, owner, gpu_id, false)", system_path)
        runtime_path = function(pci, "nv_rs_pmops_runtime_suspend")
        self.assertIn("nv_rs_pm_suspend_alive(pdev, owner, gpu_id, true)", runtime_path)
        enter = function(pci, "nv_rs_pm_enter_d3hot")
        self.assertIn("pdev->state_saved = false;", enter)
        self.assertIn("pci_set_power_state(pdev, PCI_D3hot);", enter)
        self.assertNotIn("PCI_D3cold", enter)
        # Delay is validated before pm_runtime_set_autosuspend_delay.
        active = function(pci, "nv_rs_rtd3_active")
        self.assertIn("INT_MAX", active)
        # procfs interface exists with stock permissions and is wired in nv_rs_proc_init.
        self.assertIn('proc_create("suspend_depth", 0644, nv_rs_proc_nvidia, &nv_rs_proc_suspend_depth_ops);', rmapi)
        self.assertIn('proc_create("suspend", 0644, nv_rs_proc_nvidia, &nv_rs_proc_suspend_ops);', rmapi)
        # procfs power reports opt-in RTD3 arming.
        self.assertIn("Enabled (coarse-grained)", function(rmapi, "nv_rs_proc_gpu_power_show"))

    def test_procfs_suspend_closes_entry_gate(self):
        pci = PCI.read_text()
        rmapi = RMAPI.read_text()
        suspend = function(pci, "nv_rs_system_pm_suspend")
        resume = function(pci, "nv_rs_system_pm_resume")
        self.assertIn("nv_rs_gate_close(&nv_rs_procfs_suspend_closer, NV_RS_GATE_DRAIN_MS)", suspend)
        self.assertIn("nv_rs_gate_open(&nv_rs_procfs_suspend_closer)", suspend)
        self.assertIn("nv_rs_gate_open(&nv_rs_procfs_suspend_closer)", resume)
        # system sleep callbacks close the gate per device and reopen on resume/thaw/restore.
        sys_susp = function(pci, "nv_rs_pm_system_suspend")
        self.assertIn("nv_rs_gate_close(dev, NV_RS_GATE_DRAIN_MS)", sys_susp)
        self.assertIn("nv_rs_gate_open(dev)", function(pci, "nv_rs_pm_system_resume"))
        self.assertIn("nv_rs_gate_open(dev)", function(pci, "nv_rs_pmops_thaw"))
        # file operations enter the gate.
        self.assertIn("nv_rs_gate_enter()", function(rmapi, "nv_rs_rmapi_ioctl_entry"))
        self.assertIn("nv_rs_gate_enter_release()", function(rmapi, "nv_rs_rmapi_release_entry"))


if __name__ == "__main__":
    unittest.main()

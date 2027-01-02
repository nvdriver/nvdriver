"""Exercise OS descriptor admission, NVOS32 reply pinning and failed copyout."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[1] / "vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
_OFFLINE = str(Path(__file__).resolve().parent)
if _OFFLINE not in sys.path:
    sys.path.insert(0, _OFFLINE)
from _modeset_source import extract_function  # noqa: E402
from cc_helper import cc_cmd, run_probe  # noqa: E402


SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"
COMPILE_TIMEOUT = 60


def run_c_probe(name, program):
    with tempfile.TemporaryDirectory() as tmp:
        exe = Path(tmp) / name
        subprocess.run(
            [*cc_cmd(), "-UNDEBUG", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
            check=True, text=True, input=program, timeout=COMPILE_TIMEOUT,
        )
        run_probe(exe, name)


class DescriptorReply(unittest.TestCase):
    def test_rejected_import_does_not_require_pinnable_reply(self):
        text = SOURCE.read_text()
        ioctl = extract_function(text, "static long nv_rs_rmapi_ioctl(")
        begin = ioctl.index("        pp.status = nv_rs_rmapi_os_lock_user_pages")
        end = ioctl.index("\n    }", begin)
        pin = text.index("#define NV_RS_OS_DESC_PIN_NONE")
        program = (
            ADMISSION
            .replace("PIN_TYPE", text[pin:text.index("\n};", pin) + 3])
            .replace("RELEASE_HELPER", extract_function(text, "static void nv_rs_os_desc_pin_release("))
            .replace("ADMIT", ioctl[begin:end])
            .replace("COPYOUT", ioctl[ioctl.index("    if (desc_reply.count ?"):ioctl.index("\nout:")])
        )
        run_c_probe("nvos32_reply_admission", program)

    def test_copy_across_pages_and_partial_pin(self):
        text = SOURCE.read_text()
        begin = text.index("struct nv_rs_desc_reply {")
        end = text.index("\n}\n", text.index("static bool nv_rs_desc_reply_copy(", begin)) + 3
        run_c_probe("nvos32_reply_copy", FIXTURE.replace("HELPERS", text[begin:end]))

    def test_io_vma_walk(self):
        text = SOURCE.read_text()
        helpers = "\n".join(extract_function(text, sig) for sig in (
            "static bool nv_rs_pfn_has_page_backing(",
            "static int nv_rs_follow_pfn_span(",
            "static bool nv_rs_vma_is_own_driver(",
            "static u32 nv_rs_io_mem_walk_vma_locked(",
        ))
        run_c_probe("io_vma_walk", VMA_WALK.replace("HELPERS", helpers))


FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <string.h>
typedef unsigned char u8;
#define __user
#define PAGE_SIZE 4096UL
#define PAGE_MASK (~(PAGE_SIZE - 1))
#define FOLL_WRITE 1
#define access_ok(ptr, size) ((ptr) != NULL)
#define offset_in_page(ptr) ((ptr) & ~PAGE_MASK)
#define DIV_ROUND_UP(x, n) (((x) + (n) - 1) / (n))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (a) : (b))
struct page { u8 data[PAGE_SIZE]; };
static struct page mem[2], replacement;
static int remap = -1, dirty_count;
static long available, pins;
static int lock_depth;
#define mmap_read_lock(mm) do { assert(lock_depth == 0); ++lock_depth; } while (0)
#define mmap_read_unlock(mm) do { assert(lock_depth == 1); --lock_depth; } while (0)
static long nv_rs_pin_user_pages(unsigned long start, unsigned count, int flags, struct page **pages)
{
    assert(lock_depth == 1);
    assert(flags == FOLL_WRITE && start == PAGE_SIZE && count <= 2);
    if (available < 0)
        return available;
    long got = available < count ? available : count;
    pins += got;
    for (int i = 0; i < got; i++)
        pages[i] = i == remap ? &replacement : &mem[i];
    return got;
}
static void unpin_user_pages(struct page **pages, unsigned count)
{
    assert(!lock_depth);
    assert(pages[0] && pins >= count);
    pins -= count;
}
static bool discard;
static long copy_to_user_nofault(void *user, const void *src, size_t n)
{
    size_t offset = (unsigned long)user & ~PAGE_MASK;
    size_t first = min_t(size_t, n, PAGE_SIZE - offset);
    assert(lock_depth == 1);
    if (discard)
        return -EFAULT;
    memcpy(mem[0].data + offset, src, first);
    if (n > first)
        memcpy(mem[1].data, (const u8 *)src + first, n - first);
    dirty_count++;
    return 0;
}
HELPERS
int main(void)
{
    struct nv_rs_desc_reply out = {0};
    u8 block[0xb8];
    memset(block, 0x5a, sizeof(block));
    void *cross = (void *)(2 * PAGE_SIZE - 4);
    for (available = -1; available < 2; available++) {
        assert(nv_rs_desc_reply_pin(&out, cross, sizeof(block)) == -EFAULT);
        assert(!lock_depth && !pins && !out.count);
    }
    assert(nv_rs_desc_reply_pin(&out, cross, sizeof(block)) == 0 && out.count == 2);
    assert(nv_rs_desc_reply_copy(&out, cross, block, sizeof(block)));
    assert(!pins && !out.count);
    assert(!memcmp(mem[0].data + PAGE_SIZE - 4, block, 4));
    assert(!memcmp(mem[1].data, block + 4, sizeof(block) - 4));
    assert(!mem[0].data[PAGE_SIZE - 5] && !mem[1].data[sizeof(block) - 4]);
    assert(nv_rs_desc_reply_pin(&out, (void *)PAGE_SIZE, sizeof(block)) == 0 && out.count == 1);
    assert(nv_rs_desc_reply_copy(&out, (void *)PAGE_SIZE, block, sizeof(block)));
    assert(!memcmp(mem[0].data, block, sizeof(block)) && !pins && !out.count);
    assert(dirty_count == 2);
    memset(mem, 0, sizeof(mem));
    assert(!nv_rs_desc_reply_pin(&out, cross, sizeof(block)));
    discard = true;
    assert(!nv_rs_desc_reply_copy(&out, cross, block, sizeof(block)));
    assert(!lock_depth && !pins && !out.count && dirty_count == 2);
    discard = false;
    for (int fault = -2; fault < 2; fault++) {
        available = 2;
        remap = -1;
        assert(!nv_rs_desc_reply_pin(&out, cross, sizeof(block)));
        if (fault < 0)
            available = fault == -2 ? -EFAULT : 1;
        else
            remap = fault;
        assert(!nv_rs_desc_reply_copy(&out, cross, block, sizeof(block)));
        assert(!lock_depth && !pins && !out.count && dirty_count == 2);
        assert(!mem[0].data[PAGE_SIZE - 4] && !mem[1].data[0] && !replacement.data[0]);
    }
    return 0;
}
"""

ADMISSION = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define NV_RS_STATUS_INVALID_ADDRESS 0x1e
#define NV_RS_STATUS_NOT_SUPPORTED 0x56
#define RAM_TOKEN 0x123400000001ULL
#define IO_TOKEN  0x456700000001ULL
#define ADDRESS   0x7f0000200000ULL
#define CREATED   0x100000008ULL
PIN_TYPE
static struct { int command, size; } request;
static struct nv_rs_os_desc_pin pp;
static struct reply { int count; } desc_reply;
static u32 backing_status, io_status;
static bool writable, refuse_reply, fault, locked;
static int user, dmabuf_pending, nv_rs_rmapi_state;
static int pin_calls, reply_calls, io_calls, unlocked_ram, released_io, rollbacks;
static u32 nv_rs_rmapi_os_lock_user_pages(u64 a, u64 p, bool w, u64 *token)
{
    assert(a == ADDRESS && p == 3 && w == writable);
    ++pin_calls;
    *token = backing_status ? 0 : RAM_TOKEN;
    return backing_status;
}
static u32 nv_rs_rmapi_os_lookup_user_io(u64 a, u64 p, bool w, u64 *token)
{
    assert(a == ADDRESS && p == 3 && w == writable);
    assert(pin_calls == 1 && !reply_calls && !*token);
    ++io_calls;
    *token = io_status ? 0 : IO_TOKEN;
    return io_status;
}
static void nv_rs_rmapi_os_unlock_user_pages(u64 token)
{
    assert(token == RAM_TOKEN);
    ++unlocked_ram;
}
static void nv_rs_rmapi_os_release_io_memory(u64 token)
{
    assert(token == IO_TOKEN);
    ++released_io;
}
RELEASE_HELPER
static int nv_rs_desc_reply_pin(struct reply *r, int u, int size)
{
    assert(u == user && size == 0xb8 && pp.token && !pp.status);
    ++reply_calls;
    r->count = !refuse_reply;
    return refuse_reply ? -EFAULT : 0;
}
static bool nv_rs_desc_reply_copy(struct reply *r, int u, u8 *top, int size)
{
    assert(request.command == 0x4a && r->count && size == 0xb8);
    r->count = 0;
    return !fault;
}
static int copy_to_user(int u, u8 *top, int size)
{
    assert(request.command == 0x27 || !pp.created_id);
    return fault;
}
static void nv_rs_rmapi_lock_acquire(void) { assert(!locked); locked = true; }
#define mutex_unlock(m) do { assert(locked); locked = false; } while (0)
static void nv_rs_rmapi_node_unlock(void) { assert(locked); locked = false; }
static void nv_rs_rmapi_rollback_os_desc(int state, u32 client, u32 handle, u64 id)
{
    assert(locked && client == 0xc1000001 && handle == 0x5c000071 && id == CREATED);
    ++rollbacks;
}
static void nv_rs_dmabuf_publish_fd(int *fd, bool publish) { assert(publish != fault); }
static void copy_reply(void)
{
    u32 words[0xb8 / 4] = { [0] = 0xc1000001 };
    u8 *top = (u8 *)words;
    words[request.command == 0x27 ? 2 : 10] = 0x5c000071;
    int result = 0;
    bool reply_copied = true;
COPYOUT
    assert(!locked && !desc_reply.count);
    assert(result == (fault ? -EFAULT : 0) && reply_copied == !fault);
    assert(rollbacks == (fault && pp.created_id != 0));
}

/* The OS mocks only supply pin results. The actual ioctl chooses which token
 * to take, whether to pin the reply and how to unwind a copy failure. */
static void check(u32 ram, u32 io, u32 expected, u8 kind, bool taken)
{
    pp = (struct nv_rs_os_desc_pin){ .address = ADDRESS, .pages = 3, .writable = writable };
    pin_calls = reply_calls = io_calls = unlocked_ram = released_io = rollbacks = 0;
    backing_status = ram;
    io_status = io;
ADMIT
    bool got_io = ram == NV_RS_STATUS_INVALID_ADDRESS && !io;
    bool got_ram = !ram;
    assert(pin_calls == 1 && io_calls == (ram == NV_RS_STATUS_INVALID_ADDRESS));
    assert(reply_calls == (request.command == 0x4a && (got_io || got_ram)));
    assert(pp.status == expected && !pp.taken && pp.kind == kind);
    assert(pp.token == (kind == NV_RS_OS_DESC_PIN_IO_MEMORY ? IO_TOKEN :
                        kind == NV_RS_OS_DESC_PIN_USER_PAGES ? RAM_TOKEN : 0));
    assert(unlocked_ram == (got_ram && expected) && released_io == (got_io && expected));
    if (taken) {
        assert(pp.token);
        pp.taken = true;
        pp.created_id = CREATED;
    }
    copy_reply();
    nv_rs_os_desc_pin_release(&pp);
    nv_rs_os_desc_pin_release(&pp);
    assert(unlocked_ram == (got_ram && !taken) && released_io == (got_io && !taken));
    if (!taken)
        assert(!pp.token && pp.kind == NV_RS_OS_DESC_PIN_NONE);
}
int main(void)
{
    for (unsigned i = 0; i < 16; ++i) {
        writable = i & 1;
        refuse_reply = i & 2;
        fault = i & 4;
        request.command = (i & 8) ? 0x4a : 0x27;
        request.size = (i & 8) ? 0xb8 : 0x38;
        check(0x51, 0, 0x51, 0, false);
        check(0x1e, 0x1e, 0x1e, 0, false);
        check(0x1e, 0x56, 0x56, 0, false);
        check(0x1e, 0x51, 0x51, 0, false);
        if (request.command == 0x4a && refuse_reply) {
            check(0, 0, 0x1e, 0, false);
            check(0x1e, 0, 0x1e, 0, false);
        } else {
            for (int taken = 0; taken <= 1; ++taken) {
                check(0, 0, 0, NV_RS_OS_DESC_PIN_USER_PAGES, taken);
                check(0x1e, 0, 0, NV_RS_OS_DESC_PIN_IO_MEMORY, taken);
            }
        }
    }
    return 0;
}
"""


VMA_WALK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define U64_MAX UINT64_MAX
#define NV_RS_HAVE_FOLLOW_PFNMAP_START
#define NV_RS_STATUS_NOT_SUPPORTED 0x56
#define NV_RS_STATUS_INVALID_ADDRESS 0x1e
#define PAGE_SHIFT 12
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1))
#define min(a, b) ((a) < (b) ? (a) : (b))
#define START 0x7f0000200000UL
#define PFN 0x100081000UL
enum { VM_READ = 1, VM_WRITE = 2, VM_IO = 4, VM_PFNMAP = 8 };
struct file { const int *f_op; };
struct vm_area_struct {
    unsigned long vm_start, vm_end, vm_flags;
    struct file *vm_file;
};
struct mm_struct { struct vm_area_struct vma[2]; };
struct follow_pfnmap_args {
    struct vm_area_struct *vma;
    unsigned long address, pfn, addr_mask;
    bool writable;
};
static const int nv_rs_rmapi_operations;
static struct file bar, gpu, uvm, rm = { &nv_rs_rmapi_operations };
static struct mm_struct mm;
static unsigned long pfns[3] = {PFN, PFN + 1, PFN + 2}, ram_pfn;
static unsigned int follows, refs;
static bool in_follow;
static int missing = -1, ro = -1;
static bool nv_rs_is_gpu_file(struct file *f) { return f == &gpu; }
static bool nv_rs_uvm_vma_is_managed(struct vm_area_struct *v) { return v->vm_file == &uvm; }
static bool pfn_valid(unsigned long pfn) { return pfn == ram_pfn; }
static struct file *get_file(struct file *f) { assert(f && !in_follow); ++refs; return f; }
static void cond_resched(void) { assert(!in_follow); }
static struct vm_area_struct *find_vma_intersection(struct mm_struct *m, unsigned long a,
                                                     unsigned long end)
{
    assert(m == &mm);
    for (int i = 0; i < 2; ++i)
        if (m->vma[i].vm_start < end && m->vma[i].vm_end > a)
            return &m->vma[i];
    return NULL;
}
static int follow_pfnmap_start(struct follow_pfnmap_args *a)
{
    assert(!in_follow && a->vma == &mm.vma[0] && follows < 3);
    assert(a->address == START + follows * PAGE_SIZE);
    int i = follows++;
    if (i == missing)
        return -EFAULT;
    in_follow = true;
    a->pfn = pfns[i];
    a->addr_mask = PAGE_MASK;
    a->writable = i != ro;
    return 0;
}
static void follow_pfnmap_end(struct follow_pfnmap_args *a)
{
    assert(in_follow);
    in_follow = false;
}
HELPERS
static void walk(unsigned long start, u64 pages, bool write, bool preflight,
                 bool ok, unsigned int visits)
{
    u64 phys = UINT64_MAX;
    struct file *file = NULL;
    follows = refs = 0;
    u32 st = nv_rs_io_mem_walk_vma_locked(&mm, start, pages, write, preflight, &phys, &file);
    assert(st == (ok ? 0 : NV_RS_STATUS_INVALID_ADDRESS));
    assert(!in_follow && follows == visits && refs == ok);
    assert(file == (ok ? &bar : NULL));
    if (ok)
        assert(phys == (u64)PFN << PAGE_SHIFT);
}
int main(void)
{
    const unsigned long end = START + 3 * PAGE_SIZE;
    struct vm_area_struct *v = &mm.vma[0];
    *v = (struct vm_area_struct){START - PAGE_SIZE, end, VM_IO | VM_READ | VM_WRITE, &bar};
    walk(START, 3, true, true, true, 1);
    walk(START, 3, true, false, true, 3);
    walk(START + 1, 1, false, false, false, 0);
    walk(START, 0, true, false, false, 0);
    walk(START, (U64_MAX >> PAGE_SHIFT) + 1, true, false, false, 0);
    walk(START, (U64_MAX >> PAGE_SHIFT), true, false, false, 0);
    walk(START - 2 * PAGE_SIZE, 3, true, true, false, 0);
    walk(START, 4, true, true, false, 0);

    /* Adjacent VMAs with the same file and permissions still split the range. */
    mm.vma[1] = *v;
    mm.vma[1].vm_start = v->vm_end = end - PAGE_SIZE;
    walk(START, 3, true, false, false, 0);
    walk(START, 3, true, true, false, 0);
    v->vm_end = end;
    mm.vma[1] = (struct vm_area_struct){0};
    v->vm_flags = VM_READ | VM_WRITE;
    walk(START, 3, true, false, false, 0);
    v->vm_flags = VM_PFNMAP;
    walk(START, 3, false, false, false, 0);
    v->vm_flags |= VM_READ;
    walk(START, 3, true, false, false, 0);
    walk(START, 3, false, false, true, 3);
    v->vm_flags |= VM_WRITE;
    struct file *refused[] = { NULL, &gpu, &rm, &uvm };
    for (unsigned int i = 0; i < 4; ++i) {
        v->vm_file = refused[i];
        walk(START, 3, true, false, false, 0);
    }
    v->vm_file = &bar;
    for (int i = 0; i < 3; ++i) {
        missing = i;
        walk(START, 3, true, false, false, i + 1);
        missing = -1;
        ro = i;
        walk(START, 3, true, false, false, i + 1);
        walk(START, 3, false, false, true, 3);
        ro = -1;
        ram_pfn = pfns[i];
        walk(START, 3, true, false, false, i + 1);
        ram_pfn = 0;
    }
    pfns[2]++;
    walk(START, 3, true, true, true, 1);
    walk(START, 3, true, false, false, 3);
    pfns[1] = pfns[0];
    walk(START, 3, true, false, false, 2);
    pfns[0] = (U64_MAX >> PAGE_SHIFT) + 1;
    walk(START, 1, true, false, false, 1);
    pfns[0]--;
    walk(START, 2, true, true, false, 1);
    return 0;
}
"""


if __name__ == "__main__":
    unittest.main()
